//! Keep compressed covers available for instant reuse, but retire old GPUI
//! decodes and atlas entries as the user scrolls through the library.
use gpui::{App, Image, Window};
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use crate::plex::{ArtRequest, Track};
use tokio::sync::oneshot;

// A 368px cover is about 529 KiB decoded. Leave room for several screens.
// Trim in batches so scrolling doesn't sort the working set on every frame.
const HIGH_WATER: usize = 160;
const KEEP: usize = 128;

#[derive(Default)]
pub(crate) struct Covers {
    encoded: HashMap<String, Arc<Image>>,
    // Rows request covers while borrowing tracks from the queue or mix.
    pending: RefCell<HashMap<String, oneshot::Receiver<()>>>,
    prefetch: RefCell<HashMap<String, oneshot::Receiver<()>>>,
    // GPUI hashes the bytes, so two Plex paths can share a decoded image.
    recent: RefCell<HashMap<u64, (u64, Arc<Image>)>>,
    frame: u64,
}

impl Covers {
    pub(crate) fn len(&self) -> usize {
        self.encoded.len()
    }

    pub(crate) fn contains_key(&self, thumb: &str) -> bool {
        self.encoded.contains_key(thumb)
    }

    pub(crate) fn request(&self, thumb: &str) -> Option<ArtRequest> {
        if thumb.is_empty() || self.contains_key(thumb) || self.pending.borrow().contains_key(thumb) {
            return None;
        }
        // Promote a prefetch in place when a visible row needs it. A skip
        // can then cancel the other speculative requests without losing it.
        if let Some(demand) = self.prefetch.borrow_mut().remove(thumb) {
            self.pending.borrow_mut().insert(thumb.to_owned(), demand);
            return None;
        }
        Some(new_request(&mut self.pending.borrow_mut(), thumb))
    }

    pub(crate) fn prefetch(&self, tracks: &[Track], mut send: impl FnMut(ArtRequest)) {
        let mut window = self.prefetch.borrow_mut();
        window.retain(|key, _| tracks.iter().any(|t| &t.thumb == key));
        for track in tracks {
            let thumb = &track.thumb;
            if !thumb.is_empty() && !self.contains_key(thumb) && !window.contains_key(thumb) && !self.pending.borrow().contains_key(thumb) {
                send(new_request(&mut window, thumb));
            }
        }
    }

    pub(crate) fn end_request(&mut self, thumb: &str) {
        self.pending.get_mut().remove(thumb);
        self.prefetch.get_mut().remove(thumb);
    }

    pub(crate) fn take_pending(&mut self) -> impl Iterator<Item = String> + use<> {
        self.prefetch.get_mut().clear();
        std::mem::take(self.pending.get_mut()).into_keys()
    }

    pub(crate) fn insert(&mut self, thumb: String, image: Arc<Image>) {
        self.end_request(&thumb);
        self.encoded.insert(thumb, image);
    }

    pub(crate) fn get(&self, thumb: &str) -> Option<&Arc<Image>> {
        let image = self.encoded.get(thumb)?;
        self.recent.borrow_mut().entry(image.id()).and_modify(|entry| entry.0 = self.frame).or_insert_with(|| (self.frame, image.clone()));
        Some(image)
    }

    pub(crate) fn begin_frame(&mut self, window: &mut Window, cx: &mut App) {
        for image in self.retire() {
            if let Some(rendered) = image.clone().get_render_image(window, cx) {
                cx.drop_image(rendered, Some(window));
            }
            image.remove_asset(cx);
        }
    }

    fn retire(&mut self) -> Vec<Arc<Image>> {
        let previous = self.frame;
        self.frame += 1;
        let recent = self.recent.get_mut();
        if recent.len() <= HIGH_WATER {
            return Vec::new();
        }
        // Never evict the last frame's visible set, even on a very large display.
        let mut cold: Vec<_> = recent.iter().filter_map(|(&id, &(frame, _))| (frame < previous).then_some((frame, id))).collect();
        cold.sort_unstable();
        cold.into_iter().take(recent.len() - KEEP).filter_map(|(_, id)| recent.remove(&id).map(|(_, image)| image)).collect()
    }
}

fn new_request(pending: &mut HashMap<String, oneshot::Receiver<()>>, thumb: &str) -> ArtRequest {
    let (demand, owner) = oneshot::channel();
    pending.insert(thumb.to_owned(), owner);
    ArtRequest { thumb: thumb.to_owned(), demand, attempt: 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::ImageFormat;

    #[test]
    fn skips_cancel_obsolete_prefetch_but_retain_visible_rows_and_shared_covers() {
        let mut covers = Covers::default();
        let mut sent = Vec::new();
        let track = |key: usize| Track { thumb: key.to_string(), ..Default::default() };
        covers.prefetch(&[track(0), track(1), track(1)], |r| sent.push(r));
        assert_eq!(sent.len(), 2);
        assert!(covers.request("1").is_none());
        for position in 1..=100 {
            let tracks: Vec<_> = (position * 10..position * 10 + 10).map(track).collect();
            covers.prefetch(&tracks, |r| sent.push(r));
        }
        assert!(!sent[0].wanted());
        assert!(sent[1].wanted());
        assert_eq!(sent.iter().filter(|r| r.wanted()).count(), 11);
        assert_eq!(sent[sent.len() - 10].thumb, "1000");
        // Reconnect retries visible rows and rebuilds just the current window.
        assert_eq!(covers.take_pending().collect::<Vec<_>>(), ["1"]);
        assert!(sent.iter().all(|r| !r.wanted()));
        let retry = covers.request("1").unwrap();
        covers.insert("1".into(), Arc::new(Image::from_bytes(ImageFormat::Jpeg, vec![1])));
        assert!(!retry.wanted());
        assert!(covers.request("1").is_none());
    }

    #[test]
    fn scrolling_retires_old_decodes_but_keeps_the_bytes_and_visible_covers() {
        let mut covers = Covers::default();
        for i in 0..=HIGH_WATER {
            let key = i.to_string();
            covers.insert(key.clone(), Arc::new(Image::from_bytes(ImageFormat::Jpeg, key.as_bytes().to_vec())));
            covers.get(&key).unwrap();
        }
        assert!(covers.retire().is_empty());
        let visible = covers.get("0").unwrap().clone();
        covers.insert("alias".into(), visible.clone());
        covers.get("alias").unwrap();
        let retired = covers.retire();
        assert_eq!(retired.len(), HIGH_WATER + 1 - KEEP);
        assert!(retired.iter().all(|image| image.id() != visible.id()));
        assert_eq!(covers.len(), HIGH_WATER + 2);
        let thumb = std::str::from_utf8(retired[0].bytes()).unwrap();
        assert_eq!(covers.get(thumb).unwrap().id(), retired[0].id());
        assert_eq!(covers.recent.borrow().len(), KEEP + 1);
    }
}
