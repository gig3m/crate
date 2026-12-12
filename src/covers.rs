//! Keep compressed covers available for instant reuse, but retire old GPUI
//! decodes and atlas entries as the user scrolls through the library.
use gpui::{App, Image, Window};
use std::{cell::RefCell, collections::HashMap, sync::Arc};

// A 368px cover is about 529 KiB decoded. Leave room for several screens.
// Trim in batches so scrolling doesn't sort the working set on every frame.
const HIGH_WATER: usize = 160;
const KEEP: usize = 128;

#[derive(Default)]
pub(crate) struct Covers {
    encoded: HashMap<String, Arc<Image>>,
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

    pub(crate) fn insert(&mut self, thumb: String, image: Arc<Image>) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::ImageFormat;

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
