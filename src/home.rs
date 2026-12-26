//! Home from the design canvas (Main.dc.html): jump-back-in hero, radio
//! cards, stations, mood/decade chips, then the server's album hubs.

use gpui::{Context, FontWeight, div, img, linear_color_stop, linear_gradient, prelude::*, px, rgb};

use crate::{Crate, PAD_X, View, icons, plex::Album, shell::MONO, theme::{Theme, mix}};

pub(crate) fn ago(ts: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(ts);
    let s = (now - ts).max(0);
    match s {
        0..=89 => "just now".into(),
        90..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

impl Crate {
    /// The server's Library Radio station, found by name.
    pub(crate) fn library_radio(home: &crate::plex::Home) -> Option<crate::plex::HubItem> {
        home.rows.iter().filter(|r| r.kind == "station").flat_map(|r| r.items.iter()).find(|i| i.title == "Library Radio").cloned()
    }
}

/// One-line descriptions for Plex's built-in stations.
pub(crate) fn station_blurb(title: &str) -> &'static str {
    match title {
        "Library Radio" => "Your whole library, mixed",
        "Deep Cuts Radio" => "Album tracks you rarely play",
        "Time Travel Radio" => "Oldest to newest, one flow",
        "Random Album Radio" => "A whole album, then another",
        _ => "Plex station",
    }
}

impl Crate {
    /// Start a Plex station (`/library/sections/N/stations/M`) or a
    /// `query:<filter>` random mix (moods, decades) on its mix page, so what
    /// plays is listed there; it refills as it runs low.
    pub(crate) fn play_station(&mut self, key: String, title: String, cx: &mut Context<Self>) {
        let id = match key.strip_prefix("query:") {
            Some(q) => format!("mood:{q}"),
            None => format!("station:{key}"),
        };
        self.play_mix(id, title, String::new(), crate::mix::MixSource::Station(key), cx);
    }

    /// Play a playlist from the top (first 500 tracks).
    pub(crate) fn play_playlist(&mut self, key: String, title: String, cx: &mut Context<Self>) {
        self.playback.play_intent += 1;
        let intent = self.playback.play_intent;
        let ck = format!("playlist:{key}");
        let rx = crate::plex_call(move |c| async move { c.playlist_tracks(&key, 500).await });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            this.update(cx, |this, cx| match res {
                _ if this.playback.play_intent != intent => {}
                Ok(Ok(tracks)) if !tracks.is_empty() => this.start_queue(title, Some(ck), tracks, 0, cx),
                Ok(Ok(_)) => this.status = format!("{title} is empty").into(),
                Ok(Err(e)) => this.status = format!("{title}: {e:#}").into(),
                Err(_) => {}
            })
            .ok();
        })
        .detach();
    }

    fn cover(&self, thumb: &str, size: f32, round: f32, _t: &Theme) -> gpui::AnyElement {
        self.cover_or_mark(thumb, thumb, size, round)
    }

    fn pill(id: &'static str, label: &'static str, t: &Theme) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .h(px(40.0))
            .px(px(16.0))
            .flex()
            .items_center()
            .rounded(px(20.0))
            .border_1()
            .border_color(rgb(t.line))
            .text_size(px(14.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(t.text))
            .cursor_pointer()
            .hover(|d| d.bg(rgb(t.raised)))
            .child(label)
    }

    fn hero(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let home = self.home.as_ref();
        let last: Option<(Album, i64)> = home.and_then(|h| h.last_played.clone());
        // Library Radio by name (Plex's station order isn't promised).
        let station = home.and_then(Self::library_radio);
        let bg = linear_gradient(110.0, linear_color_stop(rgb(mix(t.surface, t.discovery, 0.14)), 0.0), linear_color_stop(rgb(t.surface), 0.6));
        let mut hero = div()
            .flex_1()
            .min_w_0()
            .rounded(px(14.0))
            .p(px(24.0))
            .flex()
            .gap(px(24.0))
            // Very narrow: the cover above the text.
            .when(self.ui.content_w < 440.0, |d| d.flex_col().items_start())
            .when(self.ui.content_w >= 440.0, |d| d.items_end())
            .bg(bg)
            .border_1()
            .border_color(rgb(t.border));
        match last {
            Some((album, at)) => {
                let ix = self.catalog.album_index(&album.rating_key);
                let art = if self.ui.content_w < 560.0 { 112.0 } else { 168.0 };
                hero = hero.child(div().flex_none().shadow_lg().child(self.cover(&album.thumb, art, 6.0, t))).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .font_family(MONO)
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(11.0))
                                .text_color(rgb(t.text2))
                                .truncate()
                                .child(format!("JUMP BACK IN · PLAYED {}", ago(at).to_uppercase())),
                        )
                        .child(div().text_size(px(34.0)).font_weight(FontWeight::BOLD).text_color(rgb(t.text_strong)).truncate().child(album.title.clone()))
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .text_size(px(15.0))
                                .text_color(rgb(t.text2))
                                .when(!album.artist.is_empty(), |d| d.child(Self::album_artist_link("hero-ar", &album, cx)))
                                .when(!album.year.is_empty(), |d| d.child(div().flex_none().whitespace_nowrap().child(if album.artist.is_empty() { album.year.clone() } else { format!("\u{a0}·\u{a0}{}", album.year) }))),
                        )
                        .child(
                            div()
                                .mt(px(8.0))
                                .flex()
                                .flex_wrap()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .id("hero-play")
                                        .h(px(40.0))
                                        .px(px(20.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .rounded(px(20.0))
                                        .bg(rgb(t.accent))
                                        .text_color(rgb(t.base))
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        // Only playable once the album is in the loaded library.
                                        .when(ix.is_some(), |d| d.cursor_pointer().hover(|d| d.opacity(0.9)))
                                        .when(ix.is_none(), |d| d.opacity(0.5))
                                        .child(icons::icon("play", 16.0, t.base))
                                        .child("Play")
                                        .when_some(ix, |d, ix| d.on_click(cx.listener(move |this, _, _, cx| this.play_album(ix, cx)))),
                                )
                                .when_some(ix, |d, ix| {
                                    d.child(Self::pill("hero-open", "Open album", t).on_click(cx.listener(move |this, _, _, cx| this.open_album(ix, cx))))
                                })
                                .child({
                                    let al = album.clone();
                                    Self::pill("hero-sonic", "Sonically similar", t)
                                        .on_click(cx.listener(move |this, _, _, cx| this.open_album_sonic_mix(al.clone(), cx)))
                                })
                                .when_some(station.clone(), |d, s| {
                                    d.child(Self::pill("hero-radio", "Library radio", t).on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_station(s.key.clone(), s.title.clone(), cx)
                                    })))
                                }),
                        ),
                );
            }
            None => {
                hero = hero.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(div().font_family(MONO).text_size(px(11.0)).text_color(rgb(t.text2)).child("WELCOME"))
                        .child(div().text_size(px(34.0)).font_weight(FontWeight::BOLD).text_color(rgb(t.text_strong)).child("Your library")),
                );
            }
        }
        hero.into_any_element()
    }

    fn side_card(
        id: &'static str,
        title: &'static str,
        blurb: String,
        ic: &'static str,
        color: u32,
        t: &Theme,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .flex_1()
            .min_w_0()
            .rounded(px(14.0))
            .p(px(18.0))
            .bg(rgb(t.raised))
            .border_1()
            .border_color(rgb(t.border))
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().min_w_0().text_size(px(16.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).truncate().child(title))
                    .child(div().flex_none().child(icons::icon(ic, 20.0, color))),
            )
            .child(div().text_size(px(13.0)).text_color(rgb(t.muted)).child(blurb))
    }

    /// Recently played artists for "Mixes for you" (key, name), up to three.
    pub(crate) fn mix_artists(home: &crate::plex::Home) -> Vec<(String, String)> {
        home.rows
            .iter()
            .filter(|r| r.kind == "artist" && r.id.starts_with("music.recent.played"))
            .flat_map(|r| r.items.iter())
            .take(3)
            .map(|i| (i.rating_key.clone(), i.title.clone()))
            .collect()
    }

    /// "Mixes for you" (canvas): artist mixes for recently played artists
    /// (Plex artist radio) and mood mixes (random tracks from library moods),
    /// each a 2x2 cover collage.
    fn mixes_section(&self, home: &crate::plex::Home, cols: usize, card_w: f32, t: &Theme, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        enum Mix {
            Artist(String, String),
            Mood(String, String, String, Vec<(String, String)>),
        }
        let mut mixes: Vec<Mix> = Self::mix_artists(home).into_iter().map(|(k, n)| Mix::Artist(k, n)).collect();
        // A mood mix shows once albums with those moods are confirmed (its covers).
        mixes.extend(home.mixes.iter().filter(|m| !m.3.is_empty()).map(|(a, b, c, d)| Mix::Mood(a.clone(), b.clone(), c.clone(), d.clone())));
        if mixes.is_empty() {
            return None;
        }
        let half = ((card_w - 2.0) / 2.0).floor();
        let cards: Vec<_> = mixes
            .into_iter()
            .take(cols)
            .enumerate()
            .map(|(i, m)| {
                let (title, desc, covers): (String, String, Vec<(String, String)>) = match &m {
                    Mix::Artist(key, name) => {
                        let mut covers: Vec<(String, String)> =
                            self.catalog.artist_albums(key).take(4).map(|(_, a)| (a.thumb.clone(), a.rating_key.clone())).collect();
                        // Fill with the sonically similar artists' covers, then marks.
                        if let Some(Some(sim)) = self.sonic_artists.get(key) {
                            for s in sim {
                                if covers.len() >= 4 {
                                    break;
                                }
                                if let Some((_, a)) = self.catalog.artist_albums(&s.0).next() {
                                    covers.push((a.thumb.clone(), a.rating_key.clone()));
                                }
                            }
                        }
                        let with = match self.sonic_artists.get(key) {
                            Some(Some(sim)) if !sim.is_empty() => format!("With {}", sim.iter().take(2).map(|s| s.1.clone()).collect::<Vec<_>>().join(", ")),
                            _ => "Artist radio from your library".into(),
                        };
                        (format!("{name} Mix"), with, covers)
                    }
                    Mix::Mood(title, desc, _, covers) => (title.clone(), desc.clone(), covers.clone()),
                };
                let desc_c = desc.clone();
                let mut covers = covers;
                while covers.len() < 4 {
                    covers.push((String::new(), format!("{title}-{}", covers.len())));
                }
                let grid = div()
                    .w(px(card_w))
                    .h(px(card_w))
                    .flex()
                    .flex_wrap()
                    .gap(px(2.0))
                    .rounded(px(8.0))
                    .overflow_hidden()
                    .children(covers.iter().map(|(th, k)| {
                        self.request_thumb(th);
                        self.cover_or_mark(th, k, half, 0.0)
                    }));
                div()
                    .id(("mix", i))
                    .w(px(card_w))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .cursor_pointer()
                    .child(grid)
                    .child(div().text_size(px(14.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).truncate().child(title.clone()))
                    .child(div().text_size(px(12.0)).text_color(rgb(t.muted)).truncate().child(desc.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| match &m {
                        Mix::Artist(key, _) => {
                            this.open_mix(format!("artist:{key}"), title.clone(), desc_c.clone(), crate::mix::MixSource::Radio(key.clone()), cx)
                        }
                        Mix::Mood(_, _, q, _) => {
                            this.open_mix(format!("mood:{q}"), title.clone(), desc_c.clone(), crate::mix::MixSource::Station(format!("query:{q}")), cx)
                        }
                    }))
            })
            .collect();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(Self::section_head("Mixes for you", None, t))
                .child(div().flex().gap(px(20.0)).children(cards))
                .into_any_element(),
        )
    }

    fn section_head(title: &str, link: Option<gpui::AnyElement>, t: &Theme) -> gpui::Div {
        div()
            .flex()
            .items_baseline()
            .justify_between()
            .child(div().text_size(px(20.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).child(title.to_string()))
            .children(link)
    }

    fn chip(id: (&'static str, usize), label: String, mono: bool, t: &Theme) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .h(px(30.0))
            .px(px(if mono { 10.0 } else { 12.0 }))
            .flex()
            .items_center()
            .rounded(px(if mono { 6.0 } else { 15.0 }))
            .border_1()
            .border_color(rgb(t.line))
            .text_color(rgb(t.text))
            .when(mono, |d| d.font_family(MONO).text_size(px(12.0)))
            .when(!mono, |d| d.text_size(px(13.0)))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .hover(|d| d.bg(rgb(t.raised)))
            .child(label)
    }

    pub(crate) fn home_view(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let col = div()
            .id("home")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.page_scroll)
            .px(px(PAD_X))
            .pt(px(4.0))
            .pb(px(48.0))
            .flex()
            .flex_col()
            .gap(px(36.0));
        let Some(home) = self.home.as_ref() else {
            let Some(err) = self.refresh.error.clone() else {
                return col.child(div().text_color(rgb(t.muted)).child("Loading…")).into_any_element();
            };
            // Couldn't reach the server: say so, keep retrying, offer Retry now.
            return col
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(div().text_size(px(20.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text_strong)).child("Couldn't load Home"))
                        .child(div().text_size(px(13.0)).text_color(rgb(t.text2)).child(if err.contains("Connect") || err.contains("timed out") || err.contains("dns error") {
                            "Can't reach your Plex server. Albums you keep offline still play: see Offline.".to_string()
                        } else {
                            err
                        }))
                        .child(div().text_size(px(13.0)).text_color(rgb(t.muted)).child(if self.refresh.loading { "Trying again…" } else { "Crate keeps trying in the background." }))
                        .child(
                            div()
                                .id("home-retry")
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
                                .on_click(cx.listener(|this, _, _, cx| this.load_home(cx))),
                        ),
                )
                .into_any_element();
        };

        // Hero + the two radio cards.
        let library_radio = Self::library_radio(home);
        let wide = self.ui.content_w >= 900.0;
        let right = div()
            .flex()
            .gap(px(16.0))
            .when(wide, |d| d.w(px(320.0)).flex_none().flex_col())
            .child({
                let c = Self::side_card(
                    "card-radio",
                    "Library Radio",
                    if library_radio.is_some() { "Your whole library, mixed by Plex".into() } else { "Not offered by this server".into() },
                    "stations",
                    t.accent,
                    t,
                );
                match library_radio {
                    Some(s) => c.cursor_pointer().hover(|d| d.border_color(rgb(t.line))).on_click(cx.listener(move |this, _, _, cx| this.play_station(s.key.clone(), s.title.clone(), cx))),
                    None => c.opacity(0.6),
                }
            })
            .child(
                Self::side_card(
                    "card-sonic",
                    "Sonic Adventure",
                    "Pick two tracks. Crate walks the sonic path between them.".into(),
                    "sonic",
                    t.discovery,
                    t,
                )
                .cursor_pointer()
                .hover(|d| d.border_color(rgb(t.line)))
                .on_click(cx.listener(|this, _, _, cx| this.open_sonic(cx))),
            );
        let top = div().flex().when(!wide, |d| d.flex_col()).gap(px(16.0)).child(self.hero(t, cx)).child(right);

        // Stations.
        let stations: Vec<_> = home
            .rows
            .iter()
            .filter(|r| r.kind == "station")
            .flat_map(|r| r.items.iter())
            .take(4)
            .enumerate()
            .map(|(i, s)| {
                let (key, title) = (s.key.clone(), s.title.clone());
                div()
                    .id(("station", i))
                    .flex_1()
                    .min_w_0()
                    .h(px(76.0))
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border))
                    .bg(rgb(t.surface))
                    .cursor_pointer()
                    .hover(|d| d.bg(rgb(t.raised)))
                    .child(img(self.mark(crate::art::station_motif(&s.title))).size(px(44.0)).flex_none().rounded(px(22.0)))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(div().text_size(px(14.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(t.text)).truncate().child(s.title.clone()))
                            .child(div().text_size(px(12.0)).text_color(rgb(t.muted)).truncate().child(station_blurb(&s.title))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.play_station(key.clone(), title.clone(), cx)))
            })
            .collect();
        let label = |s: &'static str| {
            div().font_family(MONO).font_weight(FontWeight::MEDIUM).text_size(px(11.0)).text_color(rgb(t.muted)).mr(px(4.0)).child(s)
        };
        // Under "Stations", the chips start radio, as on the Stations page.
        let moods: Vec<_> = home
            .featured_moods
            .iter()
            .enumerate()
            .map(|(i, (f, l))| {
                let (q, title) = (format!("query:{f}"), format!("{l} radio"));
                Self::chip(("mood", i), l.clone(), false, t).on_click(cx.listener(move |this, _, _, cx| this.play_station(q.clone(), title.clone(), cx)))
            })
            .collect();
        let decades: Vec<_> = home
            .decades
            .iter()
            .enumerate()
            .map(|(i, (f, l))| {
                let (q, title) = (format!("query:{}", f.replace("decade=", "album.decade=")), format!("{l} radio"));
                Self::chip(("decade", i), l.clone(), true, t).on_click(cx.listener(move |this, _, _, cx| this.play_station(q.clone(), title.clone(), cx)))
            })
            .collect();
        let more_moods = div()
            .id("more-moods")
            .text_size(px(12.0))
            .text_color(rgb(t.text2))
            .cursor_pointer()
            .hover(|d| d.text_color(rgb(t.text_strong)))
            .child(format!("All {} moods", home.radio_moods.len()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.go(View::Soon("stations"));
                cx.notify();
            }));
        let all_stations = div()
            .id("all-stations")
            .text_size(px(13.0))
            .text_color(rgb(t.text2))
            .cursor_pointer()
            .hover(|d| d.text_color(rgb(t.text_strong)))
            .child("All stations")
            .on_click(cx.listener(|this, _, _, cx| {
                this.go(View::Soon("stations"));
                cx.notify();
            }))
            .into_any_element();
        let stations_section = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(Self::section_head("Stations", Some(all_stations), t))
            .child({
                let per_row = match self.ui.content_w {
                    w if w < 440.0 => 1,
                    w if w < 760.0 => 2,
                    _ => 4,
                };
                let mut rows = div().flex().flex_col().gap(px(12.0));
                // A short last row keeps the columns of the rows above it; a single row fills.
                let wraps = stations.len() > per_row;
                let mut it = stations.into_iter().peekable();
                while it.peek().is_some() {
                    let row: Vec<_> = it.by_ref().take(per_row).collect();
                    let pad = if wraps { per_row - row.len() } else { 0 };
                    rows = rows.child(
                        div().flex().gap(px(12.0)).children(row).children((0..pad).map(|_| div().flex_1().min_w_0())),
                    );
                }
                rows
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .when(!home.featured_moods.is_empty(), |d| d.child(label("MOOD RADIO")).children(moods).child(more_moods).child(div().w(px(16.0))))
                    .when(!home.decades.is_empty(), |d| d.child(label("DECADE RADIO")).children(decades)),
            );

        // The server's album/artist hubs, one row each, as many cards as fit.
        let cols = self.home_cols();
        let card_w = self.home_card_w(cols);
        let mut col = col.when(self.plex.has_plex(), |d|d.child(top).child(stations_section));
        if let Some(lib) = &self.plex.sources {
            let errors = lib.status.read().unwrap();
            let warnings = lib.warnings.read().unwrap();
            let expired = lib.expired_session();
            if home.rows.is_empty() || !errors.is_empty() || !warnings.is_empty() || expired.is_some() {
                let msg = expired.or_else(|| errors.first().or_else(|| warnings.first()).cloned()).unwrap_or_else(|| if self.catalog.library_fetching {
                    "Scanning music sources…".into()
                } else { "No albums yet. Add music or refresh your library.".into() });
                col = col.child(div().flex().gap(px(12.0)).items_center().child(div().text_color(rgb(t.text2)).child(msg))
                    .child(Self::chip(("rescan",0), "Refresh library".into(), false,t).on_click(cx.listener(|this,_,_,cx|{this.reload_library();cx.notify();}))));
            }
        }
        if let Some(mixes) = self.mixes_section(home, cols, card_w, t, cx) {
            col = col.child(mixes);
        }
        for (ri, row) in home.rows.iter().enumerate().filter(|(_, r)| r.kind != "station") {
            let artist = row.kind == "artist";
            let cards: Vec<_> = row
                .items
                .iter()
                .take(cols)
                .enumerate()
                .map(|(ci, it)| {
                    let (kind, key, title) = (row.kind.clone(), it.rating_key.clone(), it.title.clone());
                    div()
                        .id(("hub", ri * 100 + ci))
                        .w(px(card_w))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .child(self.cover(&it.thumb, card_w, if artist { card_w / 2.0 } else { 8.0 }, t))
                        .child(
                            div()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_strong))
                                .truncate()
                                .when(artist, |d| d.flex().justify_center())
                                .child(it.title.clone()),
                        )
                        .when(!it.subtitle.is_empty() || !it.format.is_empty(), |d| {
                            d.child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .text_size(px(12.0))
                                    .text_color(rgb(t.muted))
                                    .child(div().min_w_0().truncate().child(it.subtitle.clone()))
                                    .when(!it.format.is_empty(), |d| {
                                        d.child(div().flex_none().font_family(crate::shell::MONO).text_size(px(11.0)).child(it.format.clone()))
                                    }),
                            )
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.open_hub_item(&kind, &key, &title, cx)))
                })
                .collect();
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(Self::section_head(&row.title, None, t))
                    .child(div().flex().gap(px(20.0)).children(cards)),
            );
        }
        col.into_any_element()
    }

    /// Home grids: six columns at the canvas width, fewer when narrow.
    fn home_cols(&self) -> usize {
        let w = self.ui.content_w;
        ((w + 20.0) / (150.0 + 20.0)).floor().clamp(2.0, 6.0) as usize
    }

    fn home_card_w(&self, cols: usize) -> f32 {
        ((self.ui.content_w - 20.0 * (cols as f32 - 1.0)) / cols as f32).floor()
    }
}
