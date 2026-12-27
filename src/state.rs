//! State owned by the player and by the presentation layer.
use crate::{Now, queue, theme};
use crate_audio::audio::Engine;

pub(crate) struct PlaybackState {
    /// Sweet fades between albums, in seconds (0 = off).
    pub(crate) fade_secs: u32,
    /// Remote streaming quality, kbps (0 = original file).
    pub(crate) remote_kbps: u32,
    /// A queue waiting on loudness before it starts (its queue_seq); cleared
    /// by any transport action or explicit start, which supersede it.
    pub(crate) pending_start: Option<u64>,
    /// (queue context, note): shown with "Playing …" when that queue starts.
    pub(crate) play_note: Option<(String, String)>,
    pub(crate) target: Option<String>,
    pub(crate) engine: Option<Engine>,
    pub(crate) now: Option<Now>,
    /// Bumped on every engine start so stale poll loops exit.
    pub(crate) play_gen: u64,
    /// "Stop after": the queue index playback stops after (the engine is
    /// handed nothing past it), and whether it was set for the album.
    pub(crate) stop_after: Option<usize>,
    pub(crate) stop_after_album: bool,
    /// The last track change was the user's (Next, Prev, a click), not
    /// the queue moving on: "stop after" doesn't catch it.
    pub(crate) user_jump: Option<usize>,
    /// The next play_from starts its engine paused (a seek while paused).
    pub(crate) start_paused: bool,
    /// Bumped per queue started (Now::queue_id) and per play request, so late
    /// async replies can tell they've been superseded.
    pub(crate) queue_seq: u64,
    pub(crate) play_intent: u64,
    pub(crate) shuffle: bool,
    pub(crate) repeat: queue::Repeat,
    /// Perceptual volume 0..=1 (the engine gets volume³), and the level to
    /// restore when unmuting.
    pub(crate) volume: f32,
    pub(crate) unmute_to: f32,
    pub(crate) volume_gen: u64,
    /// Accumulated scroll on the volume slider (trackpads send tiny deltas).
    pub(crate) volume_scroll: f32,
}
impl PlaybackState {
    pub(crate) fn new() -> Self {
        let volume = theme::saved_volume();
        Self {
            play_note: None,
            fade_secs: theme::saved_fade(),
            remote_kbps: theme::saved_remote_kbps(),
            pending_start: None,
            target: std::env::var("CRATE_TARGET").ok().or_else(theme::saved_output),
            engine: None,
            now: None,
            play_gen: 0,
            stop_after: None,
            stop_after_album: false,
            user_jump: None,
            start_paused: false,
            queue_seq: 0,
            play_intent: 0,
            shuffle: false,
            repeat: queue::Repeat::Off,
            volume,
            unmute_to: if volume > 0.0 { volume } else { 0.5 },
            volume_gen: 0,
            volume_scroll: 0.0,
        }
    }
}

pub(crate) struct UiState {
    /// Set after a hit is activated: next render clears the box and refocuses the app.
    pub(crate) reset_search: bool,
    /// Give keyboard focus back to the app (after the naming bar closes).
    pub(crate) refocus: bool,
    /// Width of the main content column, set each render.
    pub(crate) content_w: f32,
    /// Snapped dimensions used by the last album layout, also for keyboard navigation.
    pub(crate) track_heights: crate::album::TrackHeights,
    /// Window size, for layouts that scale with it (Now Playing's cover).
    pub(crate) view_size: (f32, f32),
    /// Now Playing shows lyrics when the track has them (saved).
    pub(crate) np_lyrics: bool,
    /// Whether the last track shown in Now Playing had lyrics (layout while the next loads).
    pub(crate) np_had_lyrics: std::cell::Cell<bool>,
    pub(crate) selection: Vec<String>,
    /// Command palette (Ctrl K) open, selected row, scope chip.
    pub(crate) palette: bool,
    pub(crate) pal_sel: usize,
    pub(crate) pal_navigated: bool,
    pub(crate) pal_scope: usize,
    /// Keyboard cursor (j/k) in the current list: an Albums cell or a track index.
    pub(crate) cursor: Option<usize>,
    /// Narrow (Tile) layout, from the last render.
    pub(crate) compact: bool,
    /// Full-window Now Playing, and its panel tab (queue / signal / info).
    pub(crate) now_playing: bool,
    pub(crate) full_player_visible: bool,
    pub(crate) np_tab: usize,
    /// Compact layout: showing the Playing tab (vs. a page).
    pub(crate) compact_playing: bool,
    /// Another launch (or MPRIS Raise) asked for the window.
    pub(crate) raise_requested: bool,
}
impl UiState {
    pub(crate) fn new() -> Self {
        Self {
            content_w: 1000.0,
            track_heights: crate::album::TrackHeights::new(|h| h),
            view_size: (1280.0, 800.0),
            np_lyrics: theme::saved_lyrics(),
            np_had_lyrics: std::cell::Cell::new(false),
            selection: Vec::new(),
            palette: false,
            pal_sel: 0,
            pal_navigated: false,
            pal_scope: 0,
            cursor: None,
            compact: false,
            full_player_visible: false,
            now_playing: std::env::var_os("CRATE_NOW_PLAYING").is_some(),
            compact_playing: true,
            raise_requested: false,
            np_tab: std::env::var("CRATE_NP_TAB").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
            reset_search: false,
            refocus: false,
        }
    }
}
