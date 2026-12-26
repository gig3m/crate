//! The full queue: what's played (click to play again), what's playing, and
//! what's next, which can be reordered (drag a row), removed or cleared,
//! plus "stop after this track / album" and Save as playlist. Tracks the
//! engine has already started loading can't be moved or removed.

use gpui::{Context, FontWeight, div, prelude::*, px, rgb, uniform_list};

use crate::{Crate, PAD_X, View, fmt_ms, icons, shell::MONO, theme::Theme};

/// A row being dragged to a new place in the upcoming tracks.
#[derive(Clone)]
pub(crate) struct QueueDrag {
    from: usize,
    version: (u64, u64),
    /// Where the pointer was when the drag began (GPUI starts it 2px from
    /// the press), to tell a wobbled click from a drag that came back.
    start: std::rc::Rc<std::cell::Cell<Option<gpui::Point<gpui::Pixels>>>>,
}

/// A drop this close to where the drag began was a click, not a drag.
pub(crate) fn wobbled_click(start: &std::cell::Cell<Option<gpui::Point<gpui::Pixels>>>, window: &gpui::Window) -> bool {
    start.get().is_some_and(|p| (window.mouse_position() - p).magnitude() < 6.0)
}

pub(crate) struct QueueGhost {
    title: String,
    bg: u32,
    border: u32,
    text: u32,
    /// How far into the row it was grabbed, so the card stays under the pointer.
    grab_x: gpui::Pixels,
}

impl gpui::Render for QueueGhost {
    fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
        div().flex().pl((self.grab_x - px(24.0)).max(px(0.0))).child(
            div()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(rgb(self.bg))
                .border_1()
                .border_color(rgb(self.border))
                .text_size(px(13.0))
                .text_color(rgb(self.text))
                .child(self.title.clone()),
        )
    }
}

/// One line of the list: a section heading or a queue index.
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Head(&'static str),
    Track(usize),
}

/// GPUI requests a window of rows, including up to three section headings.
struct QueueRows {
    current: usize,
    len: usize,
}

impl QueueRows {
    fn count(&self) -> usize {
        self.len + 1 + usize::from(self.current > 0) + usize::from(self.current + 1 < self.len)
    }

    fn get(&self, row: usize) -> Option<Entry> {
        if row >= self.count() {
            return None;
        }
        // Strip the optional PLAYED heading. The remaining heading for
        // NOW PLAYING is then at the current track's queue index.
        let Some(row) = row.checked_sub(usize::from(self.current > 0)) else {
            return Some(Entry::Head("PLAYED"));
        };
        Some(match row.checked_sub(self.current) {
            None => Entry::Track(row),
            Some(0) => Entry::Head("NOW PLAYING"),
            Some(1) => Entry::Track(self.current),
            Some(2) => Entry::Head("NEXT UP"),
            Some(_) => Entry::Track(row - 2),
        })
    }
}

impl Crate {
    /// Open the queue page, scrolled to what's playing.
    pub(crate) fn open_queue(&mut self, cx: &mut Context<Self>) {
        self.ui.now_playing = false;
        if !matches!(self.view, View::Soon("queue")) {
            self.go(View::Soon("queue"));
        }
        if let Some(n) = self.playback.now.as_ref() {
            // Show two rows above the current track (PLAYED and NOW
            // PLAYING add two rows before it, except at the very start).
            self.queue_scroll.scroll_to_item(n.idx, gpui::ScrollStrategy::Top);
        }
        cx.notify();
    }

    pub(crate) fn queue_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let title = |sub: String| {
            div()
                .px(px(PAD_X))
                .pt(px(28.0))
                .pb(px(14.0))
                .flex()
                .items_baseline()
                .gap(px(14.0))
                .child(div().text_size(px(30.0)).font_weight(FontWeight::BOLD).text_color(rgb(t.text_strong)).child("Queue"))
                .child(div().font_family(MONO).text_size(px(13.0)).text_color(rgb(t.muted)).child(sub))
        };
        let Some(n) = self.playback.now.as_ref() else {
            return div().flex().flex_col().child(title("nothing playing".into())).into_any_element();
        };
        let left = n.remaining_ms();
        let upcoming = n.tracks.len().saturating_sub(n.idx + 1);
        let sub = format!("{} · {upcoming} up next · {} left", n.context, fmt_ms(left));

        let pill = |id: &'static str, label: String, on: bool| {
            div()
                .id(id)
                .h(px(34.0))
                .px(px(14.0))
                .flex()
                .items_center()
                .rounded(px(17.0))
                .border_1()
                .border_color(rgb(if on { t.accent } else { t.line }))
                .text_size(px(13.0))
                .text_color(rgb(if on { t.accent } else { t.text }))
                .cursor_pointer()
                .hover(|d| d.bg(rgb(t.raised)))
                .child(label)
        };
        let after_track = self.playback.stop_after == Some(n.idx) && !self.playback.stop_after_album;
        let after_album = self.playback.stop_after.is_some() && self.playback.stop_after_album;
        let save_title = n.context.clone();
        let actions = div()
            .px(px(PAD_X))
            .pb(px(14.0))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.0))
            .child(pill("q-stop-track", "Stop after this track".into(), after_track).on_click(cx.listener(|this, _, _, cx| this.toggle_stop_after(false, cx))))
            .child(pill("q-stop-album", "Stop after this album".into(), after_album).on_click(cx.listener(|this, _, _, cx| this.toggle_stop_after(true, cx))))
            .child(div().flex_1())
            .when(upcoming > 0, |d| d.child(pill("q-clear", "Clear upcoming".into(), false).on_click(cx.listener(|this, _, _, cx| this.clear_upcoming(cx)))))
            .child(pill("q-save", "Save as playlist".into(), false).on_click(cx.listener(move |this, _, window, cx| {
                this.save_as_playlist(None, save_title.clone(), window, cx);
            })));

        let count = QueueRows { current: n.idx, len: n.tracks.len() }.count();
        let list = uniform_list(
            "queue-list",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let t = this.theme.clone();
                let Some(n) = this.playback.now.as_ref() else { return Vec::new() };
                let (idx, version, refill) = (n.idx, n.queue_version(), n.refill.is_some());
                // GPUI stores a pending press under the element ID before
                // starting a drag. Scope rows and their buttons to this edit.
                let row_id: gpui::SharedString = format!("q-row-{}-{}", version.0, version.1).into();
                let first = this.first_editable();
                let rows = QueueRows { current: idx, len: n.tracks.len() };
                range.filter_map(|r| rows.get(r).map(|entry| (r, entry)))
                    .map(|(k, entry)| match entry {
                        Entry::Head(h) => div()
                            .id(("q-head", k))
                            .w_full()
                            .h(px(52.0))
                            .px(px(12.0))
                            .flex()
                            .items_end()
                            .pb(px(8.0))
                            .font_family(MONO)
                            .font_weight(FontWeight::MEDIUM)
                            .text_size(px(11.0))
                            .text_color(rgb(t.text2))
                            .child(if h == "NEXT UP" && refill { "NEXT UP · RADIO KEEPS GOING" } else { h })
                            .into_any_element(),
                        Entry::Track(i) => {
                            let tr = &n.tracks[i];
                            this.request_thumb(&tr.thumb);
                            let art = this.cover_image(&tr.thumb, "", 36.0, 4.0).into_any_element();
                            let playing = i == idx;
                            let played = i < idx;
                            let editable = i >= first && i > idx;
                            let stop_line = this.playback.stop_after == Some(i) && i + 1 < n.tracks.len();
                            let (bg, border, text) = (t.raised, t.line, t.text);
                            div()
                                .id((row_id.clone(), i))
                                .group("q-row")
                                .w_full()
                                .h(px(52.0))
                                .px(px(12.0))
                                .flex()
                                .items_center()
                                .gap(px(12.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .when(playing, |d| d.bg(rgb(t.raised)))
                                .when(played, |d| d.opacity(0.55))
                                .when(stop_line, |d| d.border_b_2().border_color(rgb(t.red)))
                                .hover(|d| d.bg(rgb(t.raised)))
                                .when(editable, |d| {
                                    let accent = t.accent;
                                    let gtitle = tr.title.clone();
                                    // The whole row drags (a click without movement still plays).
                                    d.on_drag(QueueDrag { from: i, version, start: Default::default() }, move |dr, at, window, cx| {
                                        dr.start.set(Some(window.mouse_position()));
                                        let title = gtitle.clone();
                                        cx.new(|_| QueueGhost { title, bg, border, text, grab_x: at.x })
                                    })
                                    .drag_over::<QueueDrag>(move |st, dr, _, _| {
                                        if dr.version != version || dr.from == i {
                                            st
                                        } else if dr.from < i {
                                            st.border_b_2().border_color(rgb(accent))
                                        } else {
                                            st.border_t_2().border_color(rgb(accent))
                                        }
                                    })
                                    .on_drop(cx.listener(move |this, dr: &QueueDrag, window, cx| {
                                        // An intervening edit can put a different occurrence
                                        // of the same song at either index. Cancel a stale drag.
                                        let Some(n) = &this.playback.now else { return };
                                        if dr.version != version || n.queue_version() != version {
                                            return;
                                        }
                                        if dr.from != i {
                                            this.move_upcoming(dr.from, i, cx);
                                        } else if n.idx != i && wobbled_click(&dr.start, window) {
                                            this.play_from(i, 0, cx);
                                        }
                                    }))
                                })
                                .child(
                                    div()
                                        .w(px(36.0))
                                        .h_full()
                                        .relative()
                                        .flex()
                                        .items_center()
                                        .font_family(MONO)
                                        .text_size(px(12.0))
                                        .text_color(rgb(if playing { t.accent } else { t.muted }))
                                        .child(div().when(!playing, |d| d.group_hover("q-row", |s| s.opacity(0.0))).child(if playing {
                                            Self::now_marker(t.accent).into_any_element()
                                        } else {
                                            div().child((i + 1).to_string()).into_any_element()
                                        }))
                                        // On hover the number gives way to a play button
                                        // (the playing row keeps its marker).
                                        .when(!playing, |d| d.child(
                                            div()
                                                .id(("q-play", i))
                                                .absolute()
                                                .left(px(-6.0))
                                                .top_0()
                                                .bottom_0()
                                                .w(px(30.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .opacity(0.0)
                                                .group_hover("q-row", |s| s.opacity(1.0))
                                                .child(icons::icon("play", crate::ROW_PLAY_ICON, t.text))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    if this.playback.now.as_ref().is_some_and(|n| n.queue_version() == version) {
                                                        this.play_from(i, 0, cx);
                                                    }
                                                })),
                                        )),
                                )
                                .child(div().flex_none().child(art))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(div().text_size(px(14.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(if playing { t.accent } else { t.text })).truncate().child(tr.title.clone()))
                                        .child(div().text_size(px(12.0)).text_color(rgb(t.muted)).child(this.track_byline("by", tr, cx))),
                                )
                                .when(stop_line, |d| d.child(div().font_family(MONO).text_size(px(10.0)).text_color(rgb(t.red)).child("STOPS HERE")))
                                .child(this.track_stars(format!("q-r-{i}"), tr, &t, cx))
                                .child(div().w(px(56.0)).flex().justify_end().font_family(MONO).text_size(px(12.0)).text_color(rgb(t.muted)).child(fmt_ms(tr.duration_ms)))
                                .child(
                                    div().w(px(28.0)).flex().justify_center().when(editable, |d| {
                                        d.child(
                                            div()
                                                .id(("q-rm", i))
                                                .size(px(24.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded(px(6.0))
                                                .opacity(0.0)
                                                .group_hover("q-row", |s| s.opacity(1.0))
                                                .hover(|d| d.bg(rgb(t.surface)))
                                                .text_size(px(15.0))
                                                .text_color(rgb(t.muted))
                                                .child("×")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    if this.playback.now.as_ref().is_some_and(|n| n.queue_version() == version) {
                                                        this.remove_upcoming(i, cx);
                                                    }
                                                })),
                                        )
                                    }),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.playback.now.as_ref().is_some_and(|n| n.queue_version() == version && n.idx != i) {
                                        this.play_from(i, 0, cx);
                                    }
                                }))
                                .into_any_element()
                        }
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.queue_scroll)
        .flex_1()
        .px(px(PAD_X));

        div().size_full().flex().flex_col().child(title(sub)).child(actions).child(list).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry::*, QueueRows};

    #[test]
    fn rows_include_only_nonempty_sections_and_ignore_stale_scroll_ranges() {
        for len in 1..20 {
            for current in 0..len {
                let rows = QueueRows { current, len };
                let mut expected = Vec::new();
                if current > 0 {
                    expected.push(Head("PLAYED"));
                    expected.extend((0..current).map(Track));
                }
                expected.extend([Head("NOW PLAYING"), Track(current)]);
                if current + 1 < len {
                    expected.push(Head("NEXT UP"));
                    expected.extend((current + 1..len).map(Track));
                }
                assert_eq!(rows.count(), expected.len());
                assert_eq!((0..expected.len() + 3).filter_map(|r| rows.get(r)).collect::<Vec<_>>(), expected);
            }
        }
    }
}
