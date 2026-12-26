//! Home requests, retry policy and deferred enrichment of the displayed page.
use crate::{
    Crate, pins,
    plex::{self, Home},
    plex_call, startup_mark,
};
use gpui::Context;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct Refresh {
    pub(crate) loading: bool,
    pub(crate) reload_sources: bool,
    pub(crate) error: Option<String>,
    failures: usize,
    last_success: Option<Instant>,
    attempt: u64,
    // Only successful loads replace the page that owns deferred artwork and formats.
    snapshot: u64,
    playlists: u64,
    playlist_positions: std::collections::HashMap<String, usize>,
}

async fn home_reply(rx: oneshot::Receiver<anyhow::Result<Home>>) -> anyhow::Result<Home> {
    rx.await.map_err(|_| anyhow::anyhow!("Home request stopped before replying"))?
}

impl Refresh {
    pub(crate) fn due(&self) -> bool {
        !self.loading && self.error.is_none() && self.last_success.is_some_and(|t| t.elapsed() > Duration::from_secs(600))
    }

    pub(crate) fn playlists_changed(&mut self) {
        self.playlists += 1;
    }

    fn begin(&mut self) -> Option<(u64, u64)> {
        if self.loading {
            return None;
        }
        self.loading = true;
        self.attempt += 1;
        Some((self.attempt, self.playlists))
    }

    fn loaded(&mut self) {
        self.loading = false;
        self.snapshot = self.attempt;
        self.last_success = Some(Instant::now());
        self.error = None;
        self.failures = 0;
    }

    fn visible<'a>(&self, snapshot: u64, home: &'a mut Option<Home>) -> Option<&'a mut Home> {
        home.as_mut().filter(|_| snapshot == self.snapshot)
    }

    fn failed(&mut self, error: String) -> Duration {
        self.loading = false;
        self.error = Some(error);
        let seconds = [5, 15, 30, 60][self.failures.min(3)];
        self.failures += 1;
        Duration::from_secs(seconds)
    }

    fn retry_due(&self, attempt: u64) -> bool {
        self.error.is_some() && self.attempt == attempt
    }
}

impl Crate {
    pub(crate) fn playlists(&self) -> &[plex::Playlist] {
        self.home.as_ref().map(|h| h.playlists.as_slice()).unwrap_or_default()
    }

    pub(crate) fn listed_playlist(&self, key: &str) -> Option<&plex::Playlist> {
        self.playlists().get(*self.refresh.playlist_positions.get(key)?)
    }

    /// Called whenever Home or its playlists are replaced. The grid requests
    /// art as rows appear, so only prefetch Home and the sidebar's covers.
    pub(crate) fn index_playlists(&mut self) {
        self.refresh.playlist_positions = self.playlists().iter().enumerate()
            .map(|(i, p)| (p.rating_key.clone(), i)).collect();
        let pinned = self.pins.iter().filter(|p| p.kind == pins::PinKind::Playlist)
            .filter_map(|pin| self.listed_playlist(&pin.key));
        for p in pinned.chain(self.playlists().iter().take(8)) {
            self.request_thumb(&p.thumb);
        }
        // The search debounce can finish before Home supplies its playlists.
        if self.ui.palette {
            self.request_search_art();
        }
    }

    /// Fetch Home (hubs, playlists, stations). A failure retries with
    /// backoff; a successful load is refreshed when the window comes back
    /// after a while.
    pub(crate) fn load_home(&mut self, cx: &mut Context<Self>) {
        let Some((load_gen, lists_gen)) = self.refresh.begin() else { return };
        // Each retry starts an independent task, even if the previous task exited early.
        let section = crate::section();
        let response = plex_call(move |client| async move {
            if load_gen == 1 {
                startup_mark("home requested");
            }
            let home = client.home(&section).await;
            if load_gen == 1 {
                startup_mark("home fetched");
            }
            home
        });
        cx.spawn(async move |this, cx| {
            let mut res = home_reply(response).await;
            this.update(cx, |this, cx| {
                // Test hook: fail the first N loads of the session.
                static FAILED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if std::env::var("CRATE_HOME_FAIL")
                    .ok()
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_some_and(|n| FAILED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < n)
                {
                    res = Err(anyhow::anyhow!("test: hubs failed"));
                }
                let error = match res {
                    Ok(mut home) => {
                        let retry = home.retry.take();
                        if retry.is_none() {
                            this.refresh.loaded();
                        } else {
                            this.refresh.snapshot = load_gen;
                        }
                        // A playlist edit since this load began reloaded the
                        // list: keep that newer one.
                        if this.refresh.playlists != lists_gen
                            && let Some(h) = this.home.as_ref()
                        {
                            home.playlists = h.playlists.clone();
                        }
                        this.home_loaded(home, cx);
                        retry
                    }
                    Err(e) => Some(format!("{e:#}")),
                };
                if let Some(error) = error {
                    eprintln!("[crate] hubs: {error}");
                    let wait = this.refresh.failed(error);
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(wait).await;
                        this.update(cx, |this, cx| {
                            // Only the latest load's timer: a Retry click or
                            // another load since has its own.
                            if this.refresh.retry_due(load_gen) {
                                this.load_home(cx);
                            }
                        })
                        .ok();
                    })
                    .detach();
                    cx.notify();
                }
                if std::mem::take(&mut this.refresh.reload_sources) { this.load_home(cx); }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn home_loaded(&mut self, mut home: plex::Home, cx: &mut Context<Self>) {
        // A watched folder may have changed while the server request was in flight.
        if let Some(lib) = &self.plex.sources {
            lib.update_home_sources(&mut home);
        }
        let first = self.home.is_none();
        // Recently Added (or the hero) names an album added since the
        // library loaded: fetch the list again so its card opens.
        let known = |k: &str| self.catalog.albums.iter().any(|a| a.rating_key == k);
        let missing = home
            .rows
            .iter()
            .filter(|r| r.kind == "album")
            .flat_map(|r| r.items.iter())
            .map(|i| &i.rating_key)
            .chain(home.last_played.iter().map(|(a, _)| &a.rating_key))
            .find(|k| !known(k));
        if let Some(k) = missing && self.plex.sources.is_none() {
            eprintln!("[crate] home shows album {k}, not in the loaded library: reloading it");
            self.reload_library();
        }
        if first {
            startup_mark("home loaded");
        }
        for item in home.rows.iter().flat_map(|r| &r.items) {
            self.request_thumb(&item.thumb);
        }
        if let Some((album, _)) = &home.last_played {
            self.request_thumb(&album.thumb);
        }
        // Test hook (first load only): click the first Recently Added card.
        let mut hub_click = None;
        if first
            && std::env::var_os("CRATE_HUB_CLICK").is_some()
            && let Some(it) =
                home.rows.iter().find(|r| r.kind == "album" && r.id.starts_with("music.recent.added")).and_then(|r| r.items.first())
        {
            eprintln!("[crate] test: clicking {} ({})", it.title, it.rating_key);
            hub_click = Some((it.rating_key.clone(), it.title.clone()));
        }
        // Test hooks (first load only): start the Nth station.
        if first
            && let Some(n) = std::env::var("CRATE_STATION").ok().and_then(|v| v.parse::<usize>().ok())
            && let Some(st) = home.rows.iter().filter(|r| r.kind == "station").flat_map(|r| r.items.iter()).nth(n)
        {
            self.play_station(st.key.clone(), st.title.clone(), cx);
        }
        if first
            && let Some(n) = std::env::var("CRATE_PLAYLIST").ok().and_then(|v| v.parse::<usize>().ok())
            && let Some(p) = home.playlists.get(n)
        {
            self.play_playlist(p.rating_key.clone(), p.title.clone(), cx);
        }
        if first
            && let Some(n) = std::env::var("CRATE_OPEN_PLAYLIST").ok().and_then(|v| v.parse::<usize>().ok())
            && let Some(p) = home.playlists.get(n)
        {
            self.open_playlist(p.rating_key.clone(), p.title.clone(), cx);
        }
        // Recently Added format labels follow in a second pass, so
        // Home shows without waiting on them.
        let keys: Vec<String> = home
            .rows
            .iter()
            .filter(|r| r.kind == "album" && r.id.starts_with("music.recent.added"))
            .flat_map(|r| r.items.iter().map(|i| i.rating_key.clone()))
            .collect();
        // Mixes for you: similar artists (subtitle, covers), art, and the
        // mood mixes' covers in a second pass (Home doesn't wait on them).
        for (k, _) in Crate::mix_artists(&home) {
            self.request_sonic_artists(k, cx);
        }
        let filters: Vec<String> = home.mixes.iter().map(|m| m.2.clone()).collect();
        let snapshot = self.refresh.snapshot;
        self.home = Some(home);
        self.index_playlists();
        if let Some((key, title)) = hub_click {
            self.open_hub_item("album", &key, &title, cx);
        }
        self.request_mix_art();
        if !filters.is_empty() {
            let section = crate::section();
            let rx = plex_call(move |c| async move { c.mix_covers(&section, filters).await });
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(covers)) = rx.await {
                    this.update(cx, |this, cx| {
                        if let Some(h) = this.refresh.visible(snapshot, &mut this.home) {
                            for (m, c) in h.mixes.iter_mut().zip(covers) {
                                m.3 = c;
                            }
                        }
                        this.request_mix_art();
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
        if !keys.is_empty() {
            let rx = plex_call(move |c| async move { c.album_formats(keys).await });
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(found)) = rx.await {
                    this.update(cx, |this, cx| {
                        let Some(home) = this.refresh.visible(snapshot, &mut this.home) else { return };
                        let rows = home.rows.iter_mut().filter(|r| r.kind == "album" && r.id.starts_with("music.recent.added"));
                        for it in rows.flat_map(|r| r.items.iter_mut()) {
                            if let Some((_, f)) = found.iter().find(|(k, _)| *k == it.rating_key) {
                                it.format = f.clone();
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Art for "Mixes for you": the mix artists' album covers and the mood
    /// mixes' covers. Called when Home, the album list or mix covers arrive.
    pub(crate) fn request_mix_art(&mut self) {
        let Some(home) = self.home.as_ref() else { return };
        let mut thumbs: Vec<String> = Crate::mix_artists(home)
            .iter()
            .flat_map(|(k, _)| self.catalog.albums.iter().filter(move |a| a.artist_key == *k).take(4).map(|a| a.thumb.clone()))
            .collect();
        thumbs.extend(home.mixes.iter().flat_map(|m| m.3.iter().map(|(th, _)| th.clone())));
        // Collage filler: an album cover per sonically similar artist.
        for (k, _) in Crate::mix_artists(home) {
            if let Some(Some(sim)) = self.sonic_artists.get(&k) {
                thumbs.extend(sim.iter().filter_map(|s| self.catalog.albums.iter().find(|a| a.artist_key == s.0)).map(|a| a.thumb.clone()));
            }
        }
        for th in thumbs {
            self.request_thumb(&th);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn canceled_home_reply_can_retry_and_recover() {
        let mut r = Refresh::default();
        let (id, _) = r.begin().unwrap();
        let (tx, rx) = oneshot::channel();
        drop(tx);
        let error = home_reply(rx).await.unwrap_err();
        assert_eq!(r.failed(error.to_string()), Duration::from_secs(5));
        assert!(r.retry_due(id));
        r.begin().unwrap();
        let (tx, rx) = oneshot::channel();
        tx.send(Ok(Home::default())).unwrap();
        home_reply(rx).await.unwrap();
        r.loaded();
        assert!(!r.retry_due(id));
        assert!(r.error.is_none());
    }

    #[test]
    fn only_the_visible_page_accepts_deferred_results() {
        let mut r = Refresh::default();
        let mut home = Some(Home::default());
        r.begin().unwrap();
        r.loaded();
        let first = r.snapshot;
        r.begin().unwrap();
        r.failed("offline".into());
        assert!(r.visible(first, &mut home).is_some());
        r.begin().unwrap();
        r.loaded();
        assert!(r.visible(first, &mut home).is_none());
        assert!(r.visible(r.snapshot, &mut home).is_some());
    }

    #[test]
    fn retry_is_single_flight_and_backoff_resets_after_success() {
        let mut r = Refresh::default();
        for seconds in [5, 15, 30, 60, 60] {
            let (id, _) = r.begin().unwrap();
            assert!(r.begin().is_none());
            assert_eq!(r.failed("offline".into()), Duration::from_secs(seconds));
            assert!(r.retry_due(id));
            assert!(!r.retry_due(id - 1));
        }
        let previous = r.attempt;
        r.begin().unwrap();
        assert!(!r.retry_due(previous));
        r.loaded();
        assert!(!r.due());
        r.last_success = Some(Instant::now() - Duration::from_secs(601));
        assert!(r.due());
        r.begin().unwrap();
        assert_eq!(r.failed("offline".into()), Duration::from_secs(5));
        assert!(!r.due());
    }
}
