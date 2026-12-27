//! Playback queue state, transport commands and the audio engine event loop.
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use crate_audio::audio::{Engine, Event as AudioEvent};
use gpui::Context;

use crate::{
    Crate, account, instance,
    mpris::{Transport, Update as MprisUpdate},
    plex::{Album, Track},
    plex_call, queue, reporting, theme,
};

/// The full Now Playing queue panel also bounds cover prefetch.
pub(crate) const UP_NEXT: usize = 9;

struct PendingGain {
    request: u64,
    requested_again: bool,
}

pub(crate) struct Now {
    /// What started playback: an album title or station name.
    pub(crate) context: String,
    /// Album rating key when an album is the context, or
    /// "playlist:<key>" when a playlist is.
    pub(crate) context_key: Option<String>,
    pub(crate) tracks: Vec<Track>,
    /// Queue page only. Elapsed time changes much more often than the tail.
    upcoming_ms: std::cell::Cell<Option<(usize, u64)>>,
    /// index -> leveling gain the decoder applied, from engine TrackStarted events.
    pub(crate) level: HashMap<usize, f32>,
    /// index -> (source rate, bits), from engine TrackStarted events.
    pub(crate) formats: HashMap<usize, (u32, u32)>,
    /// index -> transcode bitrate (kbps) of what the engine opened; absent = original file.
    pub(crate) transcoded: HashMap<usize, u32>,
    /// Indices the engine played from a local (offline) file.
    pub(crate) local_played: std::collections::HashSet<usize>,
    /// Furthest queue index the engine skipped (couldn't open): counts as
    /// reached for the radio refill, though it was never heard.
    pub(crate) skipped_to: usize,
    /// Album track index the current engine started at, and the offset into it.
    pub(crate) start_idx: usize,
    pub(crate) start_ms: u64,
    /// Engine-relative track index -> start on the played-time clock (us).
    boundaries: Vec<u64>,
    pub(crate) idx: usize,
    pub(crate) elapsed_ms: u64,
    pub(crate) graph_rate: u32,
    pub(crate) paused: bool,
    pub(crate) finished: bool,
    sent_idx: Option<usize>,
    announcement: usize,
    /// Station key to fetch more tracks from as the queue runs low (radio).
    pub(crate) refill: Option<String>,
    pub(crate) refilling: bool,
    /// One past the last queue index the current engine was given.
    pub(crate) engine_end: usize,
    /// Identifies this queue so late replies (radio refills) can't land on another.
    pub(crate) queue_id: u64,
    /// Drop outstanding loudness batches when this queue is replaced.
    gain_reads: crate::services::ReadScope,
    /// Track key -> outstanding background request in this queue.
    pending_gains: HashMap<String, PendingGain>,
    gain_request: u64,
    /// Invalidates drags and clicks whose row indices may have changed.
    edit_seq: u64,
    /// The user stopped, or the engine failed: don't continue on our own.
    pub(crate) stopped: bool,
    pub(crate) timeline: reporting::Timeline,
    /// Current track indices in the original order, always a permutation.
    pub(crate) orig_order: Vec<usize>,
    /// The queue index whose start failed (an Audio error): Play moves past
    /// it instead of retrying it forever.
    failed_at: Option<usize>,
}

impl Now {
    // Appending to the queue must not cancel a useful read. A later
    // request can fail or arrive after the decoder opens the earlier track.
    fn reserve_gains(&mut self, keys: &mut Vec<String>) -> u64 {
        self.gain_request += 1;
        keys.retain(|key| {
            if let Some(pending) = self.pending_gains.get_mut(key) {
                // An append also requests a retry of failed batches. We
                // won't know which keys failed until this read finishes.
                pending.requested_again = true;
                return false;
            }
            self.pending_gains.insert(key.clone(), PendingGain { request: self.gain_request, requested_again: false });
            true
        });
        self.gain_request
    }

    fn finish_gains(&mut self, request: u64, known: &HashMap<String, crate::plex::Gain>) -> Vec<String> {
        // Late completions cannot release keys reserved since leveling was
        // re-enabled. Only an explicit repeat request can trigger a retry.
        self.pending_gains
            .extract_if(|_, pending| pending.request == request)
            .filter_map(|(key, pending)| (pending.requested_again && !known.contains_key(&key)).then_some(key))
            .collect()
    }

    fn cancel_gains(&mut self) {
        self.gain_reads.cancel();
        self.pending_gains.clear();
    }

    pub(crate) fn queue_version(&self) -> (u64, u64) {
        (self.queue_id, self.edit_seq)
    }

    fn tracks_changed(&mut self) {
        self.edit_seq += 1;
        self.upcoming_ms.set(None);
    }

    pub(crate) fn remaining_ms(&self) -> u64 {
        let upcoming = match self.upcoming_ms.get() {
            Some((idx, ms)) if idx == self.idx => ms,
            _ => {
                let ms = self.tracks[self.idx + 1..].iter().map(|t| t.duration_ms).sum();
                self.upcoming_ms.set(Some((self.idx, ms)));
                ms
            }
        };
        upcoming + self.tracks[self.idx].duration_ms.saturating_sub(self.elapsed_ms)
    }

    fn cover_window(&self) -> &[Track] {
        let remaining = &self.tracks[self.idx..];
        &remaining[..remaining.len().min(1 + UP_NEXT)]
    }

    pub(crate) fn stats_album(&self, kept_parts: &HashSet<String>) -> Option<&str> {
        let tr = self.tracks.get(self.idx)?;
        // Track detail refreshes the playing song. A playlist or mix can
        // have been open for hours, so its other songs on the same album
        // still need the album's ratings, even for an in-memory listing.
        let needs_stats = !tr.from_plex_listing || kept_parts.contains(&tr.part_key)
            || self.tracks.iter().any(|other| other.album_key == tr.album_key && other.rating_key != tr.rating_key);
        needs_stats.then_some(tr.album_key.as_str())
    }

    /// A queue brought back from the last session: paused, no engine yet.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restored(
        context: String,
        context_key: Option<String>,
        tracks: Vec<Track>,
        idx: usize,
        elapsed_ms: u64,
        refill: Option<String>,
        orig_order: Vec<usize>,
        queue_id: u64,
    ) -> Self {
        Self {
            start_idx: idx,
            start_ms: elapsed_ms,
            elapsed_ms,
            paused: true,
            refill,
            ..Self::new(context, context_key, tracks, idx, orig_order, queue_id)
        }
    }

    fn new(context: String, context_key: Option<String>, tracks: Vec<Track>, idx: usize, orig_order: Vec<usize>, queue_id: u64) -> Self {
        Now {
            context,
            context_key,
            tracks,
            upcoming_ms: Default::default(),
            formats: HashMap::new(),
            transcoded: HashMap::new(),
            local_played: Default::default(),
            skipped_to: 0,
            level: HashMap::new(),
            start_idx: 0,
            start_ms: 0,
            boundaries: Vec::new(),
            idx,
            elapsed_ms: 0,
            graph_rate: 0,
            paused: false,
            finished: false,
            sent_idx: None,
            announcement: 0,
            refill: None,
            refilling: false,
            engine_end: 0,
            queue_id,
            gain_reads: Default::default(),
            pending_gains: HashMap::new(),
            gain_request: 0,
            edit_seq: 0,
            stopped: false,
            timeline: reporting::Timeline::default(),
            orig_order,
            failed_at: None,
        }
    }
}

/// Keep the first occurrence of each new station pick, even if the same
/// response contains it more than once. Existing queue keys stay borrowed.
pub(crate) fn append_radio(queue: &mut Vec<Track>, batch: Vec<Track>) {
    let mut seen: HashSet<&str> = queue.iter().map(|t| t.rating_key.as_str()).collect();
    let keep: Vec<bool> = batch.iter().map(|t| seen.insert(&t.rating_key)).collect();
    queue.extend(batch.into_iter().zip(keep).filter_map(|(track, keep)| keep.then_some(track)));
}

impl Crate {
    /// Called once after an accepted edit, including radio refills.
    pub(crate) fn queue_changed(&mut self) {
        if let Some(now) = &mut self.playback.now {
            now.tracks_changed();
        }
        self.request_queue_art();
    }

    /// Keep the current track first, even when restoring halfway through
    /// a long queue. The queue and mix lists request other rows on sight.
    pub(crate) fn request_queue_art(&self) {
        let Some(now) = &self.playback.now else { return };
        let tracks = now.cover_window();
        self.art.prefetch(tracks, |request| {
            let _ = self.art_tx.send(crate::plex::ArtJob::Load(request));
        });
        let thumbs = tracks.iter().map(|t| &t.thumb).filter(|k| !k.is_empty() && !self.art.contains_key(k)).cloned().collect::<Vec<_>>();
        if !thumbs.is_empty() {
            let _ = self.art_tx.send(crate::plex::ArtJob::Prioritize(thumbs));
        }
    }

    /// Play `track_key` in the context of its album.
    pub(crate) fn play_track_in_album(&mut self, album_key: &str, track_key: String, cx: &mut Context<Self>) {
        let Some(album) = self.catalog.album_by_key(album_key).cloned() else { return };
        self.request_art(&album);
        self.playback.play_intent += 1;
        let intent = self.playback.play_intent;
        self.with_tracks(album, cx, move |this, album, tracks, cx| {
            // Something else was played since the click.
            if this.playback.play_intent != intent {
                return;
            }
            let Some(start) = tracks.iter().position(|t| t.rating_key == track_key) else {
                // Only possible offline: that track wasn't kept.
                this.say(format!("That track isn't in the offline copy of {}", album.title));
                cx.notify();
                return;
            };
            this.play_tracks(album, tracks, start, cx);
        });
    }

    pub(crate) fn play_album(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(album) = self.album(ix).cloned() else { return };
        self.request_art(&album);
        self.status = format!("Loading {}…", album.title).into();
        cx.notify();
        self.playback.play_intent += 1;
        let intent = self.playback.play_intent;
        self.with_tracks(album, cx, move |this, album, tracks, cx| {
            if this.playback.play_intent == intent && !tracks.is_empty() {
                this.play_tracks(album, tracks, 0, cx);
            }
        });
    }

    /// For a page's play button: `(sounding, here)`. `here` means the queue
    /// was started from `context_key`, so the button is play/pause (which
    /// also carries on after a stop or "stop after this track", as the
    /// player bar does); sounding means it's playing now, so it shows pause.
    pub(crate) fn context_play(&self, context_key: &str) -> (bool, bool) {
        match self.playback.now.as_ref().filter(|n| n.context_key.as_deref() == Some(context_key)) {
            Some(n) => (!n.paused && !n.finished && !n.stopped, true),
            None => (false, false),
        }
    }

    pub(crate) fn play_tracks(&mut self, album: Album, tracks: Vec<Track>, start: usize, cx: &mut Context<Self>) {
        self.start_queue(album.title, Some(album.rating_key), tracks, start, cx);
    }

    /// Play `tracks` from `start`; `context` names what's playing.
    pub(crate) fn start_queue(
        &mut self,
        context: String,
        context_key: Option<String>,
        tracks: Vec<Track>,
        start: usize,
        cx: &mut Context<Self>,
    ) {
        // Every index into `now.tracks` assumes idx < len.
        if start >= tracks.len() {
            self.status = format!("{context}: nothing to play").into();
            cx.notify();
            return;
        }
        self.playback.queue_seq += 1;
        self.playback.play_intent += 1;
        self.playback.stop_after = None;
        // A note is for one named play; any other queue drops it.
        if self.playback.play_note.as_ref().is_some_and(|(ctx, _)| *ctx != context) {
            self.playback.play_note = None;
        }
        self.report_stop();
        let orig_order = (0..tracks.len()).collect();
        let mut now = Now::new(context, context_key, tracks, start, orig_order, self.playback.queue_seq);
        if self.playback.shuffle {
            now.reorder(start + 1, true);
        }
        // Wait only for the tracks about to play. Earlier ones fill in behind.
        let missing = self.missing_gains(&now.tracks[start..(start + 50).min(now.tracks.len())], 0);
        self.playback.now = Some(now);
        self.request_queue_art();
        if missing.is_empty() {
            self.play_from(start, 0, cx);
            if self.leveling != theme::Leveling::Off {
                self.fill_queue_gains(start, cx);
            }
            return;
        }
        let seq = self.playback.queue_seq;
        // The old queue's audio stops now, not when the new one starts, and its
        // poll loop ends so its events can't land on the new queue.
        self.playback.engine = None;
        self.playback.play_gen += 1;
        self.playback.pending_start = Some(seq);
        let rx = plex_call(move |c| async move {
            tokio::time::timeout(Duration::from_millis(1500), c.track_gains(missing)).await.map_err(|_| anyhow::anyhow!("timed out"))?
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            this.update(cx, |this, cx| {
                if let Ok(result) = res {
                    this.apply_gains(result);
                }
                // Start only if this queue is still the one waiting (nothing stopped,
                // paused, skipped or replaced it meanwhile).
                if this.playback.pending_start == Some(seq) && this.playback.engine.is_none() {
                    this.play_from(start, 0, cx);
                }
                if let Some(n) = this.playback.now.as_ref().filter(|n| n.queue_id == seq) {
                    this.fill_queue_gains(n.idx, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Track keys among `tracks` whose loudness isn't known yet (none when
    /// leveling is off), from `from` onward first, then the ones before it.
    pub(crate) fn missing_gains(&self, tracks: &[Track], from: usize) -> Vec<String> {
        if self.leveling == theme::Leveling::Off {
            return Vec::new();
        }
        let from = from.min(tracks.len());
        let mut seen = std::collections::HashSet::new();
        tracks[from..]
            .iter()
            .chain(&tracks[..from])
            .filter(|t| !crate::providers::external(&t.rating_key) && !self.gains.contains_key(&t.rating_key) && seen.insert(t.rating_key.as_str()))
            .map(|t| t.rating_key.clone())
            .collect()
    }

    /// Collect only missing keys, without copying the whole queue.
    pub(crate) fn fill_queue_gains(&mut self, from: usize, cx: &mut Context<Self>) {
        if self.leveling == theme::Leveling::Off {
            if let Some(now) = self.playback.now.as_mut() {
                now.cancel_gains();
            }
            return;
        }
        let Some(now) = &self.playback.now else { return };
        self.fetch_gains(self.missing_gains(&now.tracks, from), cx);
    }

    /// Retune only unopened tracks. Compute the gains outside the decoder
    /// lock and keep all prepared sources, offsets and fades intact.
    pub(crate) fn sync_queue_gains(&mut self) {
        if self.offline.job.is_some() {
            // An in-progress album may already have new local copies.
            self.sync_upcoming();
            return;
        }
        let (Some(engine), Some(now)) = (&self.playback.engine, &self.playback.now) else { return };
        if engine.is_closed() {
            return;
        }
        let started = engine.started();
        let Some(tracks) = now.tracks.get(now.start_idx + started..now.engine_end) else { return };
        let gains: Vec<_> = tracks.iter().map(|t| self.level_gain(t)).collect();
        engine.set_upcoming_gains(started, &gains);
    }

    /// The cache is shared across queues. A late answer may affect a
    /// manual start or a replacement queue with some of the same songs.
    pub(crate) fn apply_gains(&mut self, result: anyhow::Result<Vec<(String, crate::plex::Gain)>>) {
        let found = match result {
            Ok(found) => found,
            Err(e) => {
                eprintln!("[crate] loudness: {e:#}");
                Vec::new()
            }
        };
        let retune = !found.is_empty() && self.leveling != theme::Leveling::Off;
        self.gains.extend(found);
        // Even a failed batch may coincide with a newly available file.
        if retune || self.offline.job.is_some() {
            self.sync_queue_gains();
        }
    }

    fn fetch_gains(&mut self, mut missing: Vec<String>, cx: &mut Context<Self>) {
        let Some(now) = self.playback.now.as_mut() else { return };
        let queue = now.queue_id;
        let request = now.reserve_gains(&mut missing);
        if missing.is_empty() {
            return;
        }
        let rx = now.gain_reads.read(move |c| async move { c.track_gains(missing).await });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            this.update(cx, |this, cx| {
                if let Ok(res) = result {
                    this.apply_gains(res);
                }
                if let Some(now) = this.playback.now.as_mut().filter(|n| n.queue_id == queue) {
                    let retry = now.finish_gains(request, &this.gains);
                    if !retry.is_empty() {
                        this.fetch_gains(retry, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn art_path(album_key: &str) -> std::path::PathBuf {
        crate::plex::audio_cache_dir().join(format!("art-{}-{album_key}.jpg", account::scope()))
    }

    /// (Re)start the engine at album track `idx`, `ms` into it.
    pub(crate) fn play_from(&mut self, idx: usize, ms: u64, cx: &mut Context<Self>) {
        // Read first, so an early return can't leave it set for a later play.
        let start_paused = std::mem::take(&mut self.playback.start_paused);
        // The track a user action started (a seek restarts the current one).
        self.playback.user_jump = Some(idx);
        // Jumping past the stop point, or back to an earlier track, ends "stop
        // after" (and the engine gets the whole queue again).
        if let Some(s) = self.playback.stop_after
            && let Some(cur) = self.playback.now.as_ref().map(|n| n.idx)
            && (idx > s || idx < cur)
        {
            self.playback.stop_after = None;
        }
        // An explicit start supersedes a queue waiting on loudness.
        self.playback.pending_start = None;
        // The new engine reports its own gains; don't show the old one's meanwhile.
        if let Some(n) = self.playback.now.as_mut() {
            n.level.clear();
            n.transcoded.clear();
            n.local_played.clear();
            n.formats.clear();
            n.skipped_to = 0;
        }
        let Some(now) = self.playback.now.as_mut() else { return };
        if idx >= now.tracks.len() {
            return;
        }
        now.timeline.before_seek(idx, ms, now.elapsed_ms, &now.tracks[idx]);
        self.playback.engine = None; // dropping stops the old one
        let Some(now) = self.playback.now.as_ref() else { return };
        let tracks = &now.tracks;
        let range = self.engine_slice(tracks, idx);
        let queue = self.starting_sources(&tracks[range.clone()], ms);
        let eq = self.eq_gains();
        let Some(now) = self.playback.now.as_mut() else { return };
        match Engine::play_from(queue, ms, self.playback.target.clone()) {
            Ok(e) => {
                if start_paused {
                    // Before the stream activates, so nothing is heard.
                    e.set_active(false);
                }
                e.set_volume(self.playback.volume.powi(3));
                e.set_eq(eq);
                self.playback.engine = Some(e);
                now.start_idx = idx;
                now.start_ms = ms;
                now.boundaries.clear();
                now.idx = idx;
                now.elapsed_ms = ms;
                now.paused = start_paused;
                now.failed_at = None;
                now.finished = false;
                now.stopped = false;
                now.engine_end = range.end;
                // A note for the play that just started (e.g. which marked album seeded radio).
                match self.playback.play_note.take() {
                    Some((ctx, note)) if ctx == now.context => self.status = format!("Playing {} · {note}", now.context).into(),
                    // Seeks and resumes (ms > 0) restart the engine too; only a fresh start says so.
                    _ if ms == 0 && !start_paused => self.status = format!("Playing {}", now.context).into(),
                    _ => {}
                }
                let _ = self.mpris.send(MprisUpdate::Status { playing: !start_paused, stopped: false });
                if ms > 0 {
                    let _ = self.mpris.send(MprisUpdate::Seeked(ms));
                }
                self.request_queue_art();
            }
            Err(e) => self.status = format!("Audio error: {e:#}").into(),
        }
        self.playback.play_gen += 1;
        let gen_id = self.playback.play_gen;
        // Poll only while this engine is current (idle stays ~0%).
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let keep = this.update(cx, |this, cx| this.playback.play_gen == gen_id && this.poll_engine(cx)).unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn transport(&mut self, t: Transport, cx: &mut Context<Self>) {
        // These work with nothing playing.
        match t {
            Transport::Raise => {
                // Ask Hyprland now: a hidden window may not render to act on the flag.
                instance::focus_hint();
                self.ui.raise_requested = true;
                cx.notify();
                return;
            }
            Transport::SetVolume(v) => return self.set_volume(v, cx),
            Transport::SetShuffle(on) => return self.set_modes(Some(on), None, cx),
            Transport::SetRepeat(r) => return self.set_modes(None, Some(r), cx),
            _ => {}
        }
        // Pause and Stop cancel a queue still waiting on loudness; anything that
        // starts playback goes through play_from, which supersedes it. A no-op
        // (Next at the end) leaves the wait alone.
        if cancels_play(t, self.playback.now.as_ref().is_some_and(|n| !n.paused && !n.finished)) {
            // Invalidate album, station and mix requests even before a queue exists.
            self.playback.play_intent += 1;
            self.playback.pending_start = None;
        }
        let Some(now) = self.playback.now.as_mut() else { return };
        let (idx, elapsed, n) = (now.idx, now.elapsed_ms, now.tracks.len());
        eprintln!("[crate] transport {t:?}");
        match t {
            Transport::PlayPause | Transport::Play | Transport::Pause => {
                let want_pause = match t {
                    Transport::Play => false,
                    Transport::Pause => true,
                    _ => !now.paused,
                };
                if now.finished {
                    // After a finish (paused stays false), PlayPause means play again:
                    // from the top at the end of the queue, else from the current
                    // track (an error or a radio refill that ran dry mid-queue).
                    if !matches!(t, Transport::Pause) {
                        // Stopped there on purpose: the engine was given nothing
                        // past this track though more is queued.
                        // (Not after Stop or an error mid-track: that track resumes.)
                        let stopped_here = !now.stopped
                            && (self.playback.stop_after == Some(idx)
                                || (now.engine_end == idx + 1 && idx + 1 < n && self.playback.repeat != queue::Repeat::One));
                        self.playback.stop_after = None;
                        let from = if idx + 1 >= n {
                            0
                        } else if stopped_here {
                            // Stopped on purpose after this track: go on.
                            idx + 1
                        } else if now.failed_at == Some(idx) {
                            // That track couldn't start: go on to the next.
                            idx + 1
                        } else {
                            idx
                        };
                        self.play_from(from, 0, cx);
                    }
                    return;
                }
                if want_pause {
                    self.playback.pending_start = None;
                }
                let duration = now.tracks[idx].duration_ms;
                now.paused = want_pause;
                if want_pause {
                    self.save_resume();
                }
                if let Some(e) = &self.playback.engine {
                    e.set_active(!want_pause);
                } else if !want_pause {
                    // Output loss during the final drain can leave the clock
                    // at EOF. Reopening there fails on some formats.
                    let to = seek_position(elapsed, duration);
                    self.play_from(idx, to, cx);
                    return;
                }
                let _ = self.mpris.send(MprisUpdate::Status { playing: !want_pause, stopped: false });
                cx.notify();
            }
            Transport::Next => {
                if idx + 1 < n {
                    self.play_from(idx + 1, 0, cx);
                } else if self.playback.repeat == queue::Repeat::All && n > 0 && now.refill.is_none() {
                    // Repeat All: Next at the end wraps to the top.
                    self.play_from(0, 0, cx);
                }
            }
            Transport::Prev => {
                if elapsed > 3000 || idx == 0 {
                    self.play_from(idx, 0, cx);
                } else {
                    self.play_from(idx - 1, 0, cx);
                }
            }
            Transport::Seek(off) => {
                let len = now.tracks[idx].duration_ms;
                let to = (elapsed as i64 + off).clamp(0, len.saturating_sub(1000) as i64) as u64;
                // A seek while paused stays paused.
                self.playback.start_paused = now.paused && !now.finished;
                self.play_from(idx, to, cx);
            }
            Transport::SeekTrack(queue, announcement, ms) => {
                if now.sent_idx == Some(now.idx) && (queue, announcement) == (now.queue_id, now.announcement) {
                    self.transport(Transport::SetPosition(ms), cx);
                }
            }
            Transport::SetPosition(ms) => {
                // Clamped like relative seeks: a seek to the very end (a drag
                // released at the right edge, MPRIS) is a fatal seek error.
                let len = now.tracks[idx].duration_ms;
                let to = seek_position(ms, len);
                self.playback.start_paused = now.paused && !now.finished;
                self.play_from(idx, to, cx);
            }
            Transport::SetShuffle(_) | Transport::SetRepeat(_) | Transport::SetVolume(_) | Transport::Raise => {}
            Transport::Stop => {
                self.playback.engine = None;
                now.finished = true;
                now.stopped = true;
                self.report_stop();
                let Some(now) = self.playback.now.as_mut() else { return };
                now.paused = true;
                let _ = self.mpris.send(MprisUpdate::Status { playing: false, stopped: true });
                cx.notify();
            }
        }
    }

    /// Returns false once playback is over.
    fn poll_engine(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some(engine), Some(now)) = (self.playback.engine.as_ref(), self.playback.now.as_mut()) else { return false };
        // A paused engine can still lose its output, advance its clock as it
        // settles or deliver metadata. Only a quiet poll can skip the redraw.
        let before = (now.idx, now.elapsed_ms, now.graph_rate);
        let mut redraw = !now.paused;
        let mut failed = false;
        while let Ok(ev) = engine.events.try_recv() {
            redraw = true;
            match ev {
                AudioEvent::TrackStarted { index, label, source_rate, bits, at_us, gain, .. } => {
                    // The engine's queue must match ours, or the UI shows the wrong track.
                    let want = now.tracks.get(now.start_idx + index).and_then(|t| t.part_key.split('/').nth(3)).unwrap_or("?");
                    if want != "?" && !label.contains(&format!("part-{want}.")) {
                        eprintln!("[crate] queue mismatch at {}: engine opened {label}, expected part {want}", now.start_idx + index);
                    } else if std::env::var_os("CRATE_TRACE").is_some() {
                        eprintln!("[crate] engine opened {label} for #{}", now.start_idx + index);
                    }
                    now.formats.insert(now.start_idx + index, (source_rate, bits));
                    // Local files are labelled by file name, streams "plex:...".
                    if label.starts_with("plex:") {
                        now.local_played.remove(&(now.start_idx + index));
                    } else {
                        now.local_played.insert(now.start_idx + index);
                    }
                    match transcoded_kbps(&label) {
                        Some(k) => now.transcoded.insert(now.start_idx + index, k),
                        None => now.transcoded.remove(&(now.start_idx + index)),
                    };
                    // What the decoder really applies to this playback (not what we last asked for).
                    now.level.insert(now.start_idx + index, gain);
                    // A skipped track before this one gets a zero-length slot.
                    while now.boundaries.len() < index {
                        now.boundaries.push(at_us);
                    }
                    if now.boundaries.len() == index {
                        now.boundaries.push(at_us);
                    }
                }
                AudioEvent::Skipped { index, error, partial } => {
                    let title = now.tracks.get(now.start_idx + index).map(|t| t.title.clone()).unwrap_or_default();
                    eprintln!("[crate] skipped #{} {title}: {error}", now.start_idx + index);
                    now.skipped_to = now.skipped_to.max(now.start_idx + index);
                    let what = if partial { "stopped part-way" } else { "couldn't load it" };
                    self.status = format!("Skipped \u{201c}{title}\u{201d}: {what} ({error})").into();
                }
                AudioEvent::Reconnected { from, to, silent_ms } => {
                    eprintln!("[crate] rate change {from} -> {to}: {silent_ms:.1} ms");
                }
                AudioEvent::Finished => now.finished = true,
                AudioEvent::OutputError(e) => {
                    // A paused queue without an engine resumes at the played clock
                    // on Play, including when the last track was interrupted.
                    self.status = format!("Audio output lost: {e}. Press Play to retry.").into();
                    now.paused = true;
                    now.finished = false;
                    failed = true;
                }
                AudioEvent::Error(e) => {
                    eprintln!("[crate] audio: {e}");
                    self.status = format!("Audio error: {e}").into();
                    now.finished = true;
                    now.stopped = true;
                    // Only a start that never got going; a mid-track failure
                    // leaves the track to be played again.
                    if now.elapsed_ms <= now.start_ms + 500 {
                        now.failed_at = Some(now.idx);
                    }
                    failed = true;
                }
                AudioEvent::FirstAudio { ms_since_play } => {
                    eprintln!("[crate] first audio {ms_since_play:.0} ms");
                }
            }
        }
        let played_us = engine.stats.played_us.load(std::sync::atomic::Ordering::Relaxed);
        now.graph_rate = engine.stats.graph_rate.load(std::sync::atomic::Ordering::Relaxed);
        // Current track: the last engine boundary at or before the played clock.
        let rel = now.boundaries.iter().rposition(|&b| b <= played_us).unwrap_or(0);
        let base = now.boundaries.get(rel).copied().unwrap_or(0);
        now.idx = (now.start_idx + rel).min(now.tracks.len().saturating_sub(1));
        now.elapsed_ms = (played_us - base.min(played_us)) / 1000 + if rel == 0 { now.start_ms } else { 0 };

        // Cover arrived after the track was announced: write it and re-announce.
        let cur = &now.tracks[now.idx];
        let art = Self::art_path(&cur.album_key);
        let new_art = !art.exists() && self.art.get(&cur.thumb).is_some_and(|img| std::fs::write(&art, img.bytes()).is_ok());
        let announced = now.sent_idx != Some(now.idx);
        redraw |= announced || new_art || before != (now.idx, now.elapsed_ms, now.graph_rate);
        if announced {
            // Queue edits can put a different song at a previously played index.
            now.announcement += 1;
        }
        if announced || new_art {
            now.sent_idx = Some(now.idx);
            let tr = &now.tracks[now.idx];
            let art = Self::art_path(&tr.album_key);
            let _ = self.mpris.send(MprisUpdate::Track {
                id: format!("{}_{}", now.queue_id, now.announcement),
                title: tr.title.clone(),
                artist: tr.artist.clone(),
                album: tr.album_title.clone(),
                length_ms: tr.duration_ms,
                art_url: art.exists().then(|| format!("file://{}", art.display())),
            });
        }
        let tr = &now.tracks[now.idx];
        let rk = tr.rating_key.clone();
        // A detail fetch that failed gets one retry each time the track is
        // announced (it starts), not on every poll.
        if announced {
            if matches!(self.player_colors.get(&tr.album_key), Some(crate::now_playing::PlayerColors::Failed)) {
                self.player_colors.remove(&tr.album_key);
            }
            self.request_queue_stats(cx);
            self.request_queue_art();
            self.detail_failed.remove(&rk);
            self.save_resume();
            // Past the stop point. If the engine had already opened the next
            // track when "stop after" was set (its last seconds), stop now,
            // paused at that track's start; a skip past it just ends it.
            // Whether this track started because of the user (Next, a click,
            // a new queue) rather than the queue playing on.
            let cur = self.playback.now.as_ref().map(|n| n.idx);
            let jumped = self.playback.user_jump.take().is_some_and(|j| Some(j) == cur);
            if let Some(stop) = self.playback.stop_after
                && let Some(idx) = cur
                && idx > stop
            {
                self.playback.stop_after = None;
                if idx == stop + 1 && !jumped {
                    self.playback.start_paused = true;
                    self.play_from(idx, 0, cx);
                    self.say("Stopped after that track, as asked");
                }
            }
        }
        self.request_track_detail(rk, cx);
        self.guest_dj_tick(cx);
        let Some(now) = self.playback.now.as_mut() else { return false };
        // Radio: fetch the next window when two tracks from the end.
        if !now.refilling
            && now.idx.max(now.skipped_to) + 2 >= now.tracks.len()
            && let Some(key) = now.refill.clone()
        {
            now.refilling = true;
            let qid = now.queue_id;
            let rx = fetch_more(key);
            cx.spawn(async move |this, cx| {
                let res = rx.await;
                this.update(cx, |this, cx| {
                    // Another queue started meanwhile: these tracks aren't for it.
                    let Some(now) = this.playback.now.as_mut().filter(|n| n.queue_id == qid) else { return };
                    now.refilling = false;
                    // Radio was turned off for this queue meanwhile (Clear upcoming).
                    if now.refill.is_none() {
                        return;
                    }
                    match res {
                        Ok(Ok(more)) => {
                            let start = now.tracks.len();
                            append_radio(&mut now.tracks, more);
                            if now.tracks.len() == start {
                                now.refill = None; // station ran dry
                                // The engine may already have finished: repeat-all wraps now.
                                if now.finished && !now.stopped {
                                    this.repeat_on_finish(cx);
                                }
                                cx.notify();
                                return;
                            }
                            now.orig_order.extend(start..now.tracks.len());
                            // Gapless: hand them to the running engine (unless it already finished,
                            // or repeat-one keeps it to the current track).
                            if this.playback.repeat != queue::Repeat::One
                                && let Some(e) = this.playback.engine.as_ref()
                                && let Some(n) = this.playback.now.as_ref()
                                && n.engine_end == start
                                && this.playback.stop_after.is_none_or(|s| n.engine_end <= s)
                                && e.append(this.sources(&n.tracks[start..], n.tracks.get(start - 1)))
                            {
                                // Appended at unity if their loudness isn't known yet; retune once it is.
                                let missing = this.missing_gains(&n.tracks[start..], 0);
                                if let Some(n) = this.playback.now.as_mut() {
                                    n.engine_end = n.tracks.len();
                                }
                                this.fetch_gains(missing, cx);
                            }
                            this.queue_changed();
                            this.request_queue_stats(cx);
                            // The engine already ran out while we fetched: continue now.
                            if let Some(n) = this.playback.now.as_ref()
                                && n.finished
                                && !n.stopped
                                && n.engine_end < n.tracks.len()
                                && this.playback.stop_after.is_none_or(|s| n.engine_end <= s)
                            {
                                let from = n.engine_end;
                                this.play_from(from, 0, cx);
                            }
                            cx.notify();
                        }
                        Ok(Err(e)) => {
                            // Don't retry on every poll; the queue ends where it is.
                            eprintln!("[crate] refill: {e:#}");
                            now.refill = None;
                            if now.finished && !now.stopped {
                                this.repeat_on_finish(cx);
                            }
                            cx.notify();
                        }
                        Err(_) => {}
                    }
                })
                .ok();
            })
            .detach();
        }
        // The engine reached the end of its queue but the queue has grown.
        // ("Stop after" ends it at its track: that's why the engine got no more.)
        let stop_here = self.playback.stop_after.is_some_and(|s| now.engine_end > s);
        if now.finished && !failed && !now.stopped && !stop_here && now.engine_end < now.tracks.len() && self.playback.repeat != queue::Repeat::One {
            let from = now.engine_end;
            self.play_from(from, 0, cx);
            return false;
        }
        if now.finished && !failed && !stop_here && self.repeat_on_finish(cx) {
            return false;
        }
        let Some(now) = self.playback.now.as_mut() else { return false };
        let _ = self.mpris.send(MprisUpdate::Position(now.elapsed_ms));
        if now.finished {
            let _ = self.mpris.send(MprisUpdate::Status { playing: false, stopped: true });
        }
        if redraw {
            cx.notify();
        }
        let keep = !failed && !now.finished;
        if failed && !now.finished {
            let _ = self.mpris.send(MprisUpdate::Status { playing: false, stopped: false });
            self.save_resume();
        }
        self.report();
        if failed {
            // Stop the pipeline; Drop stops both engine threads.
            self.playback.engine = None;
        }
        keep
    }
}

pub(crate) fn seek_position(ms: u64, len: u64) -> u64 {
    if len > 0 { ms.min(len.saturating_sub(1000)) } else { ms }
}

fn cancels_play(command: Transport, playing: bool) -> bool {
    matches!(command, Transport::Stop | Transport::Pause) || (playing && matches!(command, Transport::PlayPause))
}

/// The bitrate in a transcoded stream's engine label (`…part-<id>.tx<kbps>.ogg`,
/// or `.mp3` from before Opus).
fn transcoded_kbps(label: &str) -> Option<u32> {
    // `part-<id>.tx<kbps>.ogg`, or `.tx<kbps>.at<secs>.ogg` for a transcode
    // started at a seek point.
    let rest = label.rsplit_once(".tx")?.1;
    if !(rest.ends_with(".ogg") || rest.ends_with(".mp3")) {
        return None;
    }
    rest.split('.').next()?.parse().ok()
}

fn fetch_more(key: String) -> tokio::sync::oneshot::Receiver<anyhow::Result<Vec<Track>>> {
    plex_call(move |c| async move {
        match key.strip_prefix("query:") {
            Some(filter) => {
                let section = crate::section();
                c.random_tracks(&section, filter, 100).await
            }
            None => c.play_queue(&key).await.map(|(_, t)| t),
        }
    })
}

#[cfg(test)]
mod transcode_tests {
    #[test]
    fn label_kbps() {
        assert_eq!(super::transcoded_kbps("plex:part-46213.tx128.mp3"), Some(128));
        assert_eq!(super::transcoded_kbps("plex:part-46213.tx192.ogg"), Some(192));
        assert_eq!(super::transcoded_kbps("plex:part-46213.flac"), None);
        assert_eq!(super::transcoded_kbps("plex:part-46213.mp3"), None);
        assert_eq!(super::transcoded_kbps("song.txt.mp3"), None);
        assert_eq!(super::transcoded_kbps("plex:part-46213.tx192.at150.ogg"), Some(192));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_keep_outstanding_gains_and_retry_only_released_keys() {
        let mut now = Now::new(String::new(), None, vec![Track::default()], 0, vec![0], 1);
        let mut a = vec!["a".into()];
        let first = now.reserve_gains(&mut a);
        let mut ab = vec!["b".into(), "a".into()];
        let second = now.reserve_gains(&mut ab);
        assert_eq!(ab, ["b"]);
        // B failed. A is still in flight and should not be requested again.
        let known = HashMap::from([("a".into(), crate::plex::Gain::default())]);
        assert!(now.finish_gains(second, &known).is_empty());
        let mut retry = vec!["a".into(), "b".into()];
        let third = now.reserve_gains(&mut retry);
        assert_eq!(retry, ["b"]);
        assert!(now.finish_gains(first, &known).is_empty());
        assert_eq!(now.pending_gains.len(), 1);

        now.cancel_gains();
        let mut again = vec!["b".into()];
        let replacement = now.reserve_gains(&mut again);
        assert_eq!(again, ["b"]);
        assert!(now.finish_gains(third, &known).is_empty());
        assert_eq!(now.pending_gains["b"].request, replacement);
    }

    #[test]
    fn append_during_partial_failure_retries_only_unanswered_keys_once() {
        let mut now = Now::new(String::new(), None, vec![Track::default()], 0, vec![0], 1);
        let mut keys: Vec<_> = (0..51).map(|i| i.to_string()).collect();
        let read = now.reserve_gains(&mut keys);
        // A failed first batch is still reserved while the second is
        // pending. Two appends ask for the same keys during this time.
        for added in ["51", "52"] {
            let mut more = keys.clone();
            more.push(added.into());
            now.reserve_gains(&mut more);
            assert_eq!(more, [added]);
        }
        let known = HashMap::from([("50".into(), crate::plex::Gain::default())]);
        let mut retry = now.finish_gains(read, &known);
        assert_eq!(retry.len(), 50);
        assert!(retry.iter().all(|key| key.parse::<usize>().unwrap() < 50));
        let repeat = now.reserve_gains(&mut retry);
        // Even if this retry fails, it must not start a retry loop.
        assert!(now.finish_gains(repeat, &known).is_empty());
    }

    #[test]
    fn cached_plex_playlists_refresh_sibling_ratings_on_playback() {
        let track = |id: &str, album: &str| Track {
            rating_key: id.into(), album_key: album.into(), from_plex_listing: true, rating: Some(8.), ..Default::default()
        };
        let tracks = vec![track("1", "a"), track("2", "b")];
        let mut queue = Now::new(String::new(), Some("playlist:1".into()), tracks, 0, vec![0, 1], 1);
        assert_eq!(queue.stats_album(&HashSet::new()), None);
        append_radio(&mut queue.tracks, vec![track("3", "a")]);
        assert_eq!(queue.stats_album(&HashSet::new()), Some("a"));
        queue.idx = 1;
        assert_eq!(queue.stats_album(&HashSet::new()), None);
    }

    #[test]
    fn saved_plex_ratings_need_refresh_but_fresh_listings_do_not() {
        let tracks = vec![Track {
            rating_key: "1".into(), album_key: "2".into(), part_key: "file".into(), rating: Some(8.),
            from_plex_listing: true, ..Default::default()
        }];
        let fresh = Now::new(String::new(), None, tracks, 0, vec![0], 1);
        let disk = serde_json::to_vec(&fresh.tracks).unwrap();
        let saved = Now::restored(String::new(), None, serde_json::from_slice(&disk).unwrap(), 0, 0, None, vec![0], 1);
        // The restored mix page keeps a copy even after another queue plays.
        let replay = Now::new(String::new(), Some("mix:builder:test".into()), saved.tracks.clone(), 0, vec![0], 2);
        assert_eq!(replay.stats_album(&HashSet::new()), Some("2"));
        assert_eq!(fresh.stats_album(&HashSet::new()), None);
        assert_eq!(fresh.stats_album(&HashSet::from(["file".into()])), Some("2"));
        assert_eq!(saved.stats_album(&HashSet::new()), Some("2"));
    }

    #[test]
    fn cover_window_tracks_seeks_reordering_and_the_end_of_the_queue() {
        let tracks = (0..500).map(|i| Track { thumb: i.to_string(), ..Default::default() }).collect();
        let mut now = Now::restored(String::new(), None, tracks, 250, 0, None, (0..500).collect(), 1);
        let covers = |n: &Now| n.cover_window().iter().map(|t| t.thumb.clone()).collect::<Vec<_>>();
        assert_eq!(covers(&now), (250..260).map(|i| i.to_string()).collect::<Vec<_>>());
        now.idx += 1;
        now.tracks.swap(252, 490);
        assert_eq!(&covers(&now)[..2], ["251", "490"]);
        assert_eq!(covers(&now).last().unwrap(), "260");
        now.idx = 499;
        assert_eq!(covers(&now), ["499"]);
    }

    #[test]
    fn radio_filters_existing_and_repeated_picks_in_station_order() {
        let tracks = |keys: &[&str]| keys.iter().map(|k| Track { rating_key: k.to_string(), ..Default::default() }).collect();
        let mut queue = tracks(&["a", "a"]);
        append_radio(&mut queue, tracks(&["b", "a", "c", "b"]));
        append_radio(&mut queue, tracks(&["a", "c"]));
        assert_eq!(queue.iter().map(|t| t.rating_key.as_str()).collect::<Vec<_>>(), ["a", "a", "b", "c"]);
    }

    #[test]
    fn remaining_time_counts_the_tail_even_after_seeking_past_the_current_track() {
        let tracks = [100, 200, 300].map(|duration_ms| Track { duration_ms, ..Default::default() });
        let mut now = Now::restored(String::new(), None, tracks.into(), 0, 80, None, vec![0, 1, 2], 1);
        assert_eq!(now.remaining_ms(), 520);
        now.elapsed_ms = 120;
        assert_eq!(now.remaining_ms(), 500);
        now.idx = 1;
        assert_eq!(now.remaining_ms(), 380);
    }

    #[test]
    fn inserting_during_a_drag_invalidates_the_row_and_running_time() {
        let tracks = ["x", "a", "a", "b"].map(|k| Track { rating_key: k.into(), duration_ms: 100, ..Default::default() });
        let mut now = Now::restored(String::new(), None, tracks.into(), 0, 0, None, (0..4).collect(), 1);
        let dragged = now.queue_version();
        assert_eq!(now.remaining_ms(), 400);
        now.tracks.insert(1, Track { rating_key: "y".into(), duration_ms: 200, ..Default::default() });
        now.tracks_changed();
        assert_eq!(now.tracks[2].rating_key, "a");
        assert_ne!(now.queue_version(), dragged);
        assert_eq!(now.remaining_ms(), 600);
    }

    #[test]
    fn retry_avoids_eof_and_preserves_unknown_lengths() {
        assert_eq!(seek_position(60000, 60000), 59000);
        assert_eq!(seek_position(60001, 60000), 59000);
        assert_eq!(seek_position(500, 500), 0);
        assert_eq!(seek_position(25000, 60000), 25000);
        assert_eq!(seek_position(25000, 0), 25000);
    }

    #[test]
    fn pause_and_stop_cancel_deferred_starts_even_without_a_queue() {
        for playing in [false, true] {
            assert!(cancels_play(Transport::Pause, playing));
            assert!(cancels_play(Transport::Stop, playing));
            assert_eq!(cancels_play(Transport::PlayPause, playing), playing);
            assert!(!cancels_play(Transport::SetVolume(0.5), playing));
        }
    }
}
