//! Palette query lifecycle, from keystroke to selection.
use crate::{
    Crate, palette,
    plex::{SearchHit, SearchRequest},
};
pub(crate) mod local;

use gpui::{AppContext, Context};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(crate) struct Search {
    tx: mpsc::UnboundedSender<SearchRequest>,
    generation: u64,
    task: Option<gpui::Task<()>>,
    local_task: Option<gpui::Task<()>>,
    index: Arc<OnceLock<local::Index>>,
    local: Vec<SearchHit>,
    remote: Vec<SearchHit>,
    local_pending: bool,
    pub(crate) query: String,
    pub(crate) hits: Vec<SearchHit>,
    pending: bool,
    debounced: bool,
}

impl Search {
    pub(crate) fn new(tx: mpsc::UnboundedSender<SearchRequest>) -> Self {
        Self {
            tx,
            generation: 0,
            task: None,
            local_task: None,
            index: Arc::default(),
            local: Vec::new(),
            remote: Vec::new(),
            local_pending: false,
            query: String::new(),
            hits: Vec::new(),
            pending: false,
            debounced: false,
        }
    }

    pub(crate) fn change(&mut self, input: &str) -> Option<(u64, String)> {
        // Dropping the task cancels the timer or closes the in-flight
        // reply channel. The generation still guards already-ready replies.
        self.debounced = false;
        self.task = None;
        self.local_task = None;
        self.local_pending = false;
        self.local.clear();
        self.remote.clear();
        self.generation += 1;
        self.query = input.trim().to_owned();
        // Enter must never activate a previous query during debounce or after an error.
        self.hits.clear();
        let (prefix, rest) = palette::split_prefix(&self.query);
        self.pending = !rest.is_empty() && !matches!(prefix, Some('#' | '>'));
        self.pending.then(|| (self.generation, rest.to_owned()))
    }

    fn finish(&mut self, generation: u64, hits: Vec<SearchHit>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.pending = false;
        self.remote = hits;
        self.merge();
        true
    }

    fn finish_local(&mut self, generation: u64, index: &Arc<OnceLock<local::Index>>, hits: Vec<SearchHit>) -> bool {
        if generation != self.generation || !Arc::ptr_eq(index, &self.index) {
            return false;
        }
        self.local_pending = false;
        self.local = hits;
        self.merge();
        true
    }

    pub(crate) fn searching(&self) -> bool {
        self.pending || self.local_pending
    }

    // An implicit fuzzy suggestion can be displaced by an exact Plex hit.
    // It is safe to activate after a deliberate selection or a final reply.
    pub(crate) fn provisional(&self, item: &palette::Item, navigated: bool) -> bool {
        if navigated || !self.pending {
            return false;
        }
        let palette::Item::Hit(hit) = item else { return false };
        let query = local::fold(palette::split_prefix(&self.query).1);
        local::rank(&local::fold(&hit.title), &query) == Some(3)
    }

    fn reveal(&mut self, selected: &palette::Item) {
        let (kind, key, target) = match selected {
            palette::Item::Hit(hit) => (Some(&hit.kind), &hit.rating_key, 1),
            // The radio action is available only for the top hit.
            palette::Item::Radio(key, _) => (None, key, 0),
            _ => return,
        };
        if let Some(i) = self.hits.iter().position(|h| &h.rating_key == key && kind.is_none_or(|k| k == &h.kind))
            && i > target
        {
            self.hits[target..=i].rotate_right(1);
        }
    }

    fn merge(&mut self) {
        let query = local::fold(palette::split_prefix(&self.query).1);
        let mut seen = std::collections::HashSet::new();
        // Prefer Plex metadata (in particular artist portraits). Preserve
        // separate editions with the same title and distinct rating keys.
        self.hits =
            self.remote.iter().chain(&self.local).filter(|hit| seen.insert((&hit.kind, &hit.rating_key))).cloned().collect();
        self.hits.sort_by_cached_key(|hit| {
            let kind = match hit.kind.as_str() {
                "artist" => 0,
                "album" => 1,
                _ => 2,
            };
            (local::rank(&local::fold(&hit.title), &query).unwrap_or(3), kind)
        });
    }
}

impl Crate {
    pub(crate) fn on_search_change(&mut self, q: String, cx: &mut Context<Self>) {
        self.ui.pal_navigated = false;
        cx.notify();
        let Some((generation, query)) = self.results.change(&q) else { return };
        self.start_local_search(cx);
        let tx = self.results.tx.clone();
        self.results.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            let ready = this.update(cx, |this, _| {
                if this.results.generation != generation {
                    return false;
                }
                this.results.debounced = true;
                this.request_search_art();
                true
            });
            if !ready.unwrap_or(false) {
                return;
            }
            let (reply, rx) = tokio::sync::oneshot::channel();
            let t0 = Instant::now();
            let _ = tx.send(SearchRequest { query: query.clone(), reply });
            let hits = match rx.await {
                Ok(Ok(hits)) => {
                    eprintln!("[crate] search {query:?}: {} hits in {:?}", hits.len(), t0.elapsed());
                    hits
                }
                _ => Vec::new(),
            };
            this.update(cx, |this, cx| {
                let selected = this.selected_search_item();
                if this.results.finish(generation, hits) {
                    this.search_updated(selected, cx);
                }
            })
            .ok();
        }));
    }

    pub(crate) fn search_catalog_changed(&mut self, cx: &mut Context<Self>) {
        self.results.index = Arc::default();
        self.start_local_search(cx);
    }

    fn start_local_search(&mut self, cx: &mut Context<Self>) {
        let (prefix, query) = palette::split_prefix(&self.results.query);
        if query.is_empty() || matches!(prefix, Some('#' | '>')) {
            return;
        }
        let query = query.to_owned();
        let generation = self.results.generation;
        let albums = self.catalog.albums.clone();
        let index = self.results.index.clone();
        let snapshot = index.clone();
        let sources = self.plex.sources.as_ref().map(|lib|lib.index());
        self.results.local_pending = true;
        let lookup = cx.background_spawn(async move {
            let index = snapshot.get_or_init(|| local::Index::build(&albums));
            let mut hits = index.find(&albums, &query, prefix == Some('@'));
            if let Some(data) = sources {
                hits.retain(|h| !data.duplicates.contains(&h.rating_key));
            }
            hits
        });
        self.results.local_task = Some(cx.spawn(async move |this, cx| {
            let hits = lookup.await;
            this.update(cx, |this, cx| {
                let selected = this.selected_search_item();
                if this.results.finish_local(generation, &index, hits) {
                    this.search_updated(selected, cx);
                }
            })
            .ok();
        }));
    }

    fn selected_search_item(&self) -> Option<palette::Item> {
        if !self.ui.pal_navigated {
            return None;
        }
        self.palette_items().into_iter().nth(self.ui.pal_sel).map(|(_, item)| item)
    }

    fn search_updated(&mut self, selected: Option<palette::Item>, cx: &mut Context<Self>) {
        if let Some(selected) = selected {
            let position = |this: &Self| this.palette_items().iter().position(|(_, item)| item.same_result(&selected));
            // Late results can push a selected row below a section's limit.
            self.ui.pal_sel = position(self)
                .or_else(|| {
                    self.results.reveal(&selected);
                    position(self)
                })
                .unwrap_or(0);
        }
        self.request_search_art();
        cx.notify();
    }

    pub(crate) fn request_search_art(&self) {
        // Local text appears immediately. Only fetch visible covers after
        // the same debounce as Plex search, including on scope switches.
        if self.results.debounced {
            for (_, item) in self.palette_items() {
                match item {
                    palette::Item::Hit(hit) => self.request_thumb(&hit.thumb),
                    palette::Item::Playlist(p) => self.request_thumb(&p.thumb),
                    _ => {}
                }
            }
        }
    }

    pub(crate) fn activate_hit(&mut self, h: SearchHit, cx: &mut Context<Self>) {
        eprintln!("[crate] activate {} {:?}", h.kind, h.title);
        // Opening a page shows it: close Now Playing (a track just plays).
        if h.kind != "track" {
            self.ui.now_playing = false;
        }
        match h.kind.as_str() {
            "album" => match self.catalog.albums.iter().position(|a| a.rating_key == h.rating_key) {
                Some(ix) => self.open_album(ix, cx),
                None => self.album_when_loaded(&h.rating_key, &h.title, false, cx),
            },
            "artist" => {
                self.open_artist(h.rating_key.clone(), h.title.clone(), cx);
            }
            "track" => {
                if let Some(album) = self.catalog.albums.iter().find(|a| a.rating_key == h.parent_key).cloned() {
                    let key = h.rating_key.clone();
                    self.request_art(&album);
                    self.with_tracks(album, cx, move |this, album, tracks, cx| {
                        let Some(start) = tracks.iter().position(|t| t.rating_key == key) else {
                            this.say(format!("That track isn't in the offline copy of {}", album.title));
                            cx.notify();
                            return;
                        };
                        this.play_tracks(album, tracks, start, cx);
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hit() -> SearchHit {
        SearchHit {
            kind: "artist".into(),
            rating_key: "1".into(),
            title: "A".into(),
            subtitle: String::new(),
            parent_key: String::new(),
            thumb: String::new(),
        }
    }
    #[test]
    fn offline_results_survive_plex_failure_and_ignore_superseded_snapshots() {
        let mut s = Search::new(mpsc::unbounded_channel().0);
        let (id, _) = s.change("a").unwrap();
        let index = s.index.clone();
        assert!(s.finish_local(id, &index, vec![hit()]));
        assert!(s.searching());
        assert!(s.finish(id, Vec::new()));
        assert_eq!(s.hits.len(), 1);
        assert!(!s.searching());
        s.index = Arc::default();
        assert!(!s.finish_local(id, &index, vec![]));
        let current = s.index.clone();
        assert!(s.finish_local(id, &current, vec![]));
        assert!(s.hits.is_empty());
        s.change(">play");
        assert!(!s.finish_local(id, &current, vec![hit()]));
        assert!(s.hits.is_empty());
    }

    #[test]
    fn merge_is_order_independent_and_uses_plex_portraits() {
        for local_first in [true, false] {
            let mut s = Search::new(mpsc::unbounded_channel().0);
            let (id, _) = s.change("a").unwrap();
            let index = s.index.clone();
            let artist = SearchHit { thumb: "portrait".into(), ..hit() };
            let album = SearchHit { kind: "album".into(), title: "Alpha".into(), ..hit() };
            let track = SearchHit { kind: "track".into(), title: "Another".into(), ..hit() };
            let remote = vec![track, artist.clone(), artist];
            let local = vec![album, hit()];
            if local_first {
                s.finish_local(id, &index, local);
                s.finish(id, remote);
            } else {
                s.finish(id, remote);
                s.finish_local(id, &index, local);
            }
            assert_eq!(s.hits.iter().map(|h| h.kind.as_str()).collect::<Vec<_>>(), ["artist", "album", "track"]);
            assert_eq!(s.hits[0].thumb, "portrait");
        }
    }

    #[test]
    fn definite_article_artist_beats_an_album_prefix() {
        let mut s = Search::new(mpsc::unbounded_channel().0);
        let (id, _) = s.change("beatles").unwrap();
        let artist = SearchHit { title: "The Beatles".into(), ..hit() };
        let album = SearchHit { kind: "album".into(), title: "Beatles for Sale".into(), ..hit() };
        s.finish(id, vec![album, artist]);
        assert_eq!(s.hits[0].title, "The Beatles");
    }

    #[test]
    fn fuzzy_default_waits_for_plex_or_explicit_choice() {
        let mut s = Search::new(mpsc::unbounded_channel().0);
        let index = s.index.clone();
        let guess = SearchHit { title: "Creed".into(), ..hit() };
        let item = palette::Item::Hit(guess.clone());
        for offline in [false, true] {
            let (id, _) = s.change("creep").unwrap();
            s.finish_local(id, &index, vec![guess.clone()]);
            assert!(s.provisional(&item, false));
            assert!(!s.provisional(&item, true));
            let exact = SearchHit { kind: "track".into(), title: "Creep".into(), ..hit() };
            s.finish(id, if offline { vec![] } else { vec![exact] });
            assert!(!s.provisional(&item, false));
            assert_eq!(s.hits[0].title, if offline { "Creed" } else { "Creep" });
        }
    }

    #[test]
    fn late_hits_cannot_hide_a_keyboard_selection() {
        let mut s = Search::new(mpsc::unbounded_channel().0);
        let (id, _) = s.change("a").unwrap();
        let index = s.index.clone();
        let selected = palette::Item::Hit(hit());
        s.finish_local(id, &index, vec![hit()]);
        s.finish(id, (2..9).map(|n| SearchHit { rating_key: n.to_string(), ..hit() }).collect());
        s.reveal(&selected);
        assert!(selected.same_result(&palette::Item::Hit(s.hits[1].clone())));
        assert_eq!(s.hits.len(), 8);
    }

    #[test]
    fn changing_query_immediately_retires_previous_hits() {
        let mut s = Search::new(mpsc::unbounded_channel().0);
        let (a, _) = s.change("a").unwrap();
        assert!(s.finish(a, vec![hit()]));
        let (b, _) = s.change("b").unwrap();
        assert!(s.pending && s.hits.is_empty());
        let (c, _) = s.change("c").unwrap();
        assert!(!s.finish(b, vec![hit()]));
        assert!(s.pending && s.hits.is_empty());
        assert!(s.finish(c, vec![]));
        assert!(!s.pending && s.hits.is_empty());
    }
    #[test]
    fn local_queries_and_closing_invalidate_remote_searches() {
        let mut s = Search::new(mpsc::unbounded_channel().0);
        for local in ["#rock", ">play", "@", ""] {
            let (id, query) = s.change(" @ artist ").unwrap();
            assert_eq!(query, "artist");
            assert!(s.change(local).is_none());
            assert!(!s.finish(id, vec![hit()]));
            assert!(!s.pending && s.hits.is_empty());
        }
    }
}
