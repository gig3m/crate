//! Palette query lifecycle, from keystroke to selection.
use crate::{
    Crate, palette,
    plex::{SearchHit, SearchRequest},
};
use gpui::Context;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(crate) struct Search {
    tx: mpsc::UnboundedSender<SearchRequest>,
    generation: u64,
    pub(crate) query: String,
    pub(crate) hits: Vec<SearchHit>,
    pub(crate) pending: bool,
}

impl Search {
    pub(crate) fn new(tx: mpsc::UnboundedSender<SearchRequest>) -> Self {
        Self { tx, generation: 0, query: String::new(), hits: Vec::new(), pending: false }
    }

    pub(crate) fn change(&mut self, input: &str) -> Option<(u64, String)> {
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
        self.hits = hits;
        true
    }
}

impl Crate {
    pub(crate) fn on_search_change(&mut self, q: String, cx: &mut Context<Self>) {
        cx.notify();
        let Some((generation, query)) = self.results.change(&q) else { return };
        let tx = self.results.tx.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            if this.update(cx, |this, _| this.results.generation != generation).unwrap_or(true) {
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
                if this.results.finish(generation, hits) {
                    for h in &this.results.hits {
                        if !h.thumb.is_empty() && !this.art.contains_key(&h.thumb) && this.requested.insert(h.thumb.clone()) {
                            let _ = this.art_tx.send(crate::plex::ArtRequest { thumb: h.thumb.clone() });
                        }
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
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
