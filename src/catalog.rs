//! Library snapshots, derived album and artist lists, and asynchronous data loading.
use crate::{
    Crate, View, library,
    plex::{self, Album, ArtRequest, ArtResult, Track, TracksRequest},
    startup_mark,
};
use gpui::{Context, Image, ImageFormat};
use std::{
    cell::OnceCell,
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
    pub(crate) albums: Arc<Vec<Album>>,
    total: usize,
    order: Option<Vec<usize>>,
    order_failed: bool,
    letters: [OnceCell<HashMap<char, usize>>; 2],
    artist_cache: Vec<(String, String, usize)>,
    artist_cache_dirty: bool,
    library_tx: mpsc::UnboundedSender<()>,
    pub(crate) library_fetching: bool,
    refresh_after: Option<Instant>,
    pending_album: Option<PendingAlbum>,
}

impl Catalog {
    pub(crate) fn new(total: usize, library_tx: mpsc::UnboundedSender<()>) -> Self {
        Self {
            albums: Arc::default(),
            total,
            order: None,
            order_failed: false,
            letters: Default::default(),
            artist_cache: Vec::new(),
            artist_cache_dirty: true,
            library_tx,
            library_fetching: true,
            refresh_after: None,
            pending_album: None,
        }
    }

    fn received(&mut self, now: Instant, success: bool) {
        self.library_fetching = false;
        // Only checked on focus or library navigation. A transient failure
        // gets another chance sooner than a healthy catalog.
        self.refresh_after = Some(now + Duration::from_secs(if success { 600 } else { 30 }));
    }

    fn request_reload(&mut self, now: Instant, force: bool) {
        if self.library_fetching || (!force && self.refresh_after.is_none_or(|due| now < due)) {
            return;
        }
        self.library_fetching = self.library_tx.send(()).is_ok();
    }

    /// Replace the snapshot atomically. Preserve the filtered order by key
    /// until the server answers the new sort/filter request, even if it fails.
    pub(crate) fn replace(&mut self, albums: impl Into<Arc<Vec<Album>>>, history: &mut crate::navigation::History, view: &mut View) -> bool {
        let albums = albums.into();
        let positions: HashMap<_, _> = albums.iter().enumerate().map(|(i, a)| (a.rating_key.as_str(), i)).collect();
        let position = |ix: usize| self.albums.get(ix).and_then(|a| positions.get(a.rating_key.as_str()).copied());
        if let Some(order) = &mut self.order {
            *order = order.iter().copied().filter_map(position).collect();
        }
        let retained = history.remap(view, position);
        self.albums = albums;
        self.letters = Default::default();
        self.artist_cache_dirty = true;
        retained
    }

    pub(crate) fn order(&self) -> Option<&[usize]> {
        self.order.as_deref()
    }

    pub(crate) fn order_request_started(&mut self) {
        self.order_failed = false;
    }

    pub(crate) fn order_request_failed(&mut self) {
        self.order_failed = true;
    }

    pub(crate) fn set_order(&mut self, order: Option<Vec<usize>>) {
        self.order_failed = false;
        self.order = order;
        self.letters = Default::default();
    }

    /// The rail jumps to a cell in the displayed order. It stays valid across
    /// scrolling and column changes, until Plex replaces the list or order.
    pub(crate) fn letters(&self, by_artist: bool) -> &HashMap<char, usize> {
        self.letters[usize::from(by_artist)].get_or_init(|| {
            let mut first = HashMap::with_capacity(27);
            let mut add = |cell, album: &Album| {
                let name = if by_artist { &album.artist } else { &album.title };
                let c = name.trim_start_matches("The ").chars().next().unwrap_or('#').to_ascii_uppercase();
                first.entry(if c.is_ascii_alphabetic() { c } else { '#' }).or_insert(cell);
            };
            match self.order() {
                Some(order) => {
                    for (cell, &ix) in order.iter().enumerate() {
                        if let Some(album) = self.albums.get(ix) {
                            add(cell, album);
                        }
                    }
                }
                None => {
                    for (cell, album) in self.albums.iter().enumerate() {
                        add(cell, album);
                    }
                }
            }
            first
        })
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
        for a in self.albums.iter() {
            if !a.artist_key.is_empty() {
                m.entry(a.artist_key.as_str()).or_insert((a.artist.as_str(), 0)).1 += 1;
            }
        }
        let mut v: Vec<(String, String, usize)> = m.into_iter().map(|(k, (n, c))| (k.to_string(), n.to_string(), c)).collect();
        v.sort_by_cached_key(|a| a.1.to_lowercase().trim_start_matches("the ").to_string());
        v
    }

    pub(crate) fn cancel_pending(&mut self) {
        self.pending_album = None;
    }
}

impl Crate {
    // File notifications update local views without starting another server
    // refresh or postponing the next scheduled remote sync.
    fn local_music_changed(&mut self, cx: &mut Context<Self>) {
        let Some(lib) = self.plex.sources.clone() else { return };
        let index = lib.index();
        if let Some(home) = &mut self.home {
            lib.update_home_sources(home);
            let thumbs: Vec<_> = home.rows.iter().filter(|row| crate::providers::local_key(&row.id))
                .flat_map(|row| row.items.iter().map(|item| item.thumb.clone())).collect();
            for thumb in thumbs {
                self.request_thumb(&thumb);
            }
        }
        self.album_detail.retain(|key, _| !crate::providers::local_key(key));
        if matches!(&self.view, View::Artist { key, .. } if crate::providers::local_key(key)) {
            self.artist_generation += 1;
        }
        for page in self.navigation.pages_mut().chain(std::iter::once(&mut self.view)) {
            page.refresh_local(&self.catalog.albums, &index);
        }
        if let View::Album { ix, .. } = self.view {
            let album = self.catalog.albums[ix].clone();
            if crate::providers::local_key(&album.rating_key) {
                self.request_art(&album);
                self.request_album_detail(album.rating_key, cx);
            }
        }
    }

    pub(crate) fn receive_library(
        cx: &mut Context<Self>,
        mut albums_rx: mpsc::UnboundedReceiver<plex::AlbumResult>,
        mut art_rx: mpsc::UnboundedReceiver<ArtResult>,
    ) {
        // Albums arrive from the tokio side thread; awaited on GPUI's executor.
        // First from the disk cache (if any), then fresh from Plex.
        cx.spawn(async move |this, cx| {
            let mut first = true;
            // The server's first answer (later ones are reloads).
            let mut first_plex = true;
            let mut needs_backfill = true;
            while let Some((from, res)) = albums_rx.recv().await {
                let ok = this.update(cx, |this, cx| {
                    // The server answered with the library: fill in kept albums'
                    // details that older offline indexes lack (once).
                    let launch = from == "plex" && std::mem::replace(&mut first_plex, false);
                    if from == "plex" {
                        let healthy = this.plex.sources.as_ref().is_none_or(|lib| lib.status.read().unwrap().is_empty());
                        this.catalog.received(Instant::now(), res.is_ok() && healthy);
                        if let Some(lib) = &this.plex.sources {
                            let index = lib.index();
                            let errors = lib.status.read().unwrap().clone();
                            if let Some(e) = errors.first() {
                                this.say(format!("Source refresh failed · {e}"));
                            }
                            if this.refresh.loading { this.refresh.reload_sources = true; } else { this.load_home(cx); }
                            this.ratings.retain(|k, _| !crate::providers::jelly(k) || this.pending_ratings.contains_key(k));
                            this.fetched_ratings.retain(|k, _| !crate::providers::jelly(k));
                            this.track_detail.retain(|k, _| !crate::providers::jelly(k));
                            this.album_detail.retain(|k, _| !crate::providers::jelly(k));
                            if let View::Album { ix, .. } = this.view
                                && let Some(album) = this.catalog.albums.get(ix)
                                && crate::providers::jelly(&album.rating_key)
                            {
                                this.request_album_detail(album.rating_key.clone(), cx);
                            }
                            if let Some(now) = &this.playback.now
                                && let Some(track) = now.tracks.get(now.idx)
                                && crate::providers::jelly(&track.rating_key)
                            {
                                let (key, album) = (track.rating_key.clone(), track.album_key.clone());
                                this.request_track_detail(key, cx);
                                this.request_album_detail(album, cx);
                            }
                            let kept: Vec<_> = this.offline.index.albums.iter().map(|a| a.key.clone()).collect();
                            for key in kept.into_iter().filter(|k| crate::providers::jelly(k)) {
                                if let Ok(tracks) = index.tracks(&key) {
                                    this.refresh_kept_details(&key, &tracks, cx);
                                }
                            }
                            this.pump_offline(cx);
                            this.sync_upcoming();
                        }
                    }
                    if from == "plex" && res.is_ok() && needs_backfill {
                        needs_backfill = false;
                        cx.spawn(async move |this, cx| {
                            this.update(cx, |this, cx| this.backfill_kept(cx)).ok();
                        })
                        .detach();
                    }
                    match res {
                        Ok(albums) => {
                            if Arc::ptr_eq(&albums, &this.catalog.albums) {
                                eprintln!("[crate] {} albums · up to date", albums.len());
                                // An unchanged catalog still needs the sort/filter
                                // request that failed on an earlier refresh.
                                if this.catalog.order_failed {
                                    this.refresh_library_order(cx);
                                }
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
                            // A full refresh can win the race with the file-event
                            // debounce and leave no subsequent local delta.
                            if matches!(from, "local" | "plex") && this.plex.sources.as_ref().is_some_and(|lib|
                                lib.sources.iter().any(|p| matches!(p, crate::providers::Provider::Local { .. })))
                            {
                                this.local_music_changed(cx);
                                if from == "local" { this.sync_upcoming(); }
                            }
                            this.search_catalog_changed(cx);
                            // Mix collages read album covers: Home may have landed first.
                            this.request_mix_art();
                            // Same for an open artist page's Appears on covers.
                            if let View::Artist { key, .. } = &this.view {
                                let key = key.clone();
                                this.request_appears_art(&key);
                            }
                            // Also invalidate pending orders based on the previous snapshot.
                            if this.plex.sources.is_some() || this.lib_sort != library::LibSort::Added || !this.lib_filters.is_empty() {
                                this.refresh_library_order(cx);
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
                            if launch && this.plex.endpoint().is_none() {
                                this.say("Couldn't verify Plex. Playing offline while Crate retries.");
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
        self.catalog.request_reload(Instant::now(), true);
    }

    pub(crate) fn refresh_stale_catalog(&mut self) {
        if self.plex.endpoint().is_some() || self.plex.sources.is_some() {
            self.catalog.request_reload(Instant::now(), false);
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
                added_at: 0,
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
    fn rail_tracks_filters_sort_and_same_length_reloads() {
        let mut catalog = Catalog::new(0, mpsc::unbounded_channel().0);
        let mut history = crate::navigation::History::default();
        let mut view = View::Library;
        let album = |key: &str, title: &str| Album {
            added_at: 0,
            rating_key: key.into(), title: title.into(), artist: "The band".into(),
            artist_key: "42".into(), year: String::new(), thumb: String::new(),
        };
        catalog.replace(vec![album("1", "A"), album("2", "2"), album("3", "The apple")], &mut history, &mut view);
        assert_eq!(catalog.letters(false)[&'A'], 0);
        assert_eq!(catalog.letters(true)[&'B'], 0);
        catalog.set_order(Some(vec![1, 2]));
        assert_eq!(catalog.letters(false)[&'#'], 0);
        assert_eq!(catalog.letters(false)[&'A'], 1);
        catalog.replace(vec![album("3", "Z"), album("2", "2"), album("1", "A")], &mut history, &mut view);
        assert_eq!(catalog.letters(false)[&'Z'], 1);
        assert!(!catalog.letters(false).contains_key(&'A'));
        catalog.set_order(None);
        assert_eq!(catalog.letters(false)[&'Z'], 0);
    }

    #[test]
    fn failed_order_is_retried_once_and_cleared_by_a_new_sort() {
        let mut catalog = Catalog::new(0, mpsc::unbounded_channel().0);
        catalog.set_order(Some(vec![1, 0]));
        catalog.order_request_failed();
        assert!(catalog.order_failed);
        assert_eq!(catalog.order(), Some([1, 0].as_slice()));
        catalog.order_request_started();
        assert!(!catalog.order_failed);
        catalog.order_request_failed();
        catalog.set_order(None);
        assert!(!catalog.order_failed);
    }

    #[test]
    fn refresh_on_return_coalesces_and_retries_after_failure() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut catalog = Catalog::new(0, tx);
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        catalog.request_reload(start, true); // initial fetch in progress
        catalog.received(start, true);
        catalog.request_reload(at(599), false);
        assert!(rx.try_recv().is_err());
        catalog.request_reload(at(600), false);
        catalog.request_reload(at(601), true);
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(rx.try_recv().is_err());
        catalog.received(at(602), false);
        catalog.request_reload(at(631), false);
        assert!(rx.try_recv().is_err());
        catalog.request_reload(at(632), false);
        assert_eq!(rx.try_recv(), Ok(()));
        catalog.received(at(633), true);
        catalog.request_reload(at(634), true); // a newly added album
        assert_eq!(rx.try_recv(), Ok(()));
    }

    #[test]
    fn artwork_backoff_is_bounded() {
        assert!(art_retry_delay(1).unwrap() < art_retry_delay(2).unwrap());
        assert_eq!(art_retry_delay(3), None);
    }
}
