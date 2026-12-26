//! Startup timings, frame measurements, scroll benchmark and scripted UI actions.
use crate::{Crate, View, mix, mpris::Transport, playlist_add};
use gpui::{Context, Point, Window, px};
use std::time::{Duration, Instant};

/// When the process started, for CRATE_TRACE startup timings.
static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// CRATE_TRACE: print how long after launch a startup step happened.
pub(crate) fn startup_mark(step: &str) {
    if std::env::var_os("CRATE_TRACE").is_some() {
        let ms = T0.get_or_init(Instant::now).elapsed().as_millis();
        eprintln!("[startup] {ms:>5} ms  {step}");
    }
}

pub(crate) fn start_clock() {
    T0.get_or_init(Instant::now);
}

struct Bench {
    started: Option<Instant>,
    last: Option<Instant>,
    intervals: Vec<f64>,
    render_us: Vec<u128>,
    y: f32,
    speed: f32, // px per second
    duration: Duration,
}

pub(crate) struct Diagnostics {
    bench: Option<Bench>,
    last_render_us: u128,
    render_stats: Option<(Vec<u32>, Instant)>,
    test_keys: Option<String>,
    test_search: Option<String>,
}

impl Diagnostics {
    pub(crate) fn new() -> Self {
        let bench = std::env::var("CRATE_BENCH").ok().map(|_| Bench {
            started: None,
            last: None,
            intervals: Vec::new(),
            render_us: Vec::new(),
            y: 0.0,
            speed: 3000.0,
            duration: Duration::from_secs(12),
        });
        Self {
            bench,
            last_render_us: 0,
            render_stats: std::env::var_os("CRATE_RENDER_STATS").map(|_| (Vec::new(), Instant::now())),
            test_keys: std::env::var("CRATE_KEYS").ok(),
            test_search: std::env::var("CRATE_SEARCH").ok(),
        }
    }
    pub(crate) fn record_frame(&mut self, elapsed: Duration) {
        self.last_render_us = elapsed.as_micros();
        // Measurement aid: frames per second and build time, every 5 s.
        if let Some((times, since)) = self.render_stats.as_mut() {
            times.push(self.last_render_us.min(u32::MAX as u128) as u32);
            if since.elapsed() >= Duration::from_secs(5) {
                let mut v = std::mem::take(times);
                v.sort_unstable();
                let n = v.len().max(1);
                let mean = v.iter().map(|&x| x as u64).sum::<u64>() / n as u64;
                let p95 = v.get(n * 95 / 100).copied().unwrap_or(0);
                let max = v.last().copied().unwrap_or(0);
                eprintln!(
                    "[render] {:.1}/s build mean {mean} us p95 {p95} us max {max} us",
                    v.len() as f64 / since.elapsed().as_secs_f64()
                );
                *since = Instant::now();
            }
        }
    }
}
impl Crate {
    pub(crate) fn bench_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diagnostics.bench.is_none() {
            return;
        }
        let render_us = self.diagnostics.last_render_us;
        let cells = self.cells();
        let row_h = self.row_h();
        let Some(b) = self.diagnostics.bench.as_mut() else { return };
        // Wait for the library and the first screen of art before measuring.
        if self.catalog.albums.is_empty() || self.art.len() < 12 {
            window.request_animation_frame();
            return;
        }
        let now = Instant::now();
        if b.started.is_none() {
            b.started = Some(now);
            eprintln!("[crate] bench: scrolling at {} px/s for {:?}", b.speed, b.duration);
        }
        if let Some(last) = b.last {
            let dt = now.duration_since(last);
            b.intervals.push(dt.as_secs_f64() * 1000.0);
            b.render_us.push(render_us);
            b.y += b.speed * dt.as_secs_f32();
        }
        b.last = Some(now);
        let max_y = (cells.div_ceil(self.cols.max(1)) as f32) * row_h;
        if b.y > max_y {
            b.y = 0.0;
        }
        self.scroll.0.borrow().base_handle.set_offset(Point::new(px(0.0), px(-b.y)));

        if now.duration_since(b.started.unwrap()) >= b.duration {
            report(b, self.art.len());
            cx.quit();
            return;
        }
        window.request_animation_frame();
        cx.notify();
    }

    pub(crate) fn run_test_hooks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Test hook: canvas key actions, 1.5 s apart, once the library is in.
        if !self.catalog.albums.is_empty()
            && let Some(keys) = self.diagnostics.test_keys.take()
        {
            cx.spawn_in(window, async move |this, cx| {
                for k in keys.split(',').map(str::trim).map(String::from).collect::<Vec<_>>() {
                    cx.background_executor().timer(Duration::from_millis(1500)).await;
                    let ok = this.update_in(cx, |this, window, cx| {
                        match k.as_str() {
                            k if k.starts_with("sel:") => {
                                this.ui.selection.push(k[4..].to_string());
                                cx.notify();
                            }
                            "plnew" => {
                                let (name, keys) = (this.selection_playlist_name(), this.ui.selection.clone());
                                this.start_naming(playlist_add::NameFor::Albums(keys), name, window, cx);
                            }
                            "smart" => {
                                let query = this.filter_query();
                                let name = this.smart_playlist_name();
                                this.start_naming(playlist_add::NameFor::Smart(query), name, window, cx);
                            }
                            "commit" => this.commit_naming(cx),
                            k if k.starts_with("autoeq:") => {
                                if this.autoeq_picker.is_none() {
                                    this.toggle_autoeq_picker(window, cx);
                                }
                                if let Some(p) = &this.autoeq_picker {
                                    let q = k[7..].to_string();
                                    p.input.update(cx, |s, cx| s.set_value(q, window, cx));
                                }
                            }
                            k if k.starts_with("autoeqpick:") => {
                                let i: usize = k[11..].parse().unwrap_or(0);
                                if let Some(e) = this.autoeq_picker.as_ref().and_then(|p| p.results.get(i).cloned()) {
                                    this.pick_autoeq(e, window, cx);
                                }
                            }
                            k if k.starts_with("plnewkey:") => {
                                this.start_naming(playlist_add::NameFor::Albums(vec![k[9..].to_string()]), "Crate test".into(), window, cx)
                            }
                            k if k.starts_with("pladdkey:") => {
                                if let Some((pl, key)) = k[9..].split_once(':') {
                                    this.add_items_to_playlist(vec![key.to_string()], pl.to_string(), "test".into(), cx);
                                }
                            }
                            k if k.starts_with("plopen:") => this.open_playlist(k[7..].to_string(), "test".into(), cx),
                            k if k.starts_with("plplay:") => this.play_playlist_from(k[7..].parse().unwrap_or(0), false, cx),
                            k if k.starts_with("plrename:") => {
                                if let View::Playlist { key, .. } = &this.view {
                                    let key = key.clone();
                                    this.start_naming(playlist_add::NameFor::Rename(key), k[9..].to_string(), window, cx);
                                }
                            }
                            "pldel" => {
                                if let View::Playlist { key, title, .. } = &this.view {
                                    let (k, t) = (key.clone(), title.clone());
                                    this.delete_playlist_clicked(k, t, cx);
                                }
                            }
                            k if k.starts_with("plrm:") => this.remove_playlist_row(k[5..].parse().unwrap_or(0), cx),
                            // plmove:FROM:TO — move row FROM to position TO (0-based).
                            k if k.starts_with("plmove:") => {
                                let mut it = k[7..].split(':').map(|v| v.parse::<usize>().unwrap_or(0));
                                let (f, t) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
                                this.move_playlist_row(f, t, cx);
                            }
                            k if k.starts_with("pladd:") => this.add_selection_to_playlist(k[6..].to_string(), "test".into(), cx),
                            "np" => this.open_now_playing(None, cx),
                            "queue" => this.open_queue(cx),
                            k if k.starts_with("qrm:") => this.remove_upcoming(k[4..].parse().unwrap_or(0), cx),
                            k if k.starts_with("qmv:") => {
                                let mut it = k[4..].split(':').map(|v| v.parse::<usize>().unwrap_or(0));
                                let (f, t) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
                                this.move_upcoming(f, t, cx);
                            }
                            "qclear" => this.clear_upcoming(cx),
                            "qstop" => this.toggle_stop_after(false, cx),
                            "qstopalbum" => this.toggle_stop_after(true, cx),
                            "lyrics" => {
                                this.ui.np_lyrics = !this.ui.np_lyrics;
                                cx.notify();
                            }
                            "j" => this.move_cursor(1, cx),
                            "k" => this.move_cursor(-1, cx),
                            "enter" => this.activate_cursor(cx),
                            "x" => this.toggle_cursor_mark(cx),
                            "r" => this.radio_from_selection(cx),
                            "reroll" => this.reroll_sonic_path(cx),
                            "mix" => {
                                if let View::Artist { key, name, .. } = &this.view {
                                    let (k, n) = (key.clone(), name.clone());
                                    this.build_artist_mix(k, n, cx);
                                }
                            }
                            k if k.starts_with("mixopen:") => {
                                let key = k[8..].to_string();
                                this.open_mix(format!("artist:{key}"), "Test Mix".into(), String::new(), mix::MixSource::Radio(key), cx);
                            }
                            k if k.starts_with("mixplay:") => {
                                if let View::Mix { id } = &this.view {
                                    let id = id.clone();
                                    this.play_mix_from(&id, k[8..].parse().unwrap_or(0), cx);
                                }
                            }
                            k if k.starts_with("mixsave:") => {
                                if let View::Mix { id } = &this.view {
                                    let id = id.clone();
                                    this.save_as_playlist(Some(&id), k[8..].to_string(), window, cx);
                                }
                            }
                            "bottom" => {
                                if matches!(this.view, View::Mix { .. }) {
                                    this.mix_scroll.scroll_to_end();
                                } else if matches!(this.view, View::Soon("playlists" | "offline" | "tracks" | "history")) {
                                    this.page_list_scroll.scroll_to_bottom();
                                } else {
                                    this.page_scroll.scroll_to_bottom();
                                }
                                this.settings_scroll.scroll_to_bottom();
                                cx.notify();
                            }
                            k if k.starts_with("next:") || k.starts_with("queue:") => {
                                let (next, key) =
                                    k.split_once(':').map(|(a, b)| (a == "next", b.to_string())).unwrap_or((false, String::new()));
                                if let Some(album) = this.catalog.albums.iter().find(|a| a.rating_key == key).cloned() {
                                    let label = album.title.clone();
                                    this.with_tracks(album, cx, move |this, _a, tracks, cx| this.enqueue(tracks, next, label, cx));
                                }
                            }
                            k if k.starts_with("seek:") => {
                                if let Ok(ms) = k[5..].parse() {
                                    this.transport(Transport::SetPosition(ms), cx);
                                }
                            }
                            k if k.starts_with("play:") => {
                                if let Some(ix) = this.catalog.albums.iter().position(|a| a.rating_key == k[5..]) {
                                    this.play_album(ix, cx);
                                }
                            }
                            "pause" => this.transport(Transport::Pause, cx),
                            "play" => this.transport(Transport::Play, cx),
                            "shuffle" => this.toggle_shuffle(cx),
                            "repeat" => this.cycle_repeat(cx),
                            "next" => this.transport(Transport::Next, cx),
                            "stop" => this.transport(Transport::Stop, cx),
                            _ => eprintln!("[crate] CRATE_KEYS: unknown {k}"),
                        }
                        eprintln!("[crate] key {k}: cursor {:?} selection {}", this.ui.cursor, this.ui.selection.len());
                        if std::env::var_os("CRATE_TRACE").is_some()
                            && let Some(p) = &this.sonic.path
                        {
                            eprintln!(
                                "[crate] sonic path: {:?}",
                                p.iter().map(|t| t.title.chars().take(12).collect::<String>()).collect::<Vec<_>>()
                            );
                        }
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        // Test hook: open the palette with a query once the library is in.
        if !self.catalog.albums.is_empty()
            && let Some(q) = self.diagnostics.test_search.take()
        {
            self.search.update(cx, |s, cx| s.set_value(q.clone(), window, cx));
            self.open_palette(window, cx);
            self.on_search_change(q, cx);
        }
    }
}
fn report(b: &Bench, art_loaded: usize) {
    let mut v = b.intervals.clone();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| v[((v.len() as f64 - 1.0) * p).round() as usize];
    let secs = b.intervals.iter().sum::<f64>() / 1000.0;
    let budget = 1000.0 / 120.0;
    let missed = v.iter().filter(|&&d| d > budget * 1.5).count();
    let mut r = b.render_us.clone();
    r.sort();
    let rp = |p: f64| r[((r.len() as f64 - 1.0) * p).round() as usize];
    println!(
        "BENCH frames={} fps={:.1} interval_ms p50={:.2} p95={:.2} p99={:.2} max={:.2} \
         over_1.5x_120hz_budget={} ({:.2}%) render_us p50={} p99={} max={} art_loaded={}",
        v.len(),
        v.len() as f64 / secs,
        pct(0.50),
        pct(0.95),
        pct(0.99),
        v.last().unwrap(),
        missed,
        100.0 * missed as f64 / v.len() as f64,
        rp(0.5),
        rp(0.99),
        r.last().unwrap(),
        art_loaded
    );
}
