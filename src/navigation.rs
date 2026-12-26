//! Page transitions and navigation history. Album indices are local to one catalog snapshot.
use crate::{
    Crate,
    plex::{self, Album, ArtistInfo, ArtistRequest, Track},
};
use gpui::{Context, UniformListScrollHandle};

#[derive(Clone)]
// One View at a time (plus the back/forward stacks): the Artist variant's
// size doesn't matter here.
#[allow(clippy::large_enum_variant)]
pub(crate) enum View {
    Home,
    Library,
    Album {
        ix: usize,
        tracks: Option<Vec<Track>>,
    },
    Artist {
        key: String,
        name: String,
        info: Option<ArtistInfo>,
    },
    Playlist {
        key: String,
        title: String,
        detail: Option<std::sync::Arc<plex::PlaylistDetail>>,
    },
    /// A mix's page (its state is in `mixes`).
    Mix {
        id: String,
    },
    /// A canvas page not built yet.
    Soon(&'static str),
}

impl View {
    pub(crate) fn refresh_local(&mut self, albums: &[Album], index: &crate::providers::Index) {
        match self {
            View::Album { ix, tracks } => {
                let key = &albums[*ix].rating_key;
                if crate::providers::local_key(key) {
                    *tracks = index.tracks(key).ok();
                }
            }
            View::Artist { key, info, .. } if crate::providers::local_key(key) => {
                match index.artist(key) {
                    Ok(updated) => *info = Some(updated),
                    Err(_) => *self = View::Library,
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
pub(crate) struct History {
    back: Vec<View>,
    fwd: Vec<View>,
}

impl History {
    pub(crate) fn previous(&self) -> Option<&View> {
        self.back.last()
    }

    pub(crate) fn can_forward(&self) -> bool {
        !self.fwd.is_empty()
    }

    pub(crate) fn pages_mut(&mut self) -> impl Iterator<Item = &mut View> {
        self.back.iter_mut().chain(self.fwd.iter_mut())
    }

    pub(crate) fn remove_playlist(&mut self, key: &str) {
        let keep = |page: &View| !matches!(page, View::Playlist { key: k, .. } if k == key);
        self.back.retain(keep);
        self.fwd.retain(keep);
    }

    fn visit(&mut self, old: View) {
        self.back.push(old);
        if self.back.len() > 50 {
            self.back.remove(0);
        }
        self.fwd.clear();
    }

    // Translate each page while both snapshots are available. A vanished
    // album leaves history, and an open one falls back to the grid.
    pub(crate) fn remap(&mut self, current: &mut View, position: impl Fn(usize) -> Option<usize>) -> bool {
        let translate = |page: &mut View| {
            let View::Album { ix, .. } = page else { return true };
            let Some(next) = position(*ix) else { return false };
            *ix = next;
            true
        };
        self.back.retain_mut(translate);
        self.fwd.retain_mut(translate);
        if translate(current) {
            true
        } else {
            *current = View::Library;
            false
        }
    }
}

impl Crate {
    pub(crate) fn go(&mut self, view: View) {
        let old = std::mem::replace(&mut self.view, view);
        self.navigation.visit(old);
        self.ui.compact_playing = false;
        self.reset_page();
    }

    fn reset_page(&mut self) {
        self.catalog.cancel_pending();
        if !matches!(self.view, View::Library) {
            self.ui.selection.clear();
        }
        if self.naming.take().is_some() {
            self.ui.refocus = true;
        }
        self.page_scroll = gpui::ScrollHandle::new();
        self.page_list_scroll = UniformListScrollHandle::new();
        self.mix_scroll.reset(0);
        self.ui.cursor = None;
    }

    pub(crate) fn go_back(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self.navigation.back.pop() {
            self.navigation.fwd.push(std::mem::replace(&mut self.view, v));
            self.reset_page();
            self.reload_view(cx);
            cx.notify();
        }
    }

    pub(crate) fn go_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self.navigation.fwd.pop() {
            self.navigation.back.push(std::mem::replace(&mut self.view, v));
            self.reset_page();
            self.reload_view(cx);
            cx.notify();
        }
    }

    /// A view restored from history may still be waiting on data whose reply
    /// arrived after we'd left it; ask again.
    fn reload_view(&mut self, cx: &mut Context<Self>) {
        // A similar-albums lookup that failed on the first visit gets another try.
        if let View::Album { ix, .. } = &self.view
            && let Some(k) = self.album(*ix).map(|a| a.rating_key.clone())
        {
            if crate::providers::local_key(&k) {
                self.request_album_detail(k.clone(), cx);
            }
            self.request_sonic_albums(k, cx);
        }
        match &self.view {
            View::Album { ix, tracks: None } => {
                let ix = *ix;
                self.load_album_tracks(ix, cx);
            }
            View::Playlist { key, detail, .. } => {
                let (key, missing) = (key.clone(), detail.is_none());
                self.playlist_scroll = UniformListScrollHandle::new();
                if missing {
                    self.load_playlist(key, cx);
                }
            }
            View::Mix { id } => {
                let id = id.clone();
                if self.mixes.get(&id).is_some_and(|p| p.tracks.is_none() && p.error.is_none()) {
                    self.load_mix(id, cx);
                }
            }
            View::Artist { key, info, .. } => {
                let (key, missing) = (key.clone(), info.is_none());
                let title = info.as_ref().map(|i| i.title.clone());
                // Lookups that failed on the first visit get another try.
                self.request_artist_kinds(key.clone(), cx);
                self.request_sonic_artists(key.clone(), cx);
                if let Some(title) = title {
                    self.request_appears_on(key.clone(), title, cx);
                }
                if missing {
                    self.load_artist_info(key, cx);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn open_artist(&mut self, key: String, name: String, cx: &mut Context<Self>) {
        if key.is_empty() {
            return;
        }
        let mine: Vec<Album> = self.catalog.albums.iter().filter(|a| a.artist_key == key).cloned().collect();
        for a in &mine {
            self.request_art(a);
        }
        self.go(View::Artist { key: key.clone(), name, info: None });
        self.request_sonic_artists(key.clone(), cx);
        self.request_artist_kinds(key.clone(), cx);
        self.page_scroll = gpui::ScrollHandle::new();
        self.ui.cursor = None;
        cx.notify();
        self.load_artist_info(key, cx);
    }

    pub(crate) fn load_artist_info(&mut self, key: String, cx: &mut Context<Self>) {
        self.artist_failed = false;
        self.artist_generation += 1;
        let generation = self.artist_generation;
        cx.notify();
        let (reply, rx) = tokio::sync::oneshot::channel();
        let _ = self.artist_tx.send(ArtistRequest { key: key.clone(), reply });
        cx.spawn(async move |this, cx| match rx.await {
            Ok(Ok(info)) => {
                this.update(cx, |this, cx| {
                    if this.artist_generation != generation {
                        return;
                    }
                    this.request_artist_art(&info);
                    this.backfill_pin_thumb(crate::pins::PinKind::Artist, &key, &info.thumb);
                    this.request_appears_on(key.clone(), info.title.clone(), cx);
                    if let View::Artist { key: k, info: slot, .. } = &mut this.view
                        && *k == key
                    {
                        *slot = Some(info);
                        cx.notify();
                    }
                })
                .ok();
            }
            error => {
                if let Ok(Err(e)) = error {
                    eprintln!("[crate] artist: {e:#}");
                }
                this.update(cx, |this, cx| {
                    if this.artist_generation == generation {
                        this.artist_failed = true;
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    pub(crate) fn open_album(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(album) = self.album(ix).cloned() else { return };
        self.request_art(&album);
        self.go(View::Album { ix, tracks: None });
        self.request_album_detail(album.rating_key.clone(), cx);
        self.request_sonic_albums(album.rating_key.clone(), cx);
        self.request_edition_formats(&album, cx);
        self.page_scroll = gpui::ScrollHandle::new();
        self.ui.cursor = None;
        cx.notify();
        self.load_album_tracks(ix, cx);
    }

    pub(crate) fn load_album_tracks(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(album) = self.album(ix).cloned() else { return };
        self.album_error.remove(&album.rating_key);
        self.with_tracks(album, cx, move |this, album, tracks, cx| {
            let View::Album { ix: cur, .. } = this.view else { return };
            if this.album(cur).is_some_and(|a| a.rating_key == album.rating_key)
                && let View::Album { tracks: slot, .. } = &mut this.view
            {
                // Test hook: behave as if track N (1-based) was clicked.
                let auto = std::env::var("CRATE_PLAY_TRACK").ok().and_then(|v| v.parse::<usize>().ok());
                *slot = Some(tracks.clone());
                if let Some(n) = auto {
                    this.play_tracks(album, tracks, n.saturating_sub(1), cx);
                }
                cx.notify();
            }
        });
    }

    pub(crate) fn open_hub_item(&mut self, kind: &str, key: &str, title: &str, cx: &mut Context<Self>) {
        match kind {
            "album" => match self.catalog.albums.iter().position(|a| a.rating_key == key) {
                Some(ix) => self.open_album(ix, cx),
                None => self.album_when_loaded(key, title, false, cx),
            },
            "artist" => self.open_artist(key.to_string(), title.to_string(), cx),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::catalog::Catalog;

    fn album(id: &str) -> Album {
        Album {
            added_at: 0,
            rating_key: id.into(),
            artist_key: String::new(),
            title: String::new(),
            artist: String::new(),
            year: String::new(),
            thumb: String::new(),
        }
    }

    #[test]
    fn refresh_maps_open_and_saved_pages_by_key() {
        let mut h = History::default();
        let page = |ix| View::Album { ix, tracks: None };
        h.back.extend([page(0), View::Home, page(1)]);
        h.fwd.extend([page(1), page(2)]);
        let mut current = page(2);
        let mut catalog = Catalog::new(0, tokio::sync::mpsc::unbounded_channel().0);
        catalog.albums = vec![album("a"), album("b"), album("c")].into();
        catalog.set_order(Some(vec![2, 1, 0]));
        let new = vec![album("c"), album("a")];
        assert!(catalog.replace(new, &mut h, &mut current));
        assert_eq!(catalog.order(), Some([0, 1].as_slice()));
        assert!(matches!(current, View::Album { ix: 0, .. }));
        assert!(matches!(h.back.as_slice(), [View::Album { ix: 1, .. }, View::Home]));
        assert!(matches!(h.fwd.as_slice(), [View::Album { ix: 0, .. }]));
        assert!(!catalog.replace(Vec::new(), &mut h, &mut current));
        assert!(matches!(current, View::Library));
    }

    #[test]
    fn visits_bound_history_and_clear_forward_stack() {
        let mut h = History::default();
        h.fwd.push(View::Home);
        for i in 0..51 {
            h.visit(View::Album { ix: i, tracks: None });
        }
        assert_eq!(h.back.len(), 50);
        assert!(matches!(h.back.first(), Some(View::Album { ix: 1, .. })));
        assert!(h.fwd.is_empty());
    }
}
