//! Crate music player. The GPUI shell connects playback, catalog and UI state.
//!
//! Sign-in: Crate keeps its Plex account in ~/.config/crate/account.toml (0600)
//! and shows a sign-in screen when there's none. Flags: --sign-out,
//! --import-env (save PLEX_URL/PLEX_TOKEN/PLEX_SECTION from the environment).
//! Env (overrides the stored account):
//!   PLEX_URL, PLEX_TOKEN, PLEX_SECTION
//!   CRATE_ITEMS   (defaults to the library size, cycles albums to fill)
//!   CRATE_BENCH   (set: auto-scroll, print frame stats, quit)

mod covers;
mod diagnostics;
mod services;
mod providers;
mod startup;
mod state;

use diagnostics::startup_mark;
use services::{PLEX, REMOTE, plex_call, section};

mod account;
mod audio_controls;
mod catalog;
mod navigation;
mod playback;
mod reporting;

use catalog::Catalog;
use navigation::View;
use playback::Now;
use reporting::{PendingRating, RatingResult, flush_writes};
mod album;
mod art;
mod keys;
mod artist;
mod home;
mod home_data;
mod search;
mod icons;
mod instance;
mod library;
mod mix;
mod pins;
mod resume;
mod pages;
mod playlist_add;
mod playlist_view;
mod viz;
mod autoeq;
mod palette;
mod queue;
mod queue_view;
mod mpris;
mod now_playing;
mod offline;
mod tile;
mod player_bar;
mod settings;
mod setup;
mod shell;
mod sonic;
mod stations;
mod plex;
mod theme;

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    App, Context, Entity, Image, SharedString,
    Window, div, prelude::*, px, rgb, uniform_list,
    UniformListScrollHandle,
};
use gpui_component::input::InputState;
use tokio::sync::mpsc;

use crate_audio::audio::{Item, Source};
use mpris::{Transport, Update as MprisUpdate};
use plex::{Album, ArtJob, ArtistRequest, Track, TracksRequest};

gpui::actions!(crate_app, [PlayPause, NextTrack, PrevTrack, SeekForward, SeekBack, Back, FocusSearch, ToggleNowPlaying, PaletteRadio, Rate1, Rate2, Rate3, Rate4, Rate5, GoHome, GoStations, ShowLyrics, ShowQueue, VolumeUp, VolumeDown, CursorNext, CursorPrev, ActivateCursor, MarkCursor, RadioFromSelection]);

use theme::Theme;

pub(crate) const SIDEBAR_W: f32 = 240.0;
/// The play icon in a track row (the playing marker and the hover button).
pub(crate) const ROW_PLAY_ICON: f32 = 15.4;
pub(crate) const PAD_X: f32 = 36.0;

struct Crate {
    playback: state::PlaybackState,
    ui: state::UiState,
    diagnostics: diagnostics::Diagnostics,
    theme: Theme,
    theme_gen: String,
    /// Crate's palette (default) or the active Omarchy theme.
    theme_mode: theme::Mode,
    /// Generated station marks and cover placeholders for the current theme.
    marks: std::cell::RefCell<art::Marks>,
    catalog: Catalog,
    status: SharedString,
    /// The status last shown as a toast, and until when it stays up.
    status_seen: SharedString,
    status_until: Option<Instant>,
    /// Loudness leveling setting, and Plex's loudness analysis by track key.
    leveling: theme::Leveling,
    gains: HashMap<String, plex::Gain>,
    /// Ten-band EQ: preset, the custom curve, and one slider per band.
    eq_preset: theme::EqPreset,
    eq_custom: [f32; 10],
    eq_sliders: Vec<Entity<gpui_component::slider::SliderState>>,
    settings_scroll: gpui::ScrollHandle,
    /// Debounces saving the EQ while a slider moves (keyboard steps send no release).
    eq_save_gen: u64,
    /// The "name your new playlist" bar, while open.
    naming: Option<playlist_add::Naming>,
    /// A playlist create/add is in flight (one at a time).
    playlist_busy: bool,
    playlist_scroll: UniformListScrollHandle,
    mix_scroll: gpui::ListState,
    /// The AutoEQ profile in use (headphone, gains), the open picker, and
    /// the fetched index.
    eq_autoeq: Option<(String, [f32; 10])>,
    autoeq_picker: Option<autoeq::Picker>,
    autoeq_index: Option<Arc<Vec<autoeq::Entry>>>,
    autoeq_pick_gen: u64,
    /// Track bar visualizer (style, colors, live-view state, drag).
    viz: std::rc::Rc<std::cell::RefCell<viz::Viz>>,
    /// The layer that draws the live visualizer over the (cached) app.
    pub(crate) viz_layer: Option<Entity<viz::VizLayer>>,
    /// Bumped per playlist page load; stale replies are dropped.
    playlist_load_gen: u64,
    /// (playlist key, error) when its page failed to load.
    playlist_error: Option<(String, String)>,
    /// Playlist item ids being removed: kept off any page load meanwhile.
    /// Playlist edits (removes, moves) waiting to go to Plex, sent one at a
    /// time in order: each is relative to the order the one before left.
    playlist_ops: std::collections::VecDeque<crate::playlist_view::PlJob>,
    /// The playlist whose edit is on its way to Plex now.
    playlist_op_running: Option<String>,
    /// Auto-scroll speed (px per tick) while dragging a row near the list's edge.
    playlist_edge: f32,
    playlist_edge_ticking: bool,
    /// A playlist's Delete clicked once (key, when): a second click deletes.
    playlist_delete_armed: Option<(String, Instant)>,
    art: covers::Covers,
    art_tx: mpsc::UnboundedSender<ArtJob>,
    scroll: UniformListScrollHandle,
    search: Entity<InputState>,
    cols: usize,
    tracks_tx: mpsc::UnboundedSender<TracksRequest>,
    plex: plex::Client,
    autoplay: Option<usize>,
    view: View,
    // The current page may be unmounted temporarily behind Now Playing.
    page_scroll: gpui::ScrollHandle,
    page_list_scroll: UniformListScrollHandle,
    results: search::Search,
    home: Option<plex::Home>,
    navigation: navigation::History,
    artist_tx: mpsc::UnboundedSender<ArtistRequest>,
    mpris: tokio::sync::mpsc::UnboundedSender<MprisUpdate>,
    /// Track rating key -> details (levels for the seek bar, lyrics, file...).
    /// None while loading.
    track_detail: HashMap<String, Option<plex::TrackDetail>>,
    /// Sidebar pins, in order (pins.json).
    pub(crate) pins: Vec<pins::Pin>,
    /// pins.json entries this build can't read, saved back as they were.
    pub(crate) pins_unknown: Vec<serde_json::Value>,
    /// pins.json exists but couldn't be read or moved aside: never overwrite it.
    pub(crate) pins_locked: bool,
    queue_scroll: UniformListScrollHandle,
    /// Pages whose data failed to load (History, Tracks), with the error.
    pub(crate) page_error: HashMap<&'static str, String>,
    /// Until when the server counts as unreachable (after a connect or
    /// timeout failure): kept albums skip the request meanwhile.
    server_down_until: Option<Instant>,
    refresh: home_data::Refresh,
    /// Tracks whose detail fetch failed (until they're fetched again).
    detail_failed: std::collections::HashSet<String>,
    /// Mix pages by id ("artist:<key>", "mood:<query>", "builder:<key>", "sonic:<album key>",
    /// "radio:<seed key>", "station:<station key>"; see MixSource::from_id).
    mixes: HashMap<String, mix::MixPage>,
    /// A mix page to play from the top once its batch is in, with the
    /// play_intent it was asked for under (radio and station buttons).
    mix_autoplay: Option<(String, u64)>,
    /// Track and album ratings confirmed by Plex this session: they
    /// win over everything else.
    ratings: HashMap<String, Option<f32>>,
    pending_ratings: HashMap<String, PendingRating>,
    rating_tx: mpsc::UnboundedSender<RatingResult>,
    /// Ratings fetched for lists that don't carry them (History): below
    /// track and album details, which may be fresher.
    fetched_ratings: HashMap<String, Option<f32>>,
    /// Theme previews for Settings, read once when it opens.
    theme_previews: Option<(Theme, Theme)>,
    lib_filters: Vec<library::LibFilter>,
    lib_sort: library::LibSort,
    lib_gen: u64,
    card_w: f32,
    /// Albums as a list instead of the grid; multi-selected album keys.
    lib_list: bool,
    /// Server sonic analysis progress, for the Stations page.
    sonic_progress: Option<u32>,
    audio_info: Option<settings::AudioInfo>,
    audio_info_error: Option<String>,
    /// Albums whose last track-list load failed (rating key -> error),
    /// shown on their page with Retry.
    pub(crate) album_error: HashMap<String, String>,
    prompt_copied: bool,
    /// Albums kept offline, and the download in progress.
    offline: offline::Offline,
    /// Sonic analysis results: similar albums / artists per key (None while loading).
    sonic_albums: HashMap<String, Option<Vec<Album>>>,
    /// Card formats of other editions shown on album pages, by album key.
    edition_formats: HashMap<String, (u32, String)>,
    /// Guest DJ (canvas): slips a sonically nearby track in after each one.
    guest_dj: bool,
    /// (queue, track key) the Guest DJ added (badged in that queue), and the
    /// (queue, track key) it has picked after: one pick per track per queue,
    /// however often the track comes round (Prev, repeat, toggling).
    dj_keys: std::collections::HashSet<(u64, String)>,
    dj_done: std::collections::HashSet<(u64, String)>,
    /// Picks that failed while their track played: retryable once playback
    /// moves to another track (not every poll), with the (queue, index) seen last.
    dj_retry: Vec<(u64, String)>,
    dj_seen: Option<(u64, usize)>,
    /// Appears on, by artist key: album keys (fetched after the artist page shows).
    appears_on: HashMap<String, Vec<String>>,
    sonic_artists: HashMap<String, Option<Vec<sonic::ArtistRef>>>,
    sonic: sonic::SonicState,
    /// Artist key -> (singles & EPs, live) album keys; and the open tab.
    artist_kinds: HashMap<String, Option<sonic::AlbumKinds>>,
    /// The discography tab picked per artist (kept across history).
    artist_tabs: HashMap<String, usize>,
    sonic_search: Entity<InputState>,
    history: Option<Vec<plex::HistoryItem>>,
    top_tracks: Option<Vec<(Track, u64)>>,
    artist_failed: bool,
    artist_generation: u64,
    artist_scroll: UniformListScrollHandle,
    /// Album rating key -> details (None while loading).
    album_detail: HashMap<String, Option<plex::AlbumDetail>>,
    focus: gpui::FocusHandle,
    /// Closes out the playing track's report when the app quits.
    _on_quit: Option<gpui::Subscription>,
}

impl Crate {
    fn new(window: &mut Window, cx: &mut Context<Self>, services: services::Services) -> Self {
        let services::Services { channels, plex, mut transport_rx, mpris } = services;
        let plex::Channels { art_tx, art_rx, albums_rx, tracks_tx, search_tx, artist_tx, library_tx } = channels;
        // One receiver preserves the order in which Plex answered rapid clicks.
        let (rating_tx, mut rating_rx) = mpsc::unbounded_channel::<RatingResult>();
        cx.spawn(async move |this, cx| {
            while let Some(result) = rating_rx.recv().await {
                if this.update(cx, |this, cx| this.finish_rating(result, cx)).is_err() {
                    break;
                }
            }
        }).detach();
        // MPRIS commands arrive from the mpris thread.
        cx.spawn(async move |this, cx| {
            while let Some(t) = transport_rx.recv().await {
                if this.update(cx, |this, cx| this.transport(t, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let on_quit = cx.on_app_quit(|this: &mut Self, _cx| {
            this.save_resume();
            this.report_stop();
            flush_writes(Duration::from_millis(1500));
            async {}
        });
        // Closing the window drops this entity before app-quit hooks run, so
        // close out the report here, while it still exists.
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            instance::cleanup();
            weak.update(cx, |this, _| {
                this.save_resume();
                this.report_stop();
            })
            .ok();
            flush_writes(Duration::from_millis(1500));
            true
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let theme_mode = theme::saved_mode();
        let (theme, theme_gen) = Theme::load(theme_mode);
        apply_component_theme(&theme, Some(window), cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search, play, or run a command"));
        let sonic_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search for a track to start or end at"));
        let (eq_preset, eq_custom) = theme::saved_eq();
        let saved_autoeq = theme::saved_autoeq();
        // AutoEQ saved without its profile: fall back to off.
        let eq_preset = if eq_preset == theme::EqPreset::AutoEq && saved_autoeq.is_none() { theme::EqPreset::Off } else { eq_preset };
        let shown = match eq_preset {
            theme::EqPreset::AutoEq => saved_autoeq.as_ref().map(|a| a.1).unwrap_or(eq_custom),
            p => p.curve().unwrap_or(eq_custom),
        };
        let eq_sliders: Vec<_> = (0..10)
            .map(|i| cx.new(|_| gpui_component::slider::SliderState::new().min(-12.0).max(12.0).step(0.5).default_value(shown[i])))
            .collect();
        for (i, s) in eq_sliders.iter().enumerate() {
            cx.subscribe(s, move |this, _, ev: &gpui_component::slider::SliderEvent, cx| {
                use gpui_component::slider::SliderEvent;
                // Heard while dragging; saved when let go.
                let (v, save) = match ev {
                    SliderEvent::Change(v) => (v, false),
                    SliderEvent::Release(v) => (v, true),
                };
                this.set_eq_band(i, v.start(), save, cx);
            })
            .detach();
        }
        cx.subscribe(&sonic_search, |this, input, ev: &gpui_component::input::InputEvent, cx| {
            if let gpui_component::input::InputEvent::Change = ev {
                let q = input.read(cx).value().to_string();
                this.on_sonic_search(q, cx);
            }
        })
        .detach();
        Self::start_viz_ticker(cx);
        cx.subscribe(&search, |this, input, ev: &gpui_component::input::InputEvent, cx| {
            use gpui_component::input::InputEvent;
            if let InputEvent::Change = ev {
                let q = input.read(cx).value().to_string();
                this.ui.pal_sel = 0;
                this.on_search_change(q, cx);
            }
        })
        .detach();

        Self::receive_library(cx, albums_rx, art_rx);

        // Theme hot reload: Omarchy bumps theme.generation on every switch.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let gen_now = theme::generation();
                let ok = this
                    .update(cx, |this, cx| {
                        if gen_now != this.theme_gen {
                            this.theme_gen = gen_now.clone();
                            // Crate's own palette doesn't follow Omarchy switches.
                            if this.theme_mode == theme::Mode::Crate {
                                return;
                            }
                            let (t, g) = Theme::load(theme::Mode::Omarchy);
                            this.marks.borrow_mut().clear();
                            eprintln!("[crate] theme changed -> accent {:06x}", t.accent);
                            apply_component_theme(&t, None, cx);
                            this.theme = t;
                            this.theme_gen = g;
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

        let total = std::env::var("CRATE_ITEMS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0); // 0 = the real library size
        Self {
            playback: state::PlaybackState::new(),
            ui: state::UiState::new(),
            diagnostics: diagnostics::Diagnostics::new(),
            theme,
            theme_gen,
            theme_mode,
            marks: std::cell::RefCell::new(art::Marks::default()),
            catalog: Catalog::new(total, library_tx),
            status: "Loading library…".into(),
            status_seen: "Loading library…".into(),
            status_until: None,
            leveling: theme::saved_leveling(),
            gains: HashMap::new(),
            naming: None,
            playlist_busy: false,
            playlist_scroll: UniformListScrollHandle::new(),
            // GPUI clamps wheel deltas to measured content. Measure nearby
            // rows on each side for fast scrolling, including after resize.
            mix_scroll: gpui::ListState::new(0, gpui::ListAlignment::Top, px(520.0)),
            viz: std::rc::Rc::new(std::cell::RefCell::new(viz::Viz::load())),
            viz_layer: None,
            eq_autoeq: saved_autoeq,
            autoeq_picker: None,
            autoeq_index: None,
            autoeq_pick_gen: 0,
            playlist_load_gen: 0,
            playlist_error: None,
            playlist_ops: Default::default(),
            playlist_op_running: None,
            playlist_edge: 0.0,
            playlist_edge_ticking: false,
            playlist_delete_armed: None,
            eq_preset,
            eq_custom,
            eq_sliders,
            eq_save_gen: 0,
            settings_scroll: {
                let h = gpui::ScrollHandle::new();
                // Test hook: open Settings scrolled to the bottom.
                if std::env::var_os("CRATE_SETTINGS_BOTTOM").is_some() {
                    h.scroll_to_bottom();
                }
                h
            },
            art: covers::Covers::default(),
            art_tx,
            scroll: UniformListScrollHandle::new(),
            search,
            cols: 6,
            tracks_tx,
            plex,
            autoplay: std::env::var("CRATE_AUTOPLAY").ok().and_then(|v| v.parse().ok()),
            view: View::Home,
            navigation: navigation::History::default(),
            track_detail: HashMap::new(),
            pins: Vec::new(),
            pins_unknown: Vec::new(),
            pins_locked: false,
            queue_scroll: UniformListScrollHandle::new(),
            page_error: HashMap::new(),
            server_down_until: None,
            refresh: home_data::Refresh::default(),
            detail_failed: Default::default(),
            mixes: HashMap::new(),
            mix_autoplay: None,
            ratings: HashMap::new(),
            pending_ratings: HashMap::new(),
            rating_tx,
            fetched_ratings: HashMap::new(),
            theme_previews: None,
            lib_filters: Vec::new(),
            lib_sort: library::LibSort::Added,
            lib_gen: 0,
            card_w: 140.0,
            lib_list: false,
            sonic_progress: None,
            audio_info: None,
            audio_info_error: None,
            album_error: HashMap::new(),
            prompt_copied: false,
            // Albums left half-downloaded last time pick up where they stopped.
            offline: offline::Offline::new(),
            sonic_albums: HashMap::new(),
            edition_formats: HashMap::new(),
            appears_on: HashMap::new(),
            guest_dj: std::env::var_os("CRATE_GUEST_DJ").is_some(),
            dj_keys: std::collections::HashSet::new(),
            dj_done: std::collections::HashSet::new(),
            dj_retry: Vec::new(),
            dj_seen: None,
            sonic_artists: HashMap::new(),
            sonic: sonic::SonicState::default(),
            artist_kinds: HashMap::new(),
            artist_tabs: HashMap::new(),
            sonic_search,
            history: None,
            top_tracks: None,
            artist_failed: false,
            artist_generation: 0,
            artist_scroll: UniformListScrollHandle::new(),
            album_detail: HashMap::new(),
            page_scroll: gpui::ScrollHandle::new(),
            page_list_scroll: UniformListScrollHandle::new(),
            results: search::Search::new(search_tx),
            home: None,
            artist_tx,
            mpris,
            focus,
            _on_quit: Some(on_quit),
        }
    }

    /// The playing row's marker in a track list's number column: the play
    /// icon, centred where the row's hover play button sits (that button is
    /// 30 px wide starting 6 px left of the column), so the two line up.
    pub(crate) fn now_marker(color: u32) -> gpui::Div {
        div().w(px(18.0)).flex().justify_center().child(crate::icons::icon("play", ROW_PLAY_ICON, color))
    }

    /// The artist page a track's artist name opens: the track's own artist
    /// when the library has them (compilations, soundtracks), else the
    /// album's. `(key, name)`; None when that artist isn't in the library.
    pub(crate) fn track_artist(&self, tr: &Track) -> Option<(String, String)> {
        let album_artist = || {
            self.catalog.albums
                .iter()
                .find(|a| a.rating_key == tr.album_key && !a.artist_key.is_empty())
                .map(|a| (a.artist_key.clone(), a.artist.clone()))
        };
        if tr.artist.is_empty() || tr.artist == tr.album_artist || tr.album_artist.is_empty() {
            return album_artist();
        }
        // Not the album's artist and not in the library: no page to open
        // (falling back to the album's would link "Foo" to Various Artists).
        self.catalog.albums
            .iter()
            .find(|a| a.artist == tr.artist && !a.artist_key.is_empty())
            .map(|a| (a.artist_key.clone(), tr.artist.clone()))
    }

    /// Open an artist from a name in a list; leaves Now Playing, as search does.
    pub(crate) fn open_artist_link(&mut self, key: String, name: String, cx: &mut Context<Self>) {
        self.ui.now_playing = false;
        // The link keeps its press from the root, which would otherwise
        // take focus back from a text box the new page no longer shows.
        self.ui.refocus = true;
        if matches!(&self.view, View::Artist { key: k, .. } if *k == key) {
            cx.notify();
            return;
        }
        self.open_artist(key, name, cx);
    }

    /// Open an album by key from a name in a list.
    pub(crate) fn open_album_key(&mut self, album_key: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.catalog.albums.iter().position(|a| a.rating_key == album_key) else { return };
        self.ui.now_playing = false;
        self.ui.refocus = true;
        if matches!(&self.view, View::Album { ix: cur, .. } if *cur == ix) {
            cx.notify();
            return;
        }
        self.open_album(ix, cx);
    }

    /// A name inside a clickable row that opens a page: underlined on hover,
    /// and its clicks and presses stay here, so the row neither plays nor
    /// arms a drag. Plain text when `on` is None. Takes the parent's text
    /// size and colour.
    pub(crate) fn link_text(
        id: impl Into<gpui::SharedString>,
        text: impl Into<gpui::SharedString>,
        cx: &mut Context<Self>,
        on: Option<impl Fn(&mut Self, &gpui::ClickEvent, &mut Context<Self>) + 'static>,
    ) -> gpui::Stateful<gpui::Div> {
        let d = div().id(id.into()).min_w_0().truncate().child(text.into());
        match on {
            None => d,
            Some(f) => d
                .cursor_pointer()
                .hover(|d| d.underline())
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, ev, _, cx| {
                    cx.stop_propagation();
                    f(this, ev, cx);
                })),
        }
    }

    /// A track's artist name, linked to the artist's page.
    pub(crate) fn artist_link(&self, id: impl Into<gpui::SharedString>, tr: &Track, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let to = self.track_artist(tr);
        Self::link_text(id, tr.artist.clone(), cx, to.map(|(k, n)| move |this: &mut Self, _: &gpui::ClickEvent, cx: &mut Context<Self>| this.open_artist_link(k.clone(), n.clone(), cx)))
    }

    /// A track's album title, linked to the album's page.
    pub(crate) fn album_link(&self, id: impl Into<gpui::SharedString>, tr: &Track, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let key = tr.album_key.clone();
        let known = !key.is_empty() && self.catalog.albums.iter().any(|a| a.rating_key == key);
        Self::link_text(id, tr.album_title.clone(), cx, known.then_some(move |this: &mut Self, _: &gpui::ClickEvent, cx: &mut Context<Self>| this.open_album_key(&key, cx)))
    }

    /// An album's artist name, linked to the artist's page.
    pub(crate) fn album_artist_link(id: impl Into<gpui::SharedString>, a: &Album, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let (k, n) = (a.artist_key.clone(), a.artist.clone());
        Self::link_text(id, a.artist.clone(), cx, (!k.is_empty()).then_some(move |this: &mut Self, _: &gpui::ClickEvent, cx: &mut Context<Self>| this.open_artist_link(k.clone(), n.clone(), cx)))
    }

    /// "Artist · Album" with each part linked. Set text size and colour on
    /// the parent; this row truncates each part to fit.
    pub(crate) fn track_byline(&self, id: &str, tr: &Track, cx: &mut Context<Self>) -> gpui::Div {
        let mut d = div().min_w_0().flex().overflow_hidden().child(self.artist_link(format!("{id}-ar"), tr, cx));
        if !tr.album_title.is_empty() {
            d = d.child(div().flex_none().whitespace_nowrap().child("\u{a0}·\u{a0}")).child(self.album_link(format!("{id}-al"), tr, cx));
        }
        d
    }

    /// A generated mark (station art, placeholder) in the current theme.
    pub(crate) fn mark(&self, m: art::Motif) -> Arc<Image> {
        self.marks.borrow_mut().get(m, &self.theme)
    }

    /// Cover art, or the item's stable generated placeholder while it loads.
    pub(crate) fn cover_or_mark(&self, thumb: &str, key: &str, size: f32, round: f32) -> gpui::AnyElement {
        self.cover_image(thumb, key, size, round).flex_none().into_any_element()
    }

    fn cover_image(&self, thumb: &str, key: &str, size: f32, round: f32) -> gpui::Img {
        use gpui::ObjectFit;
        let mark = self.mark(art::placeholder_for(if key.is_empty() { thumb } else { key }));
        let image = match self.art.get(thumb).cloned() {
            None => gpui::img(mark),
            // The compressed cover may be present while GPUI is decoding it again.
            // Subscribe to its completion and draw the same mark as during download.
            Some(cover) => gpui::img(move |window: &mut Window, cx: &mut App| {
                cover.clone().use_render_image(window, cx)
                    .or_else(|| mark.clone().use_render_image(window, cx))
                    .map(Ok)
            }),
        };
        image.size(px(size)).rounded(px(round)).object_fit(ObjectFit::Cover)
    }

    pub(crate) fn set_theme_mode(&mut self, mode: theme::Mode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        if let Err(e) = theme::save_mode(mode) {
            self.status = format!("Couldn't save the theme choice: {e}").into();
        }
        let (t, g) = Theme::load(mode);
        apply_component_theme(&t, None, cx);
        self.theme = t;
        self.theme_gen = g;
        self.marks.borrow_mut().clear();
        cx.notify();
    }

    /// Now Playing with lyrics showing (the lyrics commands turn them on if
    /// they were switched off).
    pub(crate) fn open_lyrics(&mut self, cx: &mut Context<Self>) {
        if !self.ui.np_lyrics {
            self.ui.np_lyrics = true;
            if let Err(e) = theme::save_lyrics(true) {
                eprintln!("[settings] couldn't save lyrics choice: {e}");
            }
        }
        self.open_now_playing(None, cx);
    }

    /// Full Now Playing (lyrics are its middle column), optionally on a panel tab.
    fn open_now_playing(&mut self, tab: Option<usize>, cx: &mut Context<Self>) {
        if self.playback.now.is_none() {
            return;
        }
        if let Some(t) = tab {
            self.ui.np_tab = t;
        }
        self.ui.now_playing = true;
        cx.notify();
    }

    /// Stars for a track row (the album page's rating column); a row with
    /// no track key gets the space only.
    pub(crate) fn track_stars(&self, id: String, tr: &Track, t: &crate::theme::Theme, cx: &mut Context<Self>) -> gpui::Div {
        let cell = div().w(px(110.0)).flex_none();
        if tr.rating_key.is_empty() {
            return cell;
        }
        let shown = self.rating_of(tr);
        let k = tr.rating_key.clone();
        cell.child(album::rate_stars(id, shown, 13.0, t.accent, t.line, cx, move |this, n, cx| this.rate_track(k.clone(), shown, n, cx)))
    }

    fn request_track_detail(&mut self, rk: String, cx: &mut Context<Self>) {
        if self.track_detail.contains_key(&rk) || self.detail_failed.contains(&rk) {
            return;
        }
        self.track_detail.insert(rk.clone(), None);
        let rk_err = rk.clone();
        let rx = plex_call(move |c| async move { c.track_detail(&rk, player_bar::BARS).await.map(|d| (rk, d)) });
        cx.spawn(async move |this, cx| match rx.await {
            Ok(Ok((rk, d))) => {
                this.update(cx, |this, cx| {
                    this.track_detail.insert(rk, Some(d));
                    cx.notify();
                })
                .ok();
            }
            Ok(Err(e)) => {
                eprintln!("[crate] track detail: {e:#}");
                // Show it as having no detail (Now Playing's no-lyrics
                // layout), and try again the next time it plays.
                this.update(cx, |this, cx| {
                    this.track_detail.remove(&rk_err);
                    this.detail_failed.insert(rk_err);
                    cx.notify();
                })
                .ok();
            }
            Err(_) => {}
        })
        .detach();
    }

}

/// Map Omarchy colors onto gpui-component's theme so its controls match.
fn apply_component_theme(t: &Theme, window: Option<&mut Window>, cx: &mut App) {
    use gpui_component::theme::{Theme as CTheme, ThemeMode};
    CTheme::change(ThemeMode::Dark, window, cx);
    let c = |x: u32| -> gpui::Hsla { rgb(x).into() };
    CTheme::update(cx, |th| {
        let k = &mut th.colors;
        k.background = c(t.base);
        k.foreground = c(t.text);
        k.input = c(t.border);
        k.border = c(t.border);
        k.ring = c(t.accent);
        k.caret = c(t.accent);
        k.primary = c(t.accent);
        k.primary_foreground = c(t.base);
        k.muted = c(t.raised);
        k.muted_foreground = c(t.muted);
        k.accent = c(t.raised);
        k.accent_foreground = c(t.text_strong);
        k.popover = c(t.surface);
        k.popover_foreground = c(t.text);
        k.secondary = c(t.surface);
        k.secondary_foreground = c(t.text);
        k.list = c(t.surface);
        k.list_hover = c(t.raised);
        k.list_active = c(t.raised);
        k.scrollbar_thumb = c(t.border);
    });
}

/// Fisher–Yates with a time-seeded xorshift (no rand dependency).
pub(crate) fn shuffle<T>(v: &mut [T]) {
    let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

fn fmt_ms(ms: u64) -> String {
    format!("{}:{:02}", ms / 60_000, (ms / 1000) % 60)
}

impl Crate {
    fn library_grid(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let rows = self.cells().div_ceil(self.cols);
        let rail = self.letter_rail(t, cx);

        let grid = if self.lib_list {
            uniform_list(
                "albums-list",
                self.cells(),
                cx.processor(|this, range: std::ops::Range<usize>, _window, cx| range.map(|i| this.list_row(i, cx)).collect::<Vec<_>>()),
            )
            .track_scroll(&self.scroll)
            .flex_1()
        } else {
            uniform_list(
                "albums",
                rows,
                cx.processor(|this, range: std::ops::Range<usize>, _window, cx| range.map(|r| this.row(r, cx).into_any_element()).collect::<Vec<_>>()),
            )
            .track_scroll(&self.scroll)
            .flex_1()
        };
        let sel_bar = self.naming_bar(t, cx).or_else(|| self.selection_bar(t, cx));
        // Keep the last rows reachable above the floating bar.
        let grid = if sel_bar.is_some() { grid.pb(px(72.0)) } else { grid };
        let grid = div().flex_1().min_h_0().flex().relative().child(grid).children(if self.lib_list { None } else { rail }).children(sel_bar);
        grid.into_any_element()
    }

    fn browse_view(&mut self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let compact = self.ui.compact;
        let sidebar = (!compact).then(|| self.sidebar(t, cx));

        let header = matches!(self.view, View::Library).then(|| self.library_header(t, cx));
        let page = match &self.view {
            View::Home => self.home_view(t, cx),
            View::Artist { key, name, info } => {
                let (key, name, info) = (key.clone(), name.clone(), info.clone());
                self.artist_view(&key, &name, info.as_ref(), t, cx)
            }
            View::Library => self.library_grid(t, cx),
            View::Soon("stations") => self.stations_view(t, cx),
            View::Soon("audio") => self.audio_settings_view(t, cx),
            View::Soon("artists") => self.artists_view(t, cx),
            View::Soon("tracks") => self.tracks_view(t, cx),
            View::Soon("history") => self.history_view(t, cx),
            View::Soon("playlists") => self.playlists_view(t, cx),
            View::Soon("genres") => self.genres_view(t, cx),
            View::Soon("offline") => self.offline_view(t, cx),
            View::Soon("queue") => self.queue_view(t, cx),
            View::Soon("sonic") => self.sonic_view(t, cx),
            View::Soon(name) => self.soon_view(name, t),
            View::Album { ix, tracks } => {
                let (ix, tracks) = (*ix, tracks.clone());
                self.album_view(ix, tracks.as_ref(), t, cx)
            }
            View::Playlist { key, title, detail } => {
                let (key, title, detail) = (key.clone(), title.clone(), detail.clone());
                self.playlist_view(&key, &title, detail.as_deref(), t, cx)
            }
            View::Mix { id } => self.mix_view(id, cx),
        };
        let naming = if matches!(self.view, View::Library) { None } else { self.naming_bar(t, cx) };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .children(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .relative()
                    .when(!compact, |d| d.child(self.top_bar(t, cx)))
                    .when(compact, |d| d.pt(px(16.0)))
                    .children(header)
                    .child(page)
                    // The Albums grid places its own; other pages get it here.
                    .children(naming),
            )
            .into_any_element()
    }
}

impl Render for Crate {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| startup_mark("first frame"));
        let t0 = Instant::now();
        self.art.begin_frame(window, cx);
        // The live bars this frame shows register again as they're built.
        self.viz.borrow_mut().clear_live_bars();
        let t = self.theme.clone();
        self.run_test_hooks(window, cx);
        if std::mem::take(&mut self.ui.raise_requested) {
            window.activate_window();
        }
        if std::mem::take(&mut self.ui.refocus) {
            window.focus(&self.focus, cx);
        }
        if std::mem::take(&mut self.ui.reset_search) {
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
            window.focus(&self.focus, cx);
        }
        let vw: f32 = window.viewport_size().width.into();
        self.ui.view_size = (vw, window.viewport_size().height.into());
        // Narrow tiled window: the canvas Tile layout (no sidebar, bottom nav).
        let compact = vw < 720.0;
        self.ui.compact = compact;
        let side = if compact { 0.0 } else { SIDEBAR_W };
        let usable = (vw - side - PAD_X * 2.0).max(240.0);
        self.ui.content_w = usable;
        self.grid_layout(vw - side - PAD_X);
        self.bench_tick(window, cx);

        // Only the visible page registers visualizer bars and builds rows.
        // Keep the navigation and scroll handles alive behind Now Playing.
        let full_player = self.overlay_shown();
        // A focused button or menu in the outgoing page disappears from
        // GPUI's dispatch tree. Keep app shortcuts reachable after the swap.
        if full_player && !self.ui.full_player_visible && !self.ui.palette {
            window.focus(&self.focus, cx);
        }
        self.ui.full_player_visible = full_player;
        let main_area = if full_player {
            self.now_playing_view(&t, cx)
        } else if compact && self.ui.compact_playing && self.playback.now.is_some() {
            self.tile_view(&t, cx)
        } else {
            self.browse_view(&t, cx)
        };
        let player = (!full_player).then(|| if compact { self.compact_nav(&t, cx) } else { self.player_bar(&t, cx) });
        let palette = self.ui.palette.then(|| self.palette_view(&t, cx));
        let toast = self.status_toast(&t, cx);
        let el = div()
            .key_context("Crate")
            .track_focus(&self.focus)
            .capture_key_down(|ev: &gpui::KeyDownEvent, window, cx| {
                if std::env::var_os("CRATE_KEYLOG").is_some() {
                    eprintln!("[keys] {:?} has_focus={}", ev.keystroke, window.focused(cx).is_some());
                }
            })
            .on_action(cx.listener(|this, _: &PlayPause, _, cx| this.transport(Transport::PlayPause, cx)))
            .on_action(cx.listener(|this, _: &NextTrack, _, cx| this.transport(Transport::Next, cx)))
            .on_action(cx.listener(|this, _: &PrevTrack, _, cx| this.transport(Transport::Prev, cx)))
            .on_action(cx.listener(|this, _: &SeekForward, _, cx| this.transport(Transport::Seek(10_000), cx)))
            .on_action(cx.listener(|this, _: &SeekBack, _, cx| this.transport(Transport::Seek(-10_000), cx)))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.open_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Back, _, cx| {
                if !this.ui.selection.is_empty() && matches!(this.view, View::Library) && !this.ui.now_playing {
                    this.ui.selection.clear();
                    cx.notify();
                } else if this.ui.now_playing {
                    this.ui.now_playing = false;
                    cx.notify();
                } else {
                    this.go_back(cx)
                }
            }))
            .on_action(cx.listener(|this, _: &GoHome, window, cx| {
                this.ui.now_playing = false;
                this.nav_to("home", window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoStations, window, cx| {
                this.ui.now_playing = false;
                this.nav_to("stations", window, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowLyrics, _, cx| this.open_lyrics(cx)))
            .on_action(cx.listener(|this, _: &VolumeUp, _, cx| this.set_volume(this.playback.volume + 0.05, cx)))
            .on_action(cx.listener(|this, _: &VolumeDown, _, cx| this.set_volume(this.playback.volume - 0.05, cx)))
            .on_action(cx.listener(|this, _: &ShowQueue, _, cx| this.open_queue(cx)))
            .on_action(cx.listener(|this, _: &CursorNext, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &CursorPrev, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &ActivateCursor, _, cx| this.activate_cursor(cx)))
            .on_action(cx.listener(|this, _: &MarkCursor, _, cx| this.toggle_cursor_mark(cx)))
            .on_action(cx.listener(|this, _: &RadioFromSelection, _, cx| this.radio_from_selection(cx)))
            .on_action(cx.listener(|this, _: &Rate1, _, cx| this.rate_playing(1, cx)))
            .on_action(cx.listener(|this, _: &Rate2, _, cx| this.rate_playing(2, cx)))
            .on_action(cx.listener(|this, _: &Rate3, _, cx| this.rate_playing(3, cx)))
            .on_action(cx.listener(|this, _: &Rate4, _, cx| this.rate_playing(4, cx)))
            .on_action(cx.listener(|this, _: &Rate5, _, cx| this.rate_playing(5, cx)))
            .on_action(cx.listener(|this, _: &ToggleNowPlaying, _, cx| {
                this.ui.now_playing = !this.ui.now_playing && this.playback.now.is_some();
                cx.notify();
            }))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(t.base))
            .text_color(rgb(t.text))
            .font_family("Inter")
            .child(main_area)
            .children(player)
            .children(toast)
            .children(palette);
        self.diagnostics.record_frame(t0.elapsed());
        el
    }
}

impl Crate {
    /// Show `msg` as a toast even if it's the same text as last time.
    pub(crate) fn say(&mut self, msg: impl Into<SharedString>) {
        self.status = msg.into();
        if std::env::var_os("CRATE_TRACE").is_some() {
            eprintln!("[crate] status: {}", self.status);
        }
        self.status_seen = SharedString::default();
    }

    /// Status messages (errors, "Starting radio…", skipped albums) as a
    /// toast above the player bar for a few seconds after each change.
    fn status_toast(&mut self, t: &Theme, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        const SHOW: Duration = Duration::from_secs(5);
        if self.status != self.status_seen {
            self.status_seen = self.status.clone();
            if self.status.is_empty() {
                self.status_until = None;
            } else {
                self.status_until = Some(Instant::now() + SHOW);
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SHOW + Duration::from_millis(50)).await;
                    this.update(cx, |_, cx| cx.notify()).ok();
                })
                .detach();
            }
        }
        if self.status_until.is_none_or(|u| Instant::now() >= u) {
            return None;
        }
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                // Above the player bar, or near the top over Now Playing (its controls sit low).
                .when(self.ui.now_playing && self.playback.now.is_some() && !self.ui.compact, |d| d.top(px(72.0)))
                .when(!(self.ui.now_playing && self.playback.now.is_some() && !self.ui.compact), |d| d.bottom(px(104.0)))
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("status-toast")
                        .max_w(px(560.0))
                        .px(px(16.0))
                        .py(px(9.0))
                        .rounded(px(10.0))
                        .bg(rgb(t.raised))
                        .border_1()
                        .border_color(rgb(t.line))
                        .text_size(px(13.0))
                        .text_color(rgb(t.text))
                        .shadow_lg()
                        .child(self.status.clone()),
                )
                .into_any_element(),
        )
    }
}

fn main() {
    startup::run();
}
