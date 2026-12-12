//! Plex timeline state and the ordered writer shared by plays and ratings.
use crate::{Crate, PLEX, plex::Track, plex_call};
use gpui::Context;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(crate) struct Timeline {
    index: Option<usize>,
    state: &'static str,
    elapsed: u64,
    last_sent: Instant,
}

impl Default for Timeline {
    fn default() -> Self {
        Self { index: None, state: "stopped", elapsed: 0, last_sent: Instant::now() }
    }
}

impl Timeline {
    // Restarting a track counts as a separate listen.
    pub(crate) fn before_seek(&mut self, index: usize, target: u64, elapsed: u64, track: &Track) {
        if self.index == Some(index) && target < elapsed && self.state != "stopped" {
            send_timeline(track.rating_key.clone(), "stopped", elapsed, track.duration_ms);
            self.state = "stopped";
            self.elapsed = 0;
        }
    }

    // The previous stop must reach the writer before the next play.
    fn update(
        &mut self,
        tracks: &[Track],
        index: usize,
        state: &'static str,
        elapsed: u64,
        now: Instant,
        mut emit: impl FnMut(String, &'static str, u64, u64),
    ) {
        let Some(track) = tracks.get(index) else { return };
        if self.index != Some(index) {
            if let Some(prev) = self.index.and_then(|i| tracks.get(i))
                && self.state != "stopped"
            {
                emit(prev.rating_key.clone(), "stopped", self.elapsed, prev.duration_ms);
            }
            self.index = Some(index);
            self.state = "stopped";
        }
        let due = now.duration_since(self.last_sent) >= Duration::from_secs(10);
        if state != self.state || (state == "playing" && due) {
            emit(track.rating_key.clone(), state, elapsed, track.duration_ms);
            self.state = state;
            self.last_sent = now;
        }
        self.elapsed = elapsed;
    }
}

impl Crate {
    pub(crate) fn report(&mut self) {
        let Some(n) = self.playback.now.as_mut() else { return };
        let state = if n.finished {
            "stopped"
        } else if n.paused {
            "paused"
        } else {
            "playing"
        };
        n.timeline.update(&n.tracks, n.idx, state, n.elapsed_ms, Instant::now(), send_timeline);
    }

    pub(crate) fn report_stop(&mut self) {
        let Some(n) = self.playback.now.as_mut() else { return };
        let t = &mut n.timeline;
        if let Some(track) = t.index.and_then(|i| n.tracks.get(i))
            && t.state != "stopped"
        {
            let at = if t.index == Some(n.idx) { n.elapsed_ms } else { t.elapsed };
            send_timeline(track.rating_key.clone(), "stopped", at, track.duration_ms);
            t.state = "stopped";
        }
    }

    /// 1–5 keys: rate the playing track.
    pub(crate) fn rate_playing(&mut self, stars: u8, cx: &mut Context<Self>) {
        if let Some(tr) = self.playback.now.as_ref().and_then(|n| n.tracks.get(n.idx)).cloned() {
            let shown = self.rating_of(&tr);
            self.rate_track(tr.rating_key, shown, stars, cx);
        }
    }

    /// A track's rating (0–10): set in Crate this session, else from its
    /// details, its album's stats, a fetch, or what the track came with.
    pub(crate) fn rating_of(&self, tr: &Track) -> Option<f32> {
        if let Some(r) = self.session_rating(&tr.rating_key) {
            return r;
        }
        if let Some(Some(d)) = self.track_detail.get(&tr.rating_key) {
            return d.rating;
        }
        if let Some(s) = self.album_detail.get(&tr.album_key).and_then(|a| a.as_ref()).and_then(|a| a.stats.get(&tr.rating_key)) {
            return s.1;
        }
        if let Some(r) = self.fetched_ratings.get(&tr.rating_key) {
            return *r;
        }
        tr.rating
    }

    /// Fetch ratings for tracks whose listing didn't carry them.
    pub(crate) fn fetch_ratings(&mut self, keys: Vec<String>, cx: &mut Context<Self>) {
        if keys.is_empty() {
            return;
        }
        let rx = plex_call(move |c| async move { c.ratings(keys).await });
        cx.spawn(async move |this, cx| match rx.await {
            Ok(Ok(found)) => {
                this.update(cx, |this, cx| {
                    this.fetched_ratings.extend(found);
                    cx.notify();
                })
                .ok();
            }
            Ok(Err(e)) => eprintln!("[crate] ratings: {e:#}"),
            Err(_) => {}
        })
        .detach();
    }

    /// Rate a track 1–5 stars; choosing the current rating clears it.
    /// `shown` is the rating the clicked stars showed.
    pub(crate) fn rate_track(&mut self, rk: String, shown: Option<f32>, stars: u8, cx: &mut Context<Self>) {
        if rk.is_empty() {
            return;
        }
        let current = shown;
        // Clear only when the click matches the stored value exactly; a half-star
        // rating from another client (shown rounded down) gets set, not cleared.
        let new = if current == Some(f32::from(stars * 2)) { None } else { Some(stars * 2) };
        self.rate_on_server(rk, new, false, cx);
    }

    pub(crate) fn rate_album(&mut self, key: String, stars: u8, cx: &mut Context<Self>) {
        let Some(Some(d)) = self.album_detail.get(&key) else { return };
        let shown = self.session_rating(&key).unwrap_or(d.rating);
        let new = if shown == Some(f32::from(stars * 2)) { None } else { Some(stars * 2) };
        self.rate_on_server(key, new, true, cx);
    }

    // Outer None means use the library value. Inner None means explicitly unrated.
    pub(crate) fn session_rating(&self, key: &str) -> Option<Option<f32>> {
        self.pending_ratings.get(key).map(|r| r.latest).or_else(|| self.ratings.get(key).copied())
    }

    pub(crate) fn rate_on_server(&mut self, key: String, rating: Option<u8>, album: bool, cx: &mut Context<Self>) {
        let pending = self.pending_ratings.entry(key.clone()).or_insert(PendingRating { latest: None, remaining: 0, album });
        pending.latest = rating.map(f32::from);
        pending.remaining += 1;
        queue_write(Write::Rate(key, rating, self.rating_tx.clone()));
        cx.notify();
    }

    pub(crate) fn finish_rating(&mut self, result: RatingResult, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_ratings.get_mut(&result.key) else { return };
        // Optimistic clicks never overwrite server details or the resume file.
        if let Some(value) = pending.resolve(result.rating, result.ok) {
            self.ratings.insert(result.key.clone(), value);
            if !pending.album
                && let Some(n) = self.playback.now.as_mut()
            {
                for t in n.tracks.iter_mut().filter(|t| t.rating_key == result.key) {
                    t.rating = value;
                }
            }
        }
        if pending.remaining == 0 {
            self.pending_ratings.remove(&result.key);
            if !result.ok {
                self.say("Couldn't save rating to Plex. Restored the previous rating.");
            }
            cx.notify();
        }
    }
}

pub(crate) struct RatingResult {
    key: String,
    rating: Option<u8>,
    ok: bool,
}

pub(crate) struct PendingRating {
    latest: Option<f32>,
    remaining: usize,
    album: bool,
}

impl PendingRating {
    fn resolve(&mut self, value: Option<u8>, ok: bool) -> Option<Option<f32>> {
        self.remaining -= 1;
        ok.then(|| value.map(f32::from))
    }
}

/// Writes to Plex (timeline reports, ratings) go out one at a time, in
/// order: if a new track's `playing` overtook the previous track's `stopped`,
/// the server would close the old session itself and then count the late
/// `stopped` as a second play; two quick rating clicks must land in order.
enum Write {
    Timeline(String, &'static str, u64, u64),
    Rate(String, Option<u8>, mpsc::UnboundedSender<RatingResult>),
}

static WRITES: std::sync::OnceLock<mpsc::UnboundedSender<Write>> = std::sync::OnceLock::new();
/// Writes queued or in flight, so quitting can wait for them.
static PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn queue_write(w: Write) {
    let tx = WRITES.get_or_init(|| {
        let (tx, mut rx) = mpsc::unbounded_channel::<Write>();
        if let Some((handle, client)) = PLEX.get() {
            let client = client.clone();
            handle.spawn(async move {
                while let Some(w) = rx.recv().await {
                    let r = match &w {
                        Write::Timeline(rk, st, t, d) => client.timeline(rk, st, *t, *d).await,
                        Write::Rate(k, r, tx) => {
                            let result = client.rate(k, *r).await;
                            let _ = tx.send(RatingResult { key: k.clone(), rating: *r, ok: result.is_ok() });
                            result
                        }
                    };
                    if let Err(e) = r {
                        eprintln!("[crate] plex write: {e:#}");
                    }
                    PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
        tx
    });
    PENDING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Err(e) = tx.send(w) {
        if let Write::Rate(key, rating, reply) = e.0 {
            let _ = reply.send(RatingResult { key, rating, ok: false });
        }
        PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn send_timeline(rk: String, state: &'static str, time: u64, duration: u64) {
    if rk.is_empty() || std::env::var_os("CRATE_NO_REPORT").is_some() {
        return;
    }
    queue_write(Write::Timeline(rk, state, time, duration));
}

/// Block (briefly) until queued Plex writes are out; used when quitting.
pub(crate) fn flush_writes(limit: Duration) {
    let t0 = Instant::now();
    while PENDING.load(std::sync::atomic::Ordering::SeqCst) > 0 && t0.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_clicks_restore_the_last_acknowledged_rating() {
        let mut pending = PendingRating { latest: None, remaining: 4, album: false };
        assert_eq!(pending.resolve(Some(8), false), None);
        assert_eq!(pending.resolve(Some(6), true), Some(Some(6.0)));
        assert_eq!(pending.resolve(None, false), None);
        assert_eq!(pending.resolve(None, true), Some(None));
        assert_eq!(pending.remaining, 0);
    }

    #[test]
    fn timeline_orders_transitions_and_throttles_heartbeats() {
        let mut t = Timeline::default();
        let start = t.last_sent;
        let tracks = ["a", "b"].map(|k| Track { rating_key: k.into(), ..Default::default() });
        let mut sent = Vec::new();
        for (sec, idx, state, pos) in [
            (0, 0, "playing", 0),
            (9, 0, "playing", 9000),
            (10, 0, "playing", 10000),
            (11, 0, "playing", 11000),
            (12, 1, "playing", 100),
            (13, 1, "paused", 1100),
            (30, 1, "paused", 1100),
            (31, 1, "stopped", 1100),
            (32, 1, "stopped", 1100),
        ] {
            t.update(&tracks, idx, state, pos, start + Duration::from_secs(sec), |key, state, at, _| sent.push((key, state, at)));
        }
        assert_eq!(
            sent,
            vec![
                ("a".into(), "playing", 0),
                ("a".into(), "playing", 10000),
                ("a".into(), "stopped", 11000),
                ("b".into(), "playing", 100),
                ("b".into(), "paused", 1100),
                ("b".into(), "stopped", 1100),
            ]
        );
    }
}
