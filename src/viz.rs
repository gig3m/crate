//! The player bar's track visualizer. A click or press-and-drag seeks;
//! right-click picks the style and colours.
//! Styles: Plex's sonic profile of the track, or live views of what is
//! playing (spectrum, mirrored waveform, level meter), or a plain line.
//! Colors come from the current theme, so they follow Omarchy themes.

use std::{cell::Cell, rc::Rc};

use gpui::{Bounds, Context, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, div, prelude::*, px, rgb};

use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};

use crate::{Crate, mpris::Transport, theme::Theme};

/// Bars across the track bar (and spectrum bands).
pub(crate) const BARS: usize = 96;
/// FFT size for the spectrum (the whole output tap: finer bass bands).
const FFT: usize = crate_audio::audio::SCOPE_FRAMES;
/// Stereo frames used by the waveform and meters.
const SHORT_FRAMES: usize = 2048;
/// Spectrum range: lowest band edge (Hz); the top is 18 kHz or Nyquist.
const LO_HZ: f32 = 40.0;
/// Pointer travel (px) that turns a click into a drag.
const DRAG_PX: f32 = 4.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Style {
    #[default]
    Sonic,
    Spectrum,
    Wave,
    Meter,
    Line,
}

impl Style {
    pub const ALL: [Style; 5] = [Style::Sonic, Style::Spectrum, Style::Wave, Style::Meter, Style::Line];

    pub fn key(self) -> &'static str {
        match self {
            Style::Sonic => "sonic",
            Style::Spectrum => "spectrum",
            Style::Wave => "wave",
            Style::Meter => "meter",
            Style::Line => "line",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Style::Sonic => "Sonic profile",
            Style::Spectrum => "Spectrum",
            Style::Wave => "Waveform",
            Style::Meter => "Level meter",
            Style::Line => "Minimal line",
        }
    }

    /// Animates from the live output.
    pub fn live(self) -> bool {
        matches!(self, Style::Spectrum | Style::Wave | Style::Meter)
    }
}

/// Color schemes, all built from the current theme's palette.
pub(crate) const PALETTES: [&str; 5] = ["Accent", "Rainbow", "Warm", "Cool", "Mono"];

fn stops(p: usize, t: &Theme) -> Vec<u32> {
    match p % PALETTES.len() {
        0 => vec![t.accent, t.accent],
        1 => vec![t.blue, t.cyan, t.green, t.yellow, t.orange, t.red],
        2 => vec![t.yellow, t.orange, t.red, t.magenta],
        3 => vec![t.teal, t.cyan, t.blue, t.magenta],
        _ => vec![t.text_strong, t.text_strong],
    }
}

/// The scheme's color at `f` (0..1).
fn gradient(stops: &[u32], f: f32) -> u32 {
    if stops.len() < 2 {
        return stops.first().copied().unwrap_or(0xffffff);
    }
    let x = f.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let i = (x.floor() as usize).min(stops.len() - 2);
    crate::theme::mix(stops[i], stops[i + 1], x - i as f32)
}

/// Visualizer state: style and colors, live-view smoothing, and the drag.
#[derive(Default)]
pub(crate) struct Viz {
    pub style: Style,
    pub palette: usize,
    buf: Vec<f32>,
    spectrum: Vec<f32>,
    analyzer: Option<Spectrum>,
    ticking: bool,
    level: [f32; 2],
    peak: [f32; 2],
    peak_at: [Option<std::time::Instant>; 2],
    /// The bar a left press started on and the pointer x there, and the
    /// drag position (0..1) once it moves.
    press: Option<(&'static str, f32)>,
    pub drag: Option<f32>,
    /// Each bar's bounds by id (Now Playing draws over the player bar).
    bounds: Rc<std::cell::RefCell<std::collections::HashMap<&'static str, Bounds<Pixels>>>>,
    /// When a track bar was last drawn: no bar on screen, no animation.
    drawn: Cell<Option<std::time::Instant>>,
    /// Last live sample: when, and the tap's head then.
    sampled: Option<(std::time::Instant, u64)>,
    /// When the tap's head last moved (new audio played).
    head_moved: Option<std::time::Instant>,
    /// A right press happened during this drag: on Wayland its release then
    /// reports no button held though the left still is, so don't take a
    /// buttonless move as a lost release.
    right_in_press: bool,
    /// Typical time between the tap's updates (one audio callback), smoothed:
    /// a gap longer than this is silence, shorter is just between callbacks.
    cb_gap: Option<std::time::Duration>,
    /// For the live layer (see VizLayer): the engine's stats (its audio
    /// tap), the theme, and the live bars on screen (id, height).
    stats: Option<std::sync::Arc<crate_audio::audio::Stats>>,
    theme: Option<Theme>,
    live_bars: Vec<(&'static str, f32)>,
}

impl Viz {
    pub fn load() -> Self {
        let (style, palette) = crate::theme::saved_viz();
        Self { style: Style::ALL.into_iter().find(|s| s.key() == style).unwrap_or_default(), palette, ..Default::default() }
    }

    pub fn clear_live_bars(&mut self) {
        self.live_bars.clear();
    }

    /// Nothing left to fall: the live view shows silence.
    fn at_rest(&self) -> bool {
        // Only what the current style draws (and decays).
        self.buf.is_empty()
            && match self.style {
                // A NaN counts as rest, not as forever moving.
                Style::Spectrum => self.spectrum.iter().all(|&x| x.is_nan() || x < 0.005),
                Style::Meter => self.level.iter().chain(&self.peak).all(|&x| x.is_nan() || x < 0.005),
                _ => true,
            }
    }

    fn frac_at(&self, x: Pixels) -> Option<f32> {
        let (id, _) = self.press?;
        let b = *self.bounds.borrow().get(id)?;
        let w: f32 = b.size.width.into();
        (w > 0.0).then(|| ((f32::from(x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0))
    }

    /// Refresh the live view from the engine's output tap.
    /// With no engine (stopped), only falls to rest.
    fn sample(&mut self, scope: Option<&crate_audio::audio::Scope>) {
        // Smoothing is tuned per ~30 fps step: extra repaints (a drag,
        // hover) reuse the last frame instead of speeding it up.
        let now = std::time::Instant::now();
        let head = scope.map(|s| s.head()).unwrap_or(0);
        if self.sampled.is_some_and(|(t, _)| now.duration_since(t) < std::time::Duration::from_millis(30)) {
            return;
        }
        let fresh = scope.is_some() && self.sampled.is_none_or(|(_, h)| h != head);
        self.sampled = Some((now, head));
        // Hold the last frame through a normal gap between callbacks (they
        // can be long when another app forces a big buffer on the device).
        let hold = self.cb_gap.map(|g| g.mul_f32(1.6)).unwrap_or_default().clamp(std::time::Duration::from_millis(120), std::time::Duration::from_millis(700));
        if fresh {
            if let Some(prev) = self.head_moved {
                let gap = now.duration_since(prev);
                // Only gaps that look like callback spacing, not a pause.
                if gap < std::time::Duration::from_millis(1000) {
                    self.cb_gap = Some(match self.cb_gap {
                        Some(g) => g.mul_f32(0.8) + gap.mul_f32(0.2),
                        None => gap,
                    });
                }
            }
            self.head_moved = Some(now);
        } else if scope.is_some() && self.head_moved.is_some_and(|t| now.duration_since(t) < hold) {
            return;
        }
        // Nothing new played for a while (pause, stop, underrun): fall to rest.
        // The waveform and meters only use the newest ~45 ms at 44.1 kHz.
        let frames = if self.style == Style::Spectrum { FFT } else { SHORT_FRAMES };
        let have = fresh && scope.is_some_and(|s| s.latest(frames, &mut self.buf));
        if !have {
            self.buf.clear();
        }
        match self.style {
            Style::Spectrum => {
                let rate = scope.map(|s| s.rate.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(44_100).max(8000) as f32;
                let bands = if let Some(stereo) = self.buf.last_chunk() {
                    self.analyzer.get_or_insert_with(Spectrum::new).bands(stereo, rate)
                } else {
                    [0.0; BARS]
                };
                if self.spectrum.len() != BARS {
                    self.spectrum = vec![0.0; BARS];
                }
                // Rise at once, fall off gently.
                for (s, b) in self.spectrum.iter_mut().zip(bands) {
                    *s = if b > *s { b } else { *s * 0.82 + b * 0.18 };
                }
            }
            Style::Meter => {
                let now = std::time::Instant::now();
                if self.buf.is_empty() {
                    for ch in 0..2 {
                        self.level[ch] *= 0.85;
                        self.peak[ch] = (self.peak[ch] - 0.02).max(0.0);
                    }
                    return;
                }
                let (samples, _) = self.buf.as_chunks::<2>();
                for ch in 0..2 {
                    let mut power = 0.0;
                    let mut pk = 0.0f32;
                    for frame in samples {
                        let x = frame[ch];
                        power += x * x;
                        pk = pk.max(x.abs());
                    }
                    let rms = (power / samples.len() as f32).sqrt();
                    let lv = db_frac(rms, 54.0);
                    self.level[ch] = if lv > self.level[ch] { lv } else { self.level[ch] * 0.85 + lv * 0.15 };
                    let p = db_frac(pk, 54.0);
                    let held = self.peak_at[ch].is_some_and(|t| now.duration_since(t).as_millis() < 1200);
                    if p >= self.peak[ch] || !held {
                        if p >= self.peak[ch] {
                            self.peak_at[ch] = Some(now);
                        }
                        self.peak[ch] = if p >= self.peak[ch] { p } else { (self.peak[ch] - 0.02).max(p) };
                    }
                }
            }
            _ => {}
        }
    }
}

/// Map a linear amplitude to 0..1 over the top `range` dB.
fn db_frac(a: f32, range: f32) -> f32 {
    if a <= 0.0 {
        return 0.0;
    }
    ((20.0 * a.log10() + range) / range).clamp(0.0, 1.0)
}

/// One peak per slice, scaled by the peak over the whole window. Include
/// any partial slice at the end in the scale, as in the original two passes.
fn wave_levels(stereo: &[f32]) -> [f32; BARS] {
    // A style switch can reuse the longer spectrum buffer for one frame.
    let recent = &stereo[stereo.len().saturating_sub(SHORT_FRAMES * 2)..];
    let (frames, _) = recent.as_chunks::<2>();
    let mut levels = [0.0; BARS];
    let mut top = 0.08f32;
    for (i, chunk) in frames.chunks((frames.len() / BARS).max(1)).enumerate() {
        let peak = chunk.iter().map(|[l, r]| 0.5 * (l + r).abs()).fold(0.0f32, f32::max);
        top = top.max(peak);
        if let Some(level) = levels.get_mut(i) {
            *level = peak;
        }
    }
    levels.map(|a| (a / top).min(1.0))
}

/// Fixed-size radix-2 FFT. The Hann window and the complex rotations
/// depend only on the FFT size. Keep them and the scratch space between frames.
struct Spectrum {
    window: Vec<f32>,
    rotations: Vec<Vec<(f32, f32)>>,
    re: Vec<f32>,
    im: Vec<f32>,
}

impl Spectrum {
    fn new() -> Self {
        const { assert!(FFT.is_power_of_two()) };
        let window = (0..FFT).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (FFT - 1) as f32).cos()).collect();
        let rotations = (1..=FFT.ilog2()).map(|stage| {
            let len = 1 << stage;
            let angle = -std::f32::consts::TAU / len as f32;
            let (wr, wi) = (angle.cos(), angle.sin());
            let (mut cr, mut ci) = (1.0, 0.0);
            (0..len / 2).map(|_| {
                let pair = (cr, ci);
                (cr, ci) = (cr * wr - ci * wi, cr * wi + ci * wr);
                pair
            }).collect()
        }).collect();
        Self { window, rotations, re: vec![0.0; FFT], im: vec![0.0; FFT] }
    }

    fn bands(&mut self, stereo: &[f32; FFT * 2], rate: f32) -> [f32; BARS] {
        let Self { window, rotations, re, im } = self;
        // Write directly in bit-reversed order for the first stage.
        for (i, (frame, &w)) in stereo.as_chunks::<2>().0.iter().zip(window.iter()).enumerate() {
            let j = i.reverse_bits() >> (usize::BITS - FFT.ilog2());
            re[j] = 0.5 * (frame[0] + frame[1]) * w;
        }
        im.fill(0.0);
        for stage in rotations {
            let half = stage.len();
            for (r, i) in re.chunks_exact_mut(half * 2).zip(im.chunks_exact_mut(half * 2)) {
                let (ar, br) = r.split_at_mut(half);
                let (ai, bi) = i.split_at_mut(half);
                for (k, &(cr, ci)) in stage.iter().enumerate() {
                    let (tr, ti) = (br[k] * cr - bi[k] * ci, br[k] * ci + bi[k] * cr);
                    br[k] = ar[k] - tr;
                    bi[k] = ai[k] - ti;
                    ar[k] += tr;
                    ai[k] += ti;
                }
            }
        }
        let mag = &mut re[..FFT / 2];
        for (r, &i) in mag.iter_mut().zip(im.iter()) {
            *r = (*r * *r + i * i).sqrt() / (FFT as f32 / 4.0);
        }
        band_levels(mag, rate)
    }
}

/// Log-spaced band levels (0..1). The output rate can change between tracks.
fn band_levels(mag: &[f32], rate: f32) -> [f32; BARS] {
    let n = FFT;
    let (lo, hi) = (LO_HZ, (rate / 2.0).min(18_000.0));
    std::array::from_fn(|b| {
        let f0 = lo * (hi / lo).powf(b as f32 / BARS as f32);
        let f1 = lo * (hi / lo).powf((b + 1) as f32 / BARS as f32);
        let (p0, p1) = (f0 / rate * n as f32, f1 / rate * n as f32);
        let m = if p1 - p0 < 1.0 {
            // Narrower than a bin (the bass): read the curve at the band's
            // centre, so neighbouring bars don't repeat one bin as steps.
            let c = ((p0 * p1).sqrt()).clamp(1.0, (n / 2 - 2) as f32);
            let (i, t) = (c as usize, c.fract());
            mag[i] * (1.0 - t) + mag[i + 1] * t
        } else {
            let k0 = (p0 as usize).clamp(1, n / 2 - 1);
            let k1 = (p1.ceil() as usize).clamp(k0 + 1, n / 2);
            mag[k0..k1].iter().fold(0.0f32, |a, &x| a.max(x))
        };
        // Tilt up the highs a little: music falls off with frequency.
        db_frac(m * (1.0 + b as f32 / BARS as f32 * 3.0), 54.0)
    })
}

impl Crate {
    pub(crate) fn set_viz_style(&mut self, to: Style, cx: &mut Context<Self>) {
        let style = {
            let mut v = self.viz.borrow_mut();
            v.style = to;
            // The last style's values would otherwise sit frozen.
            v.spectrum.iter_mut().for_each(|x| *x = 0.0);
            v.level = Default::default();
            v.peak = Default::default();
            v.style
        };
        self.save_viz();
        self.say(format!("Track bar: {}", style.label()));
        cx.notify();
    }

    pub(crate) fn set_viz_palette(&mut self, to: usize, cx: &mut Context<Self>) {
        let p = {
            let mut v = self.viz.borrow_mut();
            v.palette = to % PALETTES.len();
            v.palette
        };
        self.save_viz();
        self.say(format!("Track bar colors: {}", PALETTES[p]));
        cx.notify();
    }

    fn save_viz(&mut self) {
        let (s, p) = {
            let v = self.viz.borrow();
            (v.style.key(), v.palette)
        };
        if let Err(e) = crate::theme::save_viz(s, p) {
            self.status = format!("Couldn't save the track bar style: {e}").into();
        }
    }

    /// A live style is showing over audio that is playing, or still settling
    /// to rest after a pause or stop: worth animating. ("Showing": drawn in
    /// the last 500 ms, longer than the 250 ms poll that redraws the app.)
    fn viz_animating(&self, v: &Viz) -> bool {
        // A paused or finished queue can still have an engine. Once the
        // bars settle, unrelated redraws must not restart the timer.
        let playing = self.playback.engine.is_some() && self.playback.now.as_ref().is_some_and(|n| !n.paused && !n.finished);
        !self.ui.palette && v.style.live() && v.drawn.get().is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(500)) && (playing || !v.at_rest())
    }

    /// Repaint at ~30 fps until the last live bar settles or disappears.
    fn start_viz_ticker(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(33)).await;
                let ticking = this.update(cx, |this, cx| {
                    let mut v = this.viz.borrow_mut();
                    if !this.viz_animating(&v) {
                        v.ticking = false;
                        return false;
                    }
                    // The compact tile draws in the app. Otherwise only
                    // the layer repaints, with the app cached beneath it.
                    let layered = !v.live_bars.is_empty();
                    drop(v);
                    match this.viz_layer.as_ref().filter(|_| layered) {
                        Some(layer) => layer.update(cx, |_, cx| cx.notify()),
                        None => cx.notify(),
                    }
                    true
                });
                if !matches!(ticking, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// The track bar: visualizer plus click / right-click / drag handling.
    /// `frac` is playback progress, `len_ms` the track length.
    pub(crate) fn track_viz(&self, id: &'static str, height: f32, frac: f32, len_ms: u64, levels: Option<&Vec<f32>>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = self.theme.clone();
        let t = &theme;
        let mut v = self.viz.borrow_mut();
        v.drawn.set(Some(std::time::Instant::now()));
        // Playback, style and visibility changes redraw the bar. Start
        // one timer here even when both the player and Now Playing draw it.
        if !v.ticking && self.viz_animating(&v) {
            v.ticking = true;
            Self::start_viz_ticker(cx);
        }
        // Not under the palette (the layer would sit above its dimmed
        // backdrop) or in the compact tile (which can clip the bar).
        let layered = v.style.live() && self.viz_layer.is_some() && !self.ui.palette && !self.ui.compact;
        if layered {
            // The layer above draws the moving bars here, at this bar's
            // bounds; this element keeps the progress line and the input.
            v.stats = self.playback.engine.as_ref().map(|e| e.stats.clone());
            v.theme = Some(self.theme.clone());
            if !v.live_bars.iter().any(|(b, _)| *b == id) {
                v.live_bars.push((id, height));
            }
        } else if v.ticking && v.style.live() && !self.ui.palette {
            // A settled, paused bar must not pick up old audio without
            // a timer to decay it. The live layer follows the same rule.
            v.sample(self.playback.engine.as_ref().map(|e| &e.stats.scope));
        }
        // A drag shows on the bar it started on.
        let shown = v.drag.filter(|_| v.press.is_some_and(|(p, _)| p == id)).unwrap_or(frac);
        let st = stops(v.palette, t);
        let played = |i: usize| (i as f32 + 0.5) / BARS as f32 <= shown;
        let bar = |h: f32, color: u32| div().flex_1().h(px(h.max(1.0))).rounded(px(1.0)).bg(rgb(color));
        let body: gpui::AnyElement = match v.style {
            _ if layered => div().size_full().into_any_element(),
            Style::Spectrum | Style::Wave | Style::Meter => live_body(&v, t, height),
            Style::Sonic => div()
                .size_full()
                .flex()
                .items_center()
                .gap(px(1.5))
                .children((0..BARS).map(|i| {
                    let lv = levels.and_then(|l| l.get(i)).copied();
                    let h = lv.map(|x| 3.0 + (height - 3.0) * x).unwrap_or(4.0);
                    bar(h, if played(i) { gradient(&st, i as f32 / BARS as f32) } else { t.line })
                }))
                .into_any_element(),
            Style::Line => div()
                .size_full()
                .flex()
                .items_center()
                .child(
                    div()
                        .relative()
                        .w_full()
                        .h(px(3.0))
                        .rounded(px(2.0))
                        .bg(rgb(t.line))
                        .child(div().absolute().left_0().top_0().bottom_0().w(gpui::relative(shown)).rounded(px(2.0)).bg(rgb(gradient(&st, shown)))),
                )
                .into_any_element(),
        };
        // Live styles show progress as a thin line underneath.
        let progress = v.style.live().then(|| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(-5.0))
                .h(px(2.0))
                .rounded(px(1.0))
                .bg(rgb(t.line))
                .child(div().h_full().w(gpui::relative(shown)).rounded(px(1.0)).bg(rgb(gradient(&st, shown))))
        });
        let bounds = v.bounds.clone();
        drop(v);
        let weak = cx.entity().downgrade();
        let menu_weak = weak.clone();
        div()
            .id(id)
            .relative()
            .flex_1()
            .h(px(height))
            .cursor_pointer()
            .child(
                gpui::canvas(
                    move |b, _, _| {
                        bounds.borrow_mut().insert(id, b);
                    },
                    move |_, _, window, _| {
                        // Follow the pointer anywhere in the window while this bar
                        // is pressed, so a drag that leaves the thin bar keeps
                        // tracking. Registered every paint: a press triggers no repaint.
                        {
                            // A new left press anywhere means any earlier one has
                            // ended, even if its release was never seen (let go
                            // outside the window). Capture runs before the bar's own
                            // mouse-down, which then records a fresh press.
                            let weak = weak.clone();
                            window.on_mouse_event(move |ev: &MouseDownEvent, phase, _, cx| {
                                if phase != gpui::DispatchPhase::Capture || ev.button != MouseButton::Left {
                                    return;
                                }
                                weak.update(cx, |this, _| {
                                    let mut v = this.viz.borrow_mut();
                                    if v.press.is_some() {
                                        v.press = None;
                                        v.drag = None;
                                        v.right_in_press = false;
                                    }
                                })
                                .ok();
                            });
                        }
                        {
                            let weak = weak.clone();
                            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                                if phase != gpui::DispatchPhase::Bubble {
                                    return;
                                }
                                // Any button: Wayland reports only the last one
                                // pressed, so a right press mid-drag reads as
                                // Right while the left is still held.
                                let held = ev.pressed_button.is_some();
                                let none = ev.pressed_button.is_none();
                                weak.update(cx, |this, cx| {
                                    let mut v = this.viz.borrow_mut();
                                    // No button down but a press is still recorded: its
                                    // release was never seen (it landed where its bar
                                    // wasn't drawn any more). Any bar may forget it.
                                    // After a right press mid-drag, buttonless moves
                                        // are still the drag (see `right_in_press`).
                                    let held = held || (none && v.right_in_press && v.press.is_some());
                                    if !held {
                                        if none && v.press.is_some() {
                                            v.press = None;
                                            v.drag = None;
                                            cx.notify();
                                        }
                                        return;
                                    }
                                    let Some((p, x0)) = v.press else { return };
                                    if p != id {
                                        return;
                                    }
                                    if v.drag.is_some() || (f32::from(ev.position.x) - x0).abs() > DRAG_PX {
                                        v.drag = v.frac_at(ev.position.x);
                                        cx.notify();
                                    }
                                })
                                .ok();
                            });
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(body)
            .children(progress)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    let mut v = this.viz.borrow_mut();
                    v.press = Some((id, ev.position.x.into()));
                    v.right_in_press = false;
                    v.drag = None;
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseUpEvent, _, cx| {
                    let (press, drag, click) = {
                        let mut v = this.viz.borrow_mut();
                        let drag = v.drag.take().or_else(|| v.drag_target(ev.position.x));
                        // Where a plain click landed (frac_at needs the press).
                        let click = v.frac_at(ev.position.x);
                        (v.press.take().filter(|(p, _)| *p == id), drag, click)
                    };
                    match (press, drag) {
                        (Some(_), Some(f)) if len_ms > 0 => this.transport(Transport::SetPosition((f as f64 * len_ms as f64) as u64), cx),
                        // A plain click seeks to where it landed.
                        (Some(_), None) if len_ms > 0 => {
                            if let Some(f) = click {
                                this.transport(Transport::SetPosition((f as f64 * len_ms as f64) as u64), cx);
                            }
                        }
                        _ => {}
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseUpEvent, _, cx| {
                    let drag = {
                        let mut v = this.viz.borrow_mut();
                        // Only the bar the press started on; where the pointer let
                        // go, if it travelled far enough.
                        if v.press.is_none_or(|(p, _)| p != id) {
                            return;
                        }
                        let drag = v.drag_target(ev.position.x).or(v.drag);
                        v.press = None;
                        v.drag = None;
                        drag
                    };
                    if let Some(f) = drag
                        && len_ms > 0
                    {
                        this.transport(Transport::SetPosition((f as f64 * len_ms as f64) as u64), cx);
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    // In the middle of a drag-to-seek, a right press is part of
                    // it (see `right_in_press`) and the menu stays shut;
                    // otherwise the menu opens.
                    let mut v = this.viz.borrow_mut();
                    if v.press.is_some() {
                        v.right_in_press = true;
                        cx.stop_propagation();
                    }
                }),
            )
            // Right-click: the bar's style and colours.
            .context_menu(move |mut menu, _, cx| {
                let (cur, pal) = menu_weak.upgrade().map(|e| { let v = e.read(cx).viz.borrow(); (v.style, v.palette) }).unwrap_or_default();
                for s in Style::ALL {
                    let w = menu_weak.clone();
                    menu = menu.item(PopupMenuItem::new(s.label()).checked(s == cur).on_click(move |_, _, cx| {
                        w.update(cx, |this, cx| this.set_viz_style(s, cx)).ok();
                    }));
                }
                menu = menu.separator();
                for (i, name) in PALETTES.iter().enumerate() {
                    let w = menu_weak.clone();
                    menu = menu.item(PopupMenuItem::new(format!("{name} colours")).checked(i == pal).on_click(move |_, _, cx| {
                        w.update(cx, |this, cx| this.set_viz_palette(i, cx)).ok();
                    }));
                }
                menu
            })
            .into_any_element()
    }
}

impl Viz {
    /// A release that moved past the drag threshold without a move event
    /// in between still seeks to where it ended.
    fn drag_target(&self, x: Pixels) -> Option<f32> {
        let (_, x0) = self.press?;
        ((f32::from(x) - x0).abs() > DRAG_PX).then(|| self.frac_at(x)).flatten()
    }
}



/// The moving bars of a live style, at `height`.
fn live_body(v: &Viz, t: &Theme, height: f32) -> gpui::AnyElement {
    let st = stops(v.palette, t);
    let bar = |h: f32, color: u32| div().flex_1().h(px(h.max(1.0))).rounded(px(1.0)).bg(rgb(color));
    match v.style {
            Style::Spectrum => div()
                .size_full()
                .flex()
                .items_end()
                .gap(px(1.5))
                .children((0..BARS).map(|i| {
                    let lv = v.spectrum.get(i).copied().unwrap_or(0.0);
                    bar(2.0 + (height - 4.0) * lv, gradient(&st, lv))
                }))
                .into_any_element(),
            Style::Wave => {
                let levels = wave_levels(&v.buf);
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(1.5))
                    .children((0..BARS).map(|i| {
                        bar(2.0 + (height - 2.0) * levels[i], gradient(&st, i as f32 / BARS as f32))
                    }))
                    .into_any_element()
            }
            Style::Meter => {
                let row = |ch: usize| {
                    let (lv, pk) = (v.level[ch], v.peak[ch]);
                    div()
                        .relative()
                        .w_full()
                        .h(px((height - 4.0) / 2.0))
                        .rounded(px(2.0))
                        .bg(rgb(t.line))
                        .child(div().absolute().left_0().top_0().bottom_0().w(gpui::relative(lv)).rounded(px(2.0)).bg(rgb(gradient(&st, lv))))
                        .child(div().absolute().top_0().bottom_0().left(gpui::relative(pk)).w(px(2.0)).bg(rgb(gradient(&st, pk))))
                };
                div().size_full().flex().flex_col().justify_center().gap(px(4.0)).child(row(0)).child(row(1)).into_any_element()
            }
            _ => div().into_any_element(),
    }
}

/// Draws the live styles' moving bars over the app, which is cached beneath
/// it: the ~30 fps animation then repaints this layer alone, not the whole
/// window. It paints only (no input), at the bounds the app's bars recorded.
pub(crate) struct VizLayer {
    pub viz: Rc<std::cell::RefCell<Viz>>,
}

impl gpui::Render for VizLayer {
    fn render(&mut self, _window: &mut gpui::Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // Sample now; what to draw and where is read at paint time, after the
        // app (painted first, beneath) has rendered and laid out this frame.
        {
            let mut v = self.viz.borrow_mut();
            if v.ticking && v.style.live() && !v.live_bars.is_empty() && v.theme.is_some() {
                let stats = v.stats.clone();
                v.sample(stats.as_ref().map(|s| &s.scope));
                v.drawn.set(Some(std::time::Instant::now()));
            }
        }
        let viz = self.viz.clone();
        gpui::canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let v = viz.borrow();
                let Some(t) = v.theme.as_ref().filter(|_| v.style.live()) else { return };
                let bounds = v.bounds.borrow();
                for (id, _) in &v.live_bars {
                    if let Some(b) = bounds.get(id) {
                        paint_live(window, *b, &v, t);
                    }
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

/// Paint a live style's moving bars into `b` (window coordinates, the same
/// space the app's bar recorded), matching `live_body`'s layout.
fn paint_live(window: &mut gpui::Window, b: Bounds<Pixels>, v: &Viz, t: &Theme) {
    use gpui::{fill, point, size};
    let st = stops(v.palette, t);
    let (x0, y0) = (f32::from(b.origin.x), f32::from(b.origin.y));
    let (w, height) = (f32::from(b.size.width), f32::from(b.size.height));
    let gap = 1.5f32;
    let bw = ((w - gap * (BARS as f32 - 1.0)) / BARS as f32).max(0.5);
    let quad = |window: &mut gpui::Window, x: f32, y: f32, qw: f32, qh: f32, color: u32, r: f32| {
        window.paint_quad(fill(Bounds::new(point(px(x), px(y)), size(px(qw), px(qh.max(1.0)))), rgb(color)).corner_radii(px(r)));
    };
    match v.style {
        Style::Spectrum => {
            for i in 0..BARS {
                let lv = v.spectrum.get(i).copied().unwrap_or(0.0);
                let h = (2.0 + (height - 4.0) * lv).max(1.0);
                quad(window, x0 + i as f32 * (bw + gap), y0 + height - h, bw, h, gradient(&st, lv), 1.0);
            }
        }
        Style::Wave => {
            for (i, level) in wave_levels(&v.buf).into_iter().enumerate() {
                let h = (2.0 + (height - 2.0) * level).max(1.0);
                quad(window, x0 + i as f32 * (bw + gap), y0 + (height - h) / 2.0, bw, h, gradient(&st, i as f32 / BARS as f32), 1.0);
            }
        }
        Style::Meter => {
            let rh = (height - 4.0) / 2.0;
            let top = y0 + (height - (2.0 * rh + 4.0)) / 2.0;
            for ch in 0..2 {
                let (lv, pk) = (v.level[ch].clamp(0.0, 1.0), v.peak[ch].clamp(0.0, 1.0));
                let y = top + ch as f32 * (rh + 4.0);
                quad(window, x0, y, w, rh, t.line, 2.0);
                if lv > 0.0 {
                    quad(window, x0, y, w * lv, rh, gradient(&st, lv), 2.0);
                }
                quad(window, x0 + w * pk, y, 2.0, rh, gradient(&st, pk), 0.0);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn waveform_scales_from_the_entire_recent_window() {
        use super::{BARS, FFT, SHORT_FRAMES, wave_levels};
        assert_eq!(wave_levels(&[]), [0.0; BARS]);
        let mut input = vec![0.0; FFT * 2];
        input[0] = 2.0; // Older than the waveform window.
        let start = input.len() - SHORT_FRAMES * 2;
        input[start] = -0.5;
        input[FFT * 2 - 1] = 1.0; // Remainder after the 96 complete slices.
        let levels = wave_levels(&input);
        assert_eq!(levels[0], 0.5);
        assert!(levels[1..].iter().all(|&x| x == 0.0));
        assert_eq!(wave_levels(&[0.04, 0.04])[0], 0.5);
    }

    #[test]
    fn spectrum_reuses_scratch_across_rate_changes_and_silence() {
        use super::{BARS, FFT, Spectrum};
        let mut analyzer = Spectrum::new();
        let stereo = std::array::from_fn(|i| (std::f32::consts::TAU * (i / 2) as f32 / 48.0).sin() * 0.25);
        let first = analyzer.bands(&stereo, 48_000.0);
        let second = analyzer.bands(&stereo, 96_000.0);
        assert_ne!(first, second);
        assert_eq!(second, Spectrum::new().bands(&stereo, 96_000.0));
        assert_eq!(analyzer.bands(&[0.0; FFT * 2], 8_000.0), [0.0; BARS]);
        assert_eq!(analyzer.bands(&stereo, 48_000.0), first);
    }

    #[test]
    fn bass_bars_are_not_steps() {
        // A 70 Hz tone at 44.1 kHz: bars around it rise then fall with no run
        // of identical neighbours (one bin repeated).
        let rate = 44_100.0;
        let stereo: Vec<f32> = (0..super::FFT).flat_map(|i| {
            let v = 0.5 * (std::f32::consts::TAU * 70.0 * i as f32 / rate).sin();
            [v, v]
        }).collect();
        let bands = super::Spectrum::new().bands(stereo.last_chunk().unwrap(), rate);
        let low = &bands[..20];
        let repeats = low.windows(2).filter(|w| (w[0] - w[1]).abs() < 1e-6 && w[0] > 0.0).count();
        assert_eq!(repeats, 0, "{low:?}");
        let peak = low.iter().cloned().fold(0.0f32, f32::max);
        assert!(peak > 0.8, "{low:?}");
    }

    #[test]
    fn fft_finds_a_tone() {
        // 1 kHz at 48 kHz: the spectrum's loudest band contains 1 kHz.
        let n = super::FFT;
        let stereo: Vec<f32> = (0..n).flat_map(|i| {
            let s = (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin() * 0.5;
            [s, s]
        }).collect();
        let bands = super::Spectrum::new().bands(stereo.last_chunk().unwrap(), 48_000.0);
        let top = bands.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        let lo = super::LO_HZ;
        let f0 = lo * (18_000.0f32 / lo).powf(top as f32 / super::BARS as f32);
        let f1 = lo * (18_000.0f32 / lo).powf((top + 1) as f32 / super::BARS as f32);
        assert!(f0 <= 1050.0 && f1 >= 950.0, "loudest band {f0}..{f1} Hz");
        assert!(bands[top] > 0.8);
        assert_eq!(super::gradient(&[0x000000, 0xffffff], 0.0), 0x000000);
        assert_eq!(super::gradient(&[0x000000, 0xffffff], 1.0), 0xffffff);
    }
}
