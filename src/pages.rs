//! Sidebar library pages: Artists, Tracks, Playlists, Genres & Moods, History.

use gpui::{Context, FontWeight, div, prelude::*, px, rgb, uniform_list};

use crate::{
    Crate, PAD_X, fmt_ms,
    library::{GRID_GAP_X, LibFilter},
    plex::Track,
    shell::MONO,
    theme::Theme,
};

/// A section inside a scrolling page. Reserve its full height for layout,
/// then build just the rows inside the current clip, after GPUI has applied
/// scrolling and resizing. The page and its sidebar keep a single scroll handle.
pub(crate) fn visible_rows(
    height: f32,
    render: impl FnOnce(std::ops::Range<f32>, &mut gpui::Window, &mut gpui::App) -> (f32, gpui::AnyElement) + 'static,
) -> impl IntoElement {
    gpui::canvas(
        move |bounds, window, cx| {
            let clip = window.content_mask().bounds;
            let top = f32::from(clip.top() - bounds.top()).max(0.0);
            let bottom = f32::from(clip.bottom() - bounds.top()).min(height);
            // An offscreen section still contributes keyboard focus targets.
            let clip = if top < bottom { top..bottom } else { 0.0..0.0 };
            let (y, mut rows) = render(clip, window, cx);
            let available = gpui::size(gpui::AvailableSpace::Definite(bounds.size.width), gpui::AvailableSpace::MaxContent);
            rows.prepaint_as_root(bounds.origin + gpui::point(px(0.0), px(y)), available, window, cx);
            rows
        },
        |_, mut rows, window, cx| rows.paint(window, cx),
    )
    .w_full()
    .h(px(height))
    .flex_none()
}

fn title(s: &'static str, sub: String, t: &Theme) -> gpui::Div {
    div()
        .px(px(PAD_X))
        .pt(px(4.0))
        .pb(px(18.0))
        .flex()
        .items_baseline()
        .gap(px(14.0))
        .child(div().text_size(px(30.0)).font_weight(FontWeight::BOLD).text_color(rgb(t.text_strong)).child(s))
        .child(div().font_family(MONO).text_size(px(13.0)).text_color(rgb(t.muted)).child(sub))
}

impl Crate {
    /// Data a page needs when it opens.
    pub(crate) fn load_page(&mut self, id: &str, cx: &mut Context<Self>) {
        let section = crate::section();
        match id {
            "history" => {
                self.page_error.remove("history");
                let rx = crate::plex_call(move |c| async move { c.history(&section, 200).await });
                cx.spawn(async move |this, cx| {
                    let res = rx.await;
                    if let Ok(Err(e)) = &res {
                        let e = format!("{e:#}");
                        this.update(cx, |this, cx| {
                            this.page_error.insert("history", e);
                            cx.notify();
                        })
                        .ok();
                    }
                    if let Ok(Ok(h)) = res {
                        this.update(cx, |this, cx| {
                            // History doesn't carry ratings: fetch the ones not known yet.
                            let mut keys: Vec<String> = Vec::new();
                            for it in &h {
                                if !it.rating_key.is_empty() && !this.ratings.contains_key(&it.rating_key) && !keys.contains(&it.rating_key) {
                                    keys.push(it.rating_key.clone());
                                }
                            }
                            this.history = Some(h);
                            this.fetch_ratings(keys, cx);
                            cx.notify();
                        })
                        .ok();
                    }
                })
                .detach();
            }
            "tracks" => {
                self.page_error.remove("tracks");
                let rx = crate::plex_call(move |c| async move { c.top_tracks(&section, 300).await });
                cx.spawn(async move |this, cx| {
                    let res = rx.await;
                    if let Ok(Err(e)) = &res {
                        let e = format!("{e:#}");
                        this.update(cx, |this, cx| {
                            this.page_error.insert("tracks", e);
                            cx.notify();
                        })
                        .ok();
                    }
                    if let Ok(Ok(v)) = res {
                        this.update(cx, |this, cx| {
                            this.top_tracks = Some(v);
                            cx.notify();
                        })
                        .ok();
                    }
                })
                .detach();
            }
            _ => {}
        }
    }

    pub(crate) fn artists_view(&mut self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let n = self.catalog.artists().len();
        let cols = self.cols.max(1);
        let rows = n.div_ceil(cols);
        let list = uniform_list(
            "artists",
            rows,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let t = this.theme.clone();
                let w = this.card_w;
                range
                    .map(|r| {
                        let row: Vec<(String, String, usize)> = (0..cols).filter_map(|c| this.catalog.artists().get(r * cols + c).cloned()).collect();
                        let cards: Vec<_> = row
                            .into_iter()
                            .map(|(key, name, count)| {
                                let thumb = if crate::providers::external(&key) {
                                    this.plex.sources.as_ref().and_then(|lib|lib.artist_thumb(&key)).unwrap_or_default()
                                } else { format!("/library/metadata/{key}/thumb") };
                                this.request_thumb(&thumb);
                                let face = this.cover_image(&thumb, "", w, w / 2.0).into_any_element();
                                let (k2, n2) = (key.clone(), name.clone());
                                div()
                                    .id(gpui::SharedString::from(format!("artist-{key}")))
                                    .w(px(w))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(7.0))
                                    .cursor_pointer()
                                    .child(face)
                                    .child(div().w_full().text_center().text_size(px(13.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).truncate().child(name))
                                    .child(div().font_family(MONO).text_size(px(11.0)).text_color(rgb(t.muted)).child(if count == 1 { "1 album".to_string() } else { format!("{count} albums") }))
                                    .on_click(cx.listener(move |this, _, _, cx| this.open_artist(k2.clone(), n2.clone(), cx)))
                            })
                            .collect();
                        div().h(px(this.row_h() + 4.0)).pl(px(PAD_X)).flex().gap(px(GRID_GAP_X)).children(cards)
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.artist_scroll)
        .flex_1();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(title("Artists", format!("{n} album artists"), t))
            .child(list)
            .into_any_element()
    }

    fn track_row(&self, i: usize, tr: &Track, right: String, t: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let art = self.cover_or_mark(&tr.thumb, "", 40.0, 4.0);
        let playing = self.playback.now.as_ref().is_some_and(|n| n.tracks.get(n.idx).is_some_and(|x| x.rating_key == tr.rating_key));
        div()
            .id(("trow", i))
            .h(px(52.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(14.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .when(playing, |d| d.bg(rgb(t.raised)))
            .hover(|d| d.bg(rgb(t.raised)))
            .child(div().w(px(32.0)).font_family(MONO).text_size(px(12.0)).text_color(rgb(if playing { t.accent } else { t.muted })).child((i + 1).to_string()))
            .child(art)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(14.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(if playing { t.accent } else { t.text })).truncate().child(tr.title.clone()))
                    .child(div().text_size(px(12.0)).text_color(rgb(t.muted)).child(self.track_byline("by", tr, cx))),
            )
            .child(self.track_stars(format!("trow-r-{i}"), tr, t, cx))
            .child(div().w(px(140.0)).flex_none().flex().justify_end().whitespace_nowrap().font_family(MONO).text_size(px(12.0)).text_color(rgb(t.text2)).child(right))
    }

    /// A page still loading, or (with Retry) one whose load failed.
    fn page_waiting(&self, name: &'static str, id: &'static str, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(err) = self.page_error.get(id).cloned() else {
            return title(name, "loading…".into(), t).into_any_element();
        };
        div()
            .flex()
            .flex_col()
            .child(title(name, "couldn't load".into(), t))
            .child(
                div()
                    .px(px(PAD_X))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(div().text_size(px(13.0)).text_color(rgb(t.text2)).child(err))
                    .child(
                        div()
                            .id(("page-retry", id.len()))
                            .w(px(96.0))
                            .h(px(34.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(rgb(t.line))
                            .text_size(px(13.0))
                            .text_color(rgb(t.text))
                            .cursor_pointer()
                            .hover(|d| d.bg(rgb(t.raised)))
                            .child("Retry")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_page(id, cx);
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn tracks_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(top) = self.top_tracks.as_ref() else {
            return self.page_waiting("Most played", "tracks", t, cx);
        };
        let rows = uniform_list("tracks", top.len(), cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
            range.filter_map(|i| {
                let (tr, plays) = this.top_tracks.as_ref()?.get(i)?.clone();
                this.request_thumb(&tr.thumb);
                let row = this.track_row(i, &tr, format!("{plays} plays · {}", fmt_ms(tr.duration_ms)), &this.theme, cx)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let all = this.top_tracks.iter().flatten().map(|x| x.0.clone()).collect();
                        this.start_queue("Most played".into(), None, all, i, cx);
                    }));
                Some(div().px(px(PAD_X)).child(row))
            }).collect::<Vec<_>>()
        })).track_scroll(&self.page_list_scroll).flex_1();
        div().flex_1().min_h_0().flex().flex_col()
            .child(title("Most played", format!("your top {} tracks", top.len()), t))
            .child(rows).into_any_element()
    }

    pub(crate) fn history_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(h) = self.history.as_ref() else {
            return self.page_waiting("History", "history", t, cx);
        };
        let rows = uniform_list("history", h.len(), cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
            range.filter_map(|i| {
                let it = this.history.as_ref()?.get(i)?.clone();
                let tr = Track {
                    rating_key: it.rating_key,
                    title: it.title,
                    artist: it.artist,
                    album_key: it.album_key,
                    album_title: it.album,
                    thumb: it.thumb,
                    ..Default::default()
                };
                this.request_thumb(&tr.thumb);
                let row = this.track_row(i, &tr, crate::home::ago(it.viewed_at), &this.theme, cx)
                    .on_click(cx.listener(move |this, _, _, cx| this.play_track_in_album(&tr.album_key, tr.rating_key.clone(), cx)));
                Some(div().px(px(PAD_X)).child(row))
            }).collect::<Vec<_>>()
        })).track_scroll(&self.page_list_scroll).flex_1();
        div().flex_1().min_h_0().flex().flex_col()
            .child(title("History", "plays from every client on your server".into(), t))
            .child(rows).into_any_element()
    }

    pub(crate) fn playlists_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let n = self.playlists().len();
        let cols = self.cols.max(1);
        let rows = uniform_list(
            "playlists",
            n.div_ceil(cols),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let t = &this.theme;
                let w = this.card_w;
                let lists = this.playlists();
                range.map(|r| {
                    let cards = lists.iter().skip(r * cols).take(cols).map(|p| {
                        this.request_thumb(&p.thumb);
                        let cover = this.cover_image(&p.thumb, "", w, 8.0).into_any_element();
                        let (k, n) = (p.rating_key.clone(), p.title.clone());
                        div()
                            .id(gpui::SharedString::from(format!("plist-{k}")))
                            .w(px(w))
                            .flex()
                            .flex_col()
                            .gap(px(7.0))
                            .cursor_pointer()
                            .child(cover)
                            .child(div().text_size(px(13.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).truncate().child(p.title.clone()))
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.muted))
                                    .child(format!("{}{} tracks", if p.smart { "smart · " } else { "" }, p.count)),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.open_playlist(k.clone(), n.clone(), cx)))
                    });
                    div().h(px(this.row_h() + 4.0)).pl(px(PAD_X)).flex().gap(px(GRID_GAP_X)).children(cards)
                }).collect::<Vec<_>>()
            }),
        ).track_scroll(&self.page_list_scroll).flex_1();
        div().flex_1().min_h_0().flex().flex_col()
            .child(title("Playlists", format!("{n} playlists · click to open"), t))
            .child(rows)
            .into_any_element()
    }

    pub(crate) fn offline_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::offline::fmt_bytes;
        let albums = &self.offline.index.albums;
        let total = self.offline.total_bytes;
        let rows = uniform_list("offline", albums.len(), cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
            let t = &this.theme;
            range.filter_map(|i| this.offline.index.albums.get(i)).map(|a| {
                this.request_thumb(&a.thumb);
                let size = a.bytes;
                let title = a.title.clone();
                let job = this.offline.job.as_ref().filter(|j| j.key == a.key);
                let queued = this.offline.queue.contains(&a.key);
                let state = match job {
                    Some(j) => format!("downloading {}/{}", j.done_tracks, j.total_tracks),
                    None if a.complete => format!("{} tracks · {}", a.tracks.len(), fmt_bytes(size)),
                    None if queued && !this.plex.can_download(&a.key) => "waiting for server".into(),
                    None if queued => "queued".into(),
                    None => a.failed.clone().map(|f| format!("failed: {f}")).unwrap_or_else(|| "download failed".into()),
                };
                let can_retry = job.is_none() && !a.complete && !queued;
                let rk = a.key.clone();
                let open_key = a.key.clone();
                let key = a.key.clone();
                div()
                    .id(gpui::SharedString::from(format!("kept-{}", a.key)))
                    .h(px(64.0))
                    .w_full()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .rounded(px(8.0))
                    .hover(|d| d.bg(rgb(t.raised)))
                    .child(this.cover_or_mark(&a.thumb, &a.key, 48.0, 4.0))
                    .child(
                        div()
                            .id("kept-open")
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .cursor_pointer()
                            .child(div().text_size(px(14.0)).font_weight(FontWeight::MEDIUM).text_color(rgb(t.text_strong)).truncate().child(a.title.clone()))
                            .child(div().text_size(px(12.0)).text_color(rgb(t.muted)).truncate().child(a.artist.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ix) = this.catalog.album_index(&open_key) {
                                    this.open_album(ix, cx);
                                } else if let Some(tracks) = this.offline_tracks(&open_key) {
                                    // The disposable library cache may be missing on first offline launch.
                                    this.start_queue(title.clone(), Some(open_key.clone()), tracks, 0, cx);
                                } else {
                                    this.say("No tracks from this album are available offline");
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(px(12.0))
                            .text_color(rgb(if a.complete { t.healthy } else if can_retry { t.red } else { t.muted }))
                            .max_w(px(360.0))
                            .truncate()
                            .child(state),
                    )
                    .when(can_retry, |d| {
                        d.child(
                            div()
                                .id("kept-retry")
                                .px(px(10.0))
                                .h(px(28.0))
                                .flex()
                                .items_center()
                                .rounded(px(14.0))
                                .border_1()
                                .border_color(rgb(t.line))
                                .text_size(px(12.0))
                                .text_color(rgb(t.text2))
                                .cursor_pointer()
                                .hover(|d| d.bg(rgb(t.raised)))
                                .child("Retry")
                                .on_click(cx.listener(move |this, _, _, cx| this.retry_offline(&rk, cx))),
                        )
                    })
                    .child(
                        div()
                            .id("kept-rm")
                            .px(px(10.0))
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .rounded(px(14.0))
                            .border_1()
                            .border_color(rgb(t.line))
                            .text_size(px(12.0))
                            .text_color(rgb(t.text2))
                            .cursor_pointer()
                            .hover(|d| d.bg(rgb(t.raised)))
                            .child("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_offline(&key, cx))),
                    )
            }).collect::<Vec<_>>()
        }))
        .track_scroll(&self.page_list_scroll)
        .px(px(PAD_X))
        .pb(px(40.0))
        .flex_1();
        let n = albums.len();
        let checking = self.offline.checking;
        let can_check = self.offline.can_scan();
        div().flex_1().min_h_0().flex().flex_col()
            .child(title("Offline", format!("{n} albums · {} on disk", fmt_bytes(total)), t)
                .when(checking || can_check, |d| d.child(
                    div()
                        .id("check-offline")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(14.0))
                        .border_1()
                        .border_color(rgb(t.line))
                        .text_size(px(12.0))
                        .text_color(rgb(t.text2))
                        .child(if checking { "Checking files…" } else { "Check files" })
                        .when(!checking, |d| d.cursor_pointer().hover(|d| d.bg(rgb(t.raised)))
                            .on_click(cx.listener(|this, _, _, cx| this.check_offline(cx))))
                )))
            .when(n == 0, |d| {
                d.child(
                    div()
                        .px(px(PAD_X))
                        .text_size(px(14.0))
                        .text_color(rgb(t.muted))
                        .child("Albums you keep offline play from this computer, even without the server. Use the download button on an album page."),
                )
            })
            .child(rows)
            .into_any_element()
    }

    pub(crate) fn genres_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let home = self.home.as_ref();
        let section = |label: &'static str, kind: &'static str, items: Vec<(String, String)>, cx: &mut Context<Self>| {
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(div().text_size(px(18.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).child(label))
                .child(div().flex().flex_wrap().gap(px(10.0)).children(items.into_iter().enumerate().map(|(i, (q, l))| {
                    div()
                        .id((kind, i))
                        .h(px(44.0))
                        .px(px(18.0))
                        .flex()
                        .items_center()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(rgb(t.border))
                        .bg(rgb(t.surface))
                        .text_size(px(14.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(t.text))
                        .cursor_pointer()
                        .hover(|d| d.bg(rgb(t.raised)))
                        .child(l.clone())
                        .on_click(cx.listener(move |this, _, _, cx| this.add_filter(LibFilter { kind, label: l.clone(), query: q.clone() }, cx)))
                })))
        };
        div()
            .id("genres")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.page_scroll)
            .flex()
            .flex_col()
            .child(title("Genres & Moods", "pick one to filter your albums".into(), t))
            .child(
                div()
                    .px(px(PAD_X))
                    .pb(px(40.0))
                    .flex()
                    .flex_col()
                    .gap(px(28.0))
                    .child(section("Genres", "Genre", home.map(|h| h.genres.clone()).unwrap_or_default(), cx))
                    .child(section("Moods", "Mood", home.map(|h| h.moods.clone()).unwrap_or_default(), cx))
                    .child(section("Decades", "Decade", home.map(|h| h.decades.clone()).unwrap_or_default(), cx)),
            )
            .into_any_element()
    }
}
