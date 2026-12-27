//! Canvas keys for lists: j/k move a cursor through the Albums grid or list
//! and an album's tracks, Enter opens or plays it, x marks it, r starts
//! radio from the selection (marked albums, else the cursor, else the
//! album or artist on screen, else the playing track).

use gpui::{Context, px};

use crate::{Crate, View, album::TrackRows};

/// GPUI reports the album body's position before scrolling. Apply the
/// offset once to find the first visible track and keep the selection in view.
fn track_cursor(rows: &TrackRows, next: Option<usize>, body_y: f32, offset: f32, height: f32) -> (usize, f32) {
    const MARGIN: f32 = 12.0;
    let top = body_y + offset + rows.heights.head;
    let index = next.unwrap_or_else(|| rows.first_track_at(-top));
    let y = top + rows.track_top(index);
    let delta = if y < MARGIN { MARGIN - y } else { (height - MARGIN - (y + rows.heights.row)).min(0.0) };
    (index, offset + delta)
}

impl Crate {
    /// Length of the list the cursor moves through on this view.
    fn cursor_len(&self) -> usize {
        match &self.view {
            View::Library => self.cells(),
            View::Album { tracks: Some(t), .. } => t.len(),
            _ => 0,
        }
    }

    /// Now Playing covers the lists (it isn't drawn in the compact layout).
    pub(crate) fn overlay_shown(&self) -> bool {
        self.ui.now_playing && self.playback.now.is_some() && !self.ui.compact
    }

    pub(crate) fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.overlay_shown() {
            return;
        }
        let len = self.cursor_len();
        if len == 0 {
            return;
        }
        // With no cursor yet, start on the first row on screen.
        let next = self.ui.cursor.map(|c| (c as isize + delta).clamp(0, len as isize - 1) as usize);
        let index = match &self.view {
            View::Library => {
                let index = next.unwrap_or_else(|| {
                    let scrolled: f32 = (-self.scroll.0.borrow().base_handle.offset().y).into();
                    let row_h = if self.lib_list { crate::library::LIST_ROW_H } else { self.row_h() };
                    let row = (scrolled / row_h.max(1.0) - 0.01).ceil().max(0.0) as usize;
                    if self.lib_list { row } else { row * self.cols.max(1) }
                }).min(len - 1);
                let row = if self.lib_list { index } else { index / self.cols.max(1) };
                self.scroll.scroll_to_item(row, gpui::ScrollStrategy::Nearest);
                index
            }
            View::Album { tracks: Some(tracks), .. } => {
                self.reveal_track(&TrackRows::new(tracks, self.ui.track_heights), next)
            }
            _ => return,
        };
        self.ui.cursor = Some(index);
        cx.notify();
    }

    /// Shared by the track cursor and Tab movement between playlist buttons.
    pub(crate) fn reveal_track(&self, rows: &TrackRows, next: Option<usize>) -> usize {
        let scroll = &self.page_scroll;
        // A mix includes actions in its header. Albums have a separate action bar.
        let body_index = if matches!(self.view, View::Mix { .. }) { 1 } else { 2 };
        let Some(body) = scroll.bounds_for_item(body_index) else { return next.unwrap_or(0) };
        let view = scroll.bounds();
        let mut off = scroll.offset();
        let (index, y) = track_cursor(rows, next, (body.top() - view.top()).into(), off.y.into(), view.size.height.into());
        off.y = px(y).min(px(0.0)).max(-scroll.max_offset().y);
        scroll.set_offset(off);
        index
    }

    /// Enter: open the album under the cursor, or play the track under it.
    pub(crate) fn activate_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.ui.cursor else { return };
        if self.overlay_shown() {
            return;
        }
        match &self.view {
            View::Library => {
                let ix = self.cell_album(c);
                if self.album(ix).is_some() {
                    self.open_album(ix, cx);
                }
            }
            View::Album { ix, tracks: Some(tracks) } => {
                if c < tracks.len()
                    && let Some(album) = self.album(*ix).cloned()
                {
                    let tracks = tracks.clone();
                    self.play_tracks(album, tracks, c, cx);
                }
            }
            _ => {}
        }
    }

    /// x: mark or unmark the album under the cursor (Albums only).
    pub(crate) fn toggle_cursor_mark(&mut self, cx: &mut Context<Self>) {
        let (View::Library, Some(c)) = (&self.view, self.ui.cursor) else { return };
        let Some(key) = self.album(self.cell_album(c)).map(|a| a.rating_key.clone()) else { return };
        if let Some(p) = self.ui.selection.iter().position(|k| *k == key) {
            self.ui.selection.remove(p);
        } else {
            self.ui.selection.push(key);
        }
        cx.notify();
    }

    /// r: Plex radio from whatever is selected.
    pub(crate) fn radio_from_selection(&mut self, cx: &mut Context<Self>) {
        let mut note = None;
        let seed: Option<(String, String)> = match &self.view {
            _ if self.overlay_shown() => None,
            View::Library if !self.ui.selection.is_empty() => {
                let key = self.ui.selection[0].clone();
                let title = self.catalog.album_by_key(&key).map(|a| a.title.clone()).unwrap_or_default();
                if self.ui.selection.len() > 1 {
                    // Plex radio takes one seed; say which one was used.
                    note = Some("radio starts from one album: the first marked".to_string());
                }
                self.ui.selection.clear();
                Some((key, title))
            }
            View::Library => self.ui.cursor.and_then(|c| self.album(self.cell_album(c))).map(|a| (a.rating_key.clone(), a.title.clone())),
            View::Album { ix, tracks } => match (self.ui.cursor, tracks) {
                (Some(c), Some(t)) if c < t.len() => Some((t[c].rating_key.clone(), t[c].title.clone())),
                _ => self.album(*ix).map(|a| (a.rating_key.clone(), a.title.clone())),
            },
            View::Artist { key, name, .. } => Some((key.clone(), name.clone())),
            _ => None,
        };
        // Nothing picked on screen (or Now Playing is up): the playing track.
        let seed = seed.or_else(|| self.playback.now.as_ref().and_then(|n| n.tracks.get(n.idx)).map(|t| (t.rating_key.clone(), t.title.clone())));
        match seed {
            Some((key, title)) => {
                let name = format!("{title} Radio");
                // The note shows when this radio's queue starts; any other queue drops it.
                self.playback.play_note = note.map(|n| (name.clone(), n));
                self.play_radio(&key, name, cx);
            }
            None => {
                self.status = "Pick an album or track to start radio from".into();
                cx.notify();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{album::TrackHeights, plex::Track};

    #[test]
    fn cursor_positions_include_headers_only_for_multi_disc_albums() {
        let positions = |discs: &[u32]| {
            let tracks: Vec<_> = discs.iter().map(|&disc| Track { disc, ..Default::default() }).collect();
            let rows = TrackRows::new(&tracks, TrackHeights::new(|h| h));
            (0..tracks.len()).map(|i| rows.heights.head + rows.track_top(i)).collect::<Vec<_>>()
        };
        assert_eq!(positions(&[0, 1]), [27.0, 79.0]);
        assert_eq!(positions(&[0, 1, 2, 2]), [63.0, 115.0, 203.0, 255.0]);
    }

    #[test]
    fn scrolled_cursor_starts_on_screen_and_reveals_each_track_once() {
        let tracks: Vec<_> = (0..70).map(|i| Track { disc: 1 + i / 14, ..Default::default() }).collect();
        let rows = TrackRows::new(&tracks, TrackHeights::new(|h| h));
        let step = |next, offset| track_cursor(&rows, next, 360.0, offset, 728.0);
        assert_eq!(step(None, -1145.0), (14, -1145.0));
        let (i, offset) = step(Some(59), -1145.0);
        assert_eq!((i, offset), (59, -2971.0));
        assert_eq!(step(Some(i), offset), (i, offset));
        assert_eq!(step(Some(60), offset), (60, offset - rows.heights.row));
        assert_eq!(step(Some(0), offset), (0, -411.0));
    }
}
