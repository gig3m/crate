//! Library snapshots, derived album and artist lists, and asynchronous data loading.
use crate::{
    Crate, View, library,
    plex::{self, Album, ArtRequest, ArtResult, Track, TracksRequest},
    startup_mark,
};
use gpui::{Context, Image, ImageFormat};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// An album to open or play once the reloaded library has it. A play
/// carries the play intent it was asked at, so a newer play wins.
struct PendingAlbum {
    key: String,
    title: String,
    play: Option<u64>,
}

pub(crate) struct Catalog {
    pub(crate) albums: Vec<Album>,
    total: usize,
    pub(crate) order: Option<Vec<usize>>,
    artist_cache: Vec<(String, String, usize)>,
    artist_cache_dirty: bool,
    library_tx: mpsc::UnboundedSender<()>,
    library_fetching: bool,
    pending_album: Option<PendingAlbum>,
}

impl Catalog {
    pub(crate) fn new(total: usize, library_tx: mpsc::UnboundedSender<()>) -> Self {
        Self {
            albums: Vec::new(),
            total,
            order: None,
            artist_cache: Vec::new(),
            artist_cache_dirty: true,
            library_tx,
            library_fetching: true,
            pending_album: None,
        }
    }

    /// Replace the snapshot atomically. Preserve the filtered order by key
    /// until the server answers the new sort/filter request, even if it fails.
    pub(crate) fn replace(&mut self, albums: Vec<Album>, history: &mut crate::navigation::History, view: &mut View) -> bool {
        let positions: HashMap<_, _> = albums.iter().enumerate().map(|(i, a)| (a.rating_key.as_str(), i)).collect();
        let position = |ix: usize| self.albums.get(ix).and_then(|a| positions.get(a.rating_key.as_str()).copied());
        if let Some(order) = &mut self.order {
            *order = order.iter().copied().filter_map(position).collect();
        }
        let retained = history.remap(view, position);
        self.albums = albums;
        self.artist_cache_dirty = true;
        retained
    }

    pub(crate) fn artists(&mut self) -> &[(String, String, usize)] {
        if self.artist_cache_dirty {
            self.artist_cache = self.list_artists();
            self.artist_cache_dirty = false;
        }
        &self.artist_cache
    }

    /// Artists in the library (from the album list), sorted by name.
    fn list_artists(&self) -> Vec<(String, String, usize)> {
        let mut m: std::collections::HashMap<&str, (&str, usize)> = std::collections::HashMap::new();
        for a in &self.albums {
            if !a.artist_key.is_empty() {
                m.entry(a.artist_key.as_str()).or_insert((a.artist.as_str(), 0)).1 += 1;
            }
        }
        let mut v: Vec<(String, String, usize)> = m.into_iter().map(|(k, (n, c))| (k.to_string(), n.to_string(), c)).collect();
        v.sort_by_key(|a| a.1.to_lowercase().trim_start_matches("the ").to_string());
        v
    }

    pub(crate) fn cancel_pending(&mut self) {
        self.pending_album = None;
    }
}

impl Crate {
    pub(crate) fn receive_library(
        cx: &mut Context<Self>,
        mut albums_rx: mpsc::UnboundedReceiver<(&'static str, anyhow::Result<Vec<Album>>)>,
        mut art_rx: mpsc::UnboundedReceiver<ArtResult>,
    ) {
        // Albums arrive from the tokio side thread; awaited on GPUI's executor.
        // First from the disk cache (if any), then fresh from Plex.
        cx.spawn(async move |this, cx| {
            let mut first = true;
            // The server's first answer (later ones are reloads).
            let mut first_plex = true;
            while let Some((from, res)) = albums_rx.recv().await {
                let ok = this.update(cx, |this, cx| {
                    // The server answered with the library: fill in kept albums'
                    // details that older offline indexes lack (once).
                    let launch = from == "plex" && std::mem::replace(&mut first_plex, false);
                    if from == "plex" {
                        this.catalog.library_fetching = false;
                    }
                    if launch && res.is_ok() {
                        cx.spawn(async move |this, cx| {
                            this.update(cx, |this, cx| this.backfill_kept(cx)).ok();
                        })
                        .detach();
                    }
                    match res {
                        Ok(albums) => {
                            if !first && albums == this.catalog.albums {
                                eprintln!("[crate] {} albums · up to date", albums.len());
                                this.finish_pending_album(cx);
                                return;
                            }
                            eprintln!("[crate] {} albums ({from})", albums.len());
                            // Grid cells shift with new albums: the keyboard cursor no longer points where it did.
                            if matches!(this.view, View::Library) {
                                this.ui.cursor = None;
                            }
                            if !this.catalog.replace(albums, &mut this.navigation, &mut this.view) {
                                this.ui.cursor = None;
                            }
                            // Mix collages read album covers: Home may have landed first.
                            this.request_mix_art();
                            // Same for an open artist page's Appears on covers.
                            if let View::Artist { key, .. } = &this.view {
                                let key = key.clone();
                                this.request_appears_art(&key);
                            }
                            // A sorted/filtered grid holds indices too.
                            if this.catalog.order.is_some() {
                                this.refresh_library(cx);
                            }
                            if from == "plex" {
                                this.finish_pending_album(cx);
                            }
                            if !std::mem::replace(&mut first, false) {
                                cx.notify();
                                return;
                            }
                            this.pump_offline(cx);
                            // Test hook: keep this album offline.
                            if let Ok(key) = std::env::var("CRATE_KEEP_OFFLINE")
                                && let Some(album) = this.catalog.albums.iter().find(|a| a.rating_key == key).cloned()
                            {
                                this.with_tracks(album, cx, |this, album, tracks, cx| this.keep_offline(album, tracks, cx));
                            }
                            // Test hooks: CRATE_SORT=artist|title|year|plays, CRATE_FILTER=Decade:1990s:decade=1990
                            if let Ok(v) = std::env::var("CRATE_SORT") {
                                this.lib_sort = library::LibSort::ALL
                                    .into_iter()
                                    .find(|s| s.label().to_lowercase().starts_with(&v))
                                    .unwrap_or(library::LibSort::Added);
                                this.go(View::Library);
                                this.refresh_library(cx);
                            }
                            if let Ok(v) = std::env::var("CRATE_FILTER") {
                                let p: Vec<&str> = v.splitn(3, ':').collect();
                                if let [kind, label, query] = p[..] {
                                    let kind: &'static str = Box::leak(kind.to_string().into_boxed_str());
                                    this.add_filter(library::LibFilter { kind, label: label.into(), query: query.into() }, cx);
                                }
                            }
                            if std::env::var_os("CRATE_AUDIO_SETTINGS").is_some() {
                                this.open_audio_settings(cx);
                            }
                            if let Ok(page) = std::env::var("CRATE_PAGE") {
                                let page: &'static str = Box::leak(page.into_boxed_str());
                                this.go(View::Soon(page));
                                this.load_page(page, cx);
                            }
                            // Test hooks: CRATE_SONIC_FROM / CRATE_SONIC_TO (track keys) open
                            // Sonic Adventure with that path; CRATE_SONIC_ALBUM opens an album's sonic mix.
                            if let (Ok(f), Ok(t)) = (std::env::var("CRATE_SONIC_FROM"), std::env::var("CRATE_SONIC_TO")) {
                                let mk = |k: String| plex::Track { rating_key: k, ..Default::default() };
                                this.sonic.from = Some(mk(f));
                                this.sonic.to = Some(mk(t));
                                this.open_sonic(cx);
                                this.compute_sonic_path_pub(cx);
                            }
                            if let Ok(k) = std::env::var("CRATE_SONIC_ALBUM")
                                && let Some(a) = this.catalog.albums.iter().find(|a| a.rating_key == k).cloned()
                            {
                                this.open_album_sonic_mix(a, cx);
                            }
                            // Test hooks: CRATE_LIST=1 list view; CRATE_SELECT=key,key preselects.
                            if std::env::var_os("CRATE_LIST").is_some() {
                                this.lib_list = true;
                                this.go(View::Library);
                            }
                            if let Ok(v) = std::env::var("CRATE_SELECT") {
                                this.ui.selection = v.split(',').map(String::from).collect();
                                this.go(View::Library);
                            }
                            if std::env::var_os("CRATE_SELECT_PLAY").is_some() {
                                this.play_selection(false, cx);
                            }
                            if std::env::var_os("CRATE_STATIONS").is_some() {
                                this.go(View::Soon("stations"));
                                this.refresh_sonic_progress(cx);
                            }
                            if let Ok(q) = std::env::var("CRATE_QUERY_RADIO") {
                                this.play_station(format!("query:{q}"), "Test radio".into(), cx);
                            }
                            if let Ok(key) = std::env::var("CRATE_RADIO") {
                                this.play_radio(&key, "Radio".into(), cx);
                            }
                            if let Some(ix) = this.autoplay.take() {
                                this.play_album(ix, cx);
                            } else if let Ok(key) = std::env::var("CRATE_ARTIST_KEY") {
                                this.open_artist(key, std::env::var("CRATE_ARTIST_NAME").unwrap_or_default(), cx);
                            } else {
                                let find = |var: &str| {
                                    let key = std::env::var(var).ok()?;
                                    this.catalog.albums.iter().position(|a| a.rating_key == key)
                                };
                                let (open, play) = (find("CRATE_OPEN_KEY"), find("CRATE_AUTOPLAY_KEY"));
                                if let Some(ix) = open {
                                    this.open_album(ix, cx);
                                }
                                if let Some(ix) = play {
                                    this.play_album(ix, cx);
                                }
                            }
                        }
                        Err(e) => {
                            if let Some(p) = this.catalog.pending_album.take() {
                                this.say(format!("Couldn't load {}: {e:#}", p.title));
                            }
                            // A failed background reload leaves the loaded list in place.
                            if launch && this.plex.1.is_empty() {
                                this.say("Couldn't verify Plex. Playing offline until you restart Crate.");
                            } else if launch {
                                this.status = format!("Plex error: {e:#}").into();
                            } else {
                                eprintln!("[crate] library reload: {e:#}");
                            }
                        }
                    }
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Art results stream back the same way.
        cx.spawn(async move |this, cx| {
            let mut failures = HashMap::<String, u8>::new();
            while let Some(res) = art_rx.recv().await {
                if res.bytes.is_none() {
                    // Keep the request marked in flight while waiting. Retry even
                    // on static pages, without tying up a download permit.
                    let count = failures.entry(res.thumb.clone()).or_default();
                    *count = count.saturating_add(1);
                    let delay = art_retry_delay(*count);
                    if delay.is_none() {
                        failures.remove(&res.thumb);
                    }
                    let this = this.clone();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(delay.unwrap_or(Duration::from_secs(300))).await;
                        this.update(cx, |this, _| {
                            this.requested.remove(&res.thumb);
                            if delay.is_some() {
                                this.request_thumb(&res.thumb);
                            }
                        })
                        .ok();
                    })
                    .detach();
                    continue;
                }
                failures.remove(&res.thumb);
                static FIRST_ART: std::sync::Once = std::sync::Once::new();
                FIRST_ART.call_once(|| startup_mark("first cover arrived"));
                let ok = this
                    .update(cx, |this, cx| {
                        if let Some(bytes) = res.bytes {
                            let fmt = if bytes.starts_with(&[0x89, b'P']) { ImageFormat::Png } else { ImageFormat::Jpeg };
                            this.art.insert(res.thumb, Arc::new(Image::from_bytes(fmt, bytes)));
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn request_art(&mut self, album: &Album) {
        self.request_thumb(&album.thumb);
    }

    pub(crate) fn request_thumb(&mut self, thumb: &str) {
        if !thumb.is_empty() && !self.art.contains_key(thumb) && self.requested.insert(thumb.to_string()) {
            let _ = self.art_tx.send(ArtRequest { thumb: thumb.to_string() });
        }
    }

    /// Fetch an album's tracks, then hand them to `f` on the UI thread.
    pub(crate) fn with_tracks(
        &mut self,
        album: Album,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Self, Album, Vec<Track>, &mut Context<Self>) + 'static,
    ) {
        // The server was just found unreachable: kept albums play from the
        // index at once instead of waiting out another timeout.
        if self.server_down_until.is_some_and(|t| Instant::now() < t)
            && let Some(tracks) = self.offline_tracks(&album.rating_key)
        {
            let kept = self.offline.index.get(&album.rating_key).map(|k| k.tracks.len()).unwrap_or(0);
            if tracks.len() < kept {
                self.say(format!("Offline: {} of {kept} tracks of {} are kept so far", tracks.len(), album.title));
            }
            f(self, album, tracks, cx);
            return;
        }
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self.tracks_tx.send(TracksRequest { album_key: album.rating_key.clone(), reply });
        cx.spawn(async move |this, cx| {
            match rx.await {
                Ok(Ok(t)) => {
                    this.update(cx, |this, cx| {
                        this.server_down_until = None;
                        this.album_error.remove(&album.rating_key);
                        this.refresh_kept_details(&album.rating_key, &t, cx);
                        f(this, album, t, cx)
                    })
                    .ok();
                }
                Ok(Err(e)) => {
                    eprintln!("[crate] tracks: {e:#}");
                    let title = album.title.clone();
                    let down = plex::unreachable(&e);
                    this.update(cx, |this, cx| {
                        if down {
                            this.server_down_until = Some(Instant::now() + Duration::from_secs(30));
                        }
                        // Kept offline: play the copy on disk without the server.
                        if let Some(tracks) = this.offline_tracks(&album.rating_key) {
                            let why = if down { "Server unreachable".to_string() } else { format!("Server error ({e:#})") };
                            this.say(format!("{why}: using the offline copy of {title}"));
                            f(this, album, tracks, cx);
                            return;
                        }
                        this.status = format!("Couldn't load {title}: {e:#}").into();
                        let why = if down { "can't reach your Plex server".to_string() } else { format!("{e:#}") };
                        this.album_error.insert(album.rating_key.clone(), why);
                        cx.notify();
                    })
                    .ok();
                }
                Err(_) => {}
            }
        })
        .detach();
    }

    pub(crate) fn cells(&self) -> usize {
        match &self.catalog.order {
            Some(ix) => ix.len(),
            None if self.catalog.total == 0 => self.catalog.albums.len(),
            None => self.catalog.total,
        }
    }

    /// Grid cell -> album index.
    pub(crate) fn cell_album(&self, cell: usize) -> usize {
        match &self.catalog.order {
            Some(ix) => ix.get(cell).copied().unwrap_or(0),
            None => cell,
        }
    }

    pub(crate) fn album(&self, ix: usize) -> Option<&Album> {
        if self.catalog.albums.is_empty() { None } else { Some(&self.catalog.albums[ix % self.catalog.albums.len()]) }
    }

    /// Fetch the album list again, unless the first fetch or a reload is
    /// still on its way (its answer will do).
    pub(crate) fn reload_library(&mut self) {
        if !self.catalog.library_fetching {
            self.catalog.library_fetching = true;
            let _ = self.catalog.library_tx.send(());
        }
    }

    /// An album the list doesn't have (added since it loaded): reload the
    /// list and open (or play) the album when it arrives.
    pub(crate) fn album_when_loaded(&mut self, key: &str, title: &str, play: bool, cx: &mut Context<Self>) {
        let play = play.then(|| {
            self.playback.play_intent += 1;
            self.playback.play_intent
        });
        self.catalog.pending_album = Some(PendingAlbum { key: key.to_string(), title: title.to_string(), play });
        self.reload_library();
        self.say(format!("Loading {title}…"));
        cx.notify();
    }

    /// The album list was replaced by the server's: carry out a pending
    /// open or play, or say the album still isn't there.
    fn finish_pending_album(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.catalog.pending_album.take() else { return };
        match self.catalog.albums.iter().position(|a| a.rating_key == p.key) {
            Some(ix) if p.play.is_some() => {
                if p.play == Some(self.playback.play_intent) {
                    self.play_album(ix, cx);
                }
            }
            Some(ix) => {
                self.ui.now_playing = false;
                self.open_album(ix, cx);
            }
            None => self.say(format!("{} isn't in this library", p.title)),
        }
    }
}

fn art_retry_delay(attempt: u8) -> Option<Duration> {
    match attempt {
        1 => Some(Duration::from_secs(2)),
        2 => Some(Duration::from_secs(15)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_size_replacement_refreshes_artists() {
        let mut catalog = Catalog::new(0, mpsc::unbounded_channel().0);
        let mut history = crate::navigation::History::default();
        let mut view = View::Library;
        for name in ["Original", "Corrected"] {
            let album = Album {
                artist_key: "42".into(),
                rating_key: "9".into(),
                artist: name.into(),
                year: String::new(),
                thumb: String::new(),
                title: String::new(),
            };
            catalog.replace(vec![album], &mut history, &mut view);
            assert_eq!(catalog.artists()[0].1, name);
        }
    }

    #[test]
    fn artwork_backoff_is_bounded() {
        assert!(art_retry_delay(1).unwrap() < art_retry_delay(2).unwrap());
        assert_eq!(art_retry_delay(3), None);
    }
}
