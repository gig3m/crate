//! Command line, sign-in, server selection and window lifecycle.
use super::*;
use gpui::{Bounds, WindowBounds, WindowOptions, size};
use services::Services;

fn load_fonts(cx: &mut App) {
    // Static Inter weights: GPUI on Linux renders a variable font at one weight.
    cx.text_system()
        .add_fonts(vec![
            std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Regular.ttf").as_slice()),
            std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Medium.ttf").as_slice()),
            std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/Inter-SemiBold.ttf").as_slice()),
            std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Bold.ttf").as_slice()),
        ])
        .expect("bundled fonts");
}

/// No account yet: the sign-in window. It relaunches Crate when done.
fn run_setup(rt: tokio::runtime::Runtime) {
    let handle = rt.handle().clone();
    std::thread::spawn(move || rt.block_on(std::future::pending::<()>()));
    gpui_platform::application().with_assets(icons::Icons).run(move |cx: &mut App| {
        gpui_component::init(cx);
        load_fonts(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let (t, _) = Theme::load(theme::saved_mode());
        apply_component_theme(&t, None, cx);
        let bounds = Bounds::centered(None, size(px(760.0), px(560.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Test runs set CRATE_APP_ID so a window rule can keep them off the
                // desktop being worked in.
                app_id: Some(std::env::var("CRATE_APP_ID").unwrap_or_else(|_| "crate".into())),
                titlebar: Some(gpui::TitlebarOptions { title: Some("Crate — sign in".into()), ..Default::default() }),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| setup::Setup::new(window, cx, handle.clone()));
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            },
        )
        .unwrap();
        cx.activate(true);
    });
}

pub(crate) fn run() {
    diagnostics::start_clock();
    // Answer these before anything starts (no window, no cache work).
    let first = std::env::args().nth(1);
    match first.as_deref() {
        Some("--version" | "-V") => {
            println!("crate-player {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--help" | "-h") => {
            println!(
                "Crate {}: a Plex, Jellyfin and local music player.\n\nUsage: crate-player [option]\n\n  (none)            open Crate\n  --sources         manage music sources\n  --sign-out        forget the saved Plex sign-in\n  --import-env      save PLEX_URL, PLEX_TOKEN and PLEX_SECTION from the environment as the sign-in\n  --import-legacy   copy old pins and queue to the saved sign-in without overwriting\n  --check-servers   list the servers the plex.tv token in PLEX_TOKEN can reach\n  --version         print the version\n  --help            this help",
                env!("CARGO_PKG_VERSION")
            );
            return;
        }
        _ => {}
    }
    if let Some(a) = std::env::args().skip(1).find(|a| {
        a.starts_with('-')
            && !matches!(a.as_str(), "--sources" | "--sign-out" | "--import-env" | "--check-servers" | "--refresh-server" | "--import-legacy")
    }) {
        eprintln!("crate-player: unknown option {a} (see --help)");
        std::process::exit(2);
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,zbus=warn")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    macro_rules! cli_error {
        ($($arg:tt)*) => {{
            eprintln!($($arg)*);
            std::process::exit(1)
        }};
    }
    if args.iter().any(|a| a == "--import-legacy") {
        if args.len() != 1 || !instance::acquire() {
            cli_error!("Close Crate and run --import-legacy by itself");
        }
        if let Err(e) = account::import_legacy() {
            cli_error!("Couldn't import old pins or queue: {e:#}");
        }
        return;
    }
    if args.iter().any(|a| a == "--sign-out") {
        match account::remove() {
            Ok(()) if account::from_env().is_some() => {
                println!("Removed the saved sign-in, but PLEX_TOKEN/PLEX_URL/PLEX_SECTION in this environment still sign Crate in.")
            }
            Ok(()) => println!("Signed out: Crate will show its sign-in screen next launch."),
            Err(e) => cli_error!("couldn't remove the account: {e}"),
        }
        return;
    }
    if args.iter().any(|a| a == "--import-env") {
        // Save PLEX_URL / PLEX_TOKEN / PLEX_SECTION from the environment as
        // Crate's own sign-in (the token is never printed).
        match account::from_env() {
            Some(a) => match account::save(&a) {
                Ok(()) => println!("Saved the Plex sign-in for {} (library {}).", a.url, a.section),
                Err(e) => cli_error!("couldn't save: {e:#}"),
            },
            None => cli_error!("--import-env needs PLEX_TOKEN, PLEX_URL and PLEX_SECTION in the environment"),
        }
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    if args.iter().any(|a| a == "--check-servers") {
        // Diagnostic: what sign-in would pick for the plex.tv token in PLEX_TOKEN (not printed).
        let Some(token) = std::env::var("PLEX_TOKEN").ok().filter(|t| !t.is_empty()) else {
            cli_error!("--check-servers needs PLEX_TOKEN");
        };
        rt.block_on(async {
            let http = account::http_client();
            match account::servers(&http, &token).await {
                Ok(list) => {
                    let mut failed = false;
                    for s in list {
                        match account::pick_connection(&http, &s).await {
                            Ok((url, sections)) => println!("{}: {url} music libraries {:?}", s.name, sections),
                            Err(e) => {
                                failed = true;
                                eprintln!("{}: {e:#}", s.name);
                            }
                        }
                    }
                    if failed {
                        std::process::exit(1);
                    }
                }
                Err(e) => cli_error!("servers: {e:#}"),
            }
        });
        return;
    }
    if args.iter().any(|a| a == "--refresh-server") {
        // Fill in the stored account's server id and addresses from plex.tv
        // (needed for finding the server again on another network).
        let Some(mut a) = account::stored() else {
            cli_error!("no saved sign-in");
        };
        rt.block_on(async {
            let http = account::http_client();
            match account::servers(&http, &a.token).await {
                Ok(list) => {
                    // The saved machine id, else the id the saved URL reports,
                    // else the only server this token belongs to; never a name.
                    let probed: Option<String> = async {
                        let v: serde_json::Value = http
                            .get(format!("{}/identity", a.url))
                            .header("Accept", "application/json")
                            .send()
                            .await
                            .ok()?
                            .json()
                            .await
                            .ok()?;
                        v["MediaContainer"]["machineIdentifier"].as_str().map(String::from)
                    }
                    .await;
                    let want = if a.server_id.is_empty() { probed } else { Some(a.server_id.clone()) };
                    let by_token: Vec<_> = list.iter().filter(|s| s.token == a.token).collect();
                    let pick = match want {
                        Some(id) => list.iter().find(|s| s.id == id),
                        None if by_token.len() == 1 => Some(by_token[0]),
                        None => None,
                    };
                    match pick {
                        Some(s) => {
                            let old = a.clone();
                            a.remember(s);
                            match account::save_if_current(&old, &a) {
                                Ok(()) => println!("Saved {} addresses for {}.", a.connections.len(), a.server),
                                Err(e) => cli_error!("couldn't save: {e:#}"),
                            }
                        }
                        None => cli_error!("can't tell which server {} is (no saved id or unique token match)", a.url),
                    }
                }
                Err(e) => cli_error!("servers: {e:#}"),
            }
        });
        return;
    }
    startup_mark("runtime up");
    let cfg = providers::Config::load().unwrap_or_else(|e| cli_error!("Music sources: {e}"));
    let account = account::load();
    if args.iter().any(|a| a == "--sources") || (account.is_none() && cfg.sources.is_empty()) {
        run_setup(rt);
        return;
    }
    let has_plex = account.is_some();
    let acct = account.unwrap_or_else(|| account::Account {
        url: "offline://crate".into(), server_id: "local-sources".into(),
        section: "music".into(), ..Default::default()
    });
    // One Crate at a time: a second launch raises the first and exits.
    if !instance::acquire() {
        instance::hand_off();
        return;
    }
    // The track cache: make sure it exists (a missing folder fails every
    // stream), and keep it under its cap, now and every half hour.
    {
        let dir = plex::audio_cache_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("[crate] couldn't create {}: {e}", dir.display());
        }
        let _ = std::thread::Builder::new().name("cache-prune".into()).spawn(move || {
            loop {
                let (n, bytes) = plex::prune_audio_cache(&dir, plex::AUDIO_CACHE_MAX);
                if n > 0 {
                    eprintln!("[crate] cache: removed {n} files ({:.1} GiB)", bytes as f64 / (1u64 << 30) as f64);
                }
                std::thread::sleep(std::time::Duration::from_secs(1800));
            }
        });
    }
    let (transport_tx, transport_rx) = mpsc::unbounded_channel::<Transport>();
    instance::listen(transport_tx.clone());
    // Offline files are scoped by the address the account was saved with,
    // not whichever one answers this session.
    account::init_scope(&acct, &cfg.namespace());
    let library = plex::LibraryCache::preload(rt.handle());
    let saved_url = acct.url.clone();
    startup_mark("account loaded");
    let acct = if has_plex { rt.block_on(account::ensure_reachable(acct)) } else { acct };
    startup_mark("server reachable");
    let (base, token, section) = (acct.url.clone(), acct.token.clone(), acct.section.clone());
    let mut client = plex::Client::new(base, token);
    if cfg.namespace().is_empty() {
        offline::set_scope(&acct.server_id, &saved_url);
    } else {
        offline::set_scope(&format!("multi-{}", account::scope()), "multi");
    }
    if !cfg.sources.is_empty() {
        client.sources = Some(providers::Library::open(cfg, has_plex).unwrap_or_else(|e| cli_error!("Music catalog: {e}")));
    }
    let remote = rt.block_on(is_remote(&acct));
    if std::env::var_os("CRATE_TRACE").is_some() {
        eprintln!("[crate] {} -> {}", acct.url, if remote { "remote" } else { "local" });
    }
    let services = Services::start(rt, client, section, remote, transport_tx, transport_rx, library);
    open_player(services);
}

async fn is_remote(acct: &account::Account) -> bool {
    // Remote when the address in use is one Plex lists as not local (or a
    // relay), unless its host resolves to a private or Tailscale IP (e.g.
    // a name like plex.example.com on a tailnet): LAN and tailnet links are treated as
    // fast enough for direct play, even though a tailnet path may cross the
    // internet. Relays always stay remote.
    // An address Plex doesn't list (PLEX_URL) counts as local.
    // CRATE_REMOTE=1/0 overrides, for testing.
    match std::env::var("CRATE_REMOTE").ok().as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => match acct.connections.iter().find(|c| c.uri == acct.url) {
            Some(c) if c.relay => true,
            Some(c) if !c.local => !account::resolves_private(&acct.url).await,
            _ => false,
        },
    }
}

// One bounded probe at a time. Keep the offline queue and library intact.
fn retry_connection(cx: &mut Context<Crate>) {
    cx.spawn(async move |this, cx| {
        let mut seconds = 5;
        loop {
            cx.background_executor().timer(std::time::Duration::from_secs(seconds)).await;
            seconds = (seconds * 2).min(60);
            let attempt = plex_call(|_| async {
                let Some(saved) = account::load() else { return Ok(None) };
                let Some(acct) = account::probe_saved(&saved, account::plex_scope()).await else { return Ok(None) };
                let remote = is_remote(&acct).await;
                Ok((account::load().as_ref() == Some(&saved)).then_some((acct, remote)))
            });
            let Ok(Ok(Some((acct, remote)))) = attempt.await else { continue };
            this.update(cx, |this, cx| {
                let _ = REMOTE.set(remote);
                this.plex.connect(acct.url, acct.token);
                this.server_down_until = None;
                this.request_queue_stats(cx);
                if let View::Album { ix, .. } = this.view
                    && let Some(album) = this.album(ix)
                {
                    this.request_album_detail(album.rating_key.clone(), cx);
                }
                this.sync_upcoming();
                this.pump_offline(cx);
                this.reload_library();
                this.load_home(cx);
                let pending = this.art.take_pending();
                this.request_queue_art();
                for thumb in pending {
                    this.request_thumb(&thumb);
                }
                this.say("Plex reconnected");
                cx.notify();
            }).ok();
            break;
        }
    }).detach();
}

fn restore_session(window: &mut Window, cx: &mut Context<Crate>, services: Services) -> Crate {
    let mut c = Crate::new(window, cx, services);
    startup_mark("app state built");
    if c.plex.has_plex() && c.plex.endpoint().is_none() {
        retry_connection(cx);
    }
    c.check_saved_output(cx);
    c.load_home(cx);
    c.restore_resume(cx);
    let (pins, unknown, problem) = pins::load();
    (c.pins, c.pins_unknown) = (pins, unknown);
    if let Some(p) = problem {
        c.pins_locked = p.contains("won't be saved");
        c.say(p);
    }
    // Pinned items' art for the sidebar.
    for th in c.pins.iter().map(|p| p.thumb.clone()).collect::<Vec<_>>() {
        c.request_thumb(&th);
    }
    startup_mark("resume and pins");
    // Home goes stale in a long session: refresh it when the
    // window comes back after ten minutes or more.
    cx.observe_window_activation(window, |this: &mut Crate, window, cx| {
        if window.is_window_active() {
            this.refresh_stale_catalog();
            if this.refresh.due() {
                this.load_home(cx);
            }
        }
    })
    .detach();
    c
}

fn open_player(services: Services) {
    startup_mark("before gpui");
    gpui_platform::application().with_assets(icons::Icons).run(move |cx: &mut App| {
        startup_mark("gpui running");
        gpui_component::init(cx);
        // Closing the window quits (so the on-quit report goes out).
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        load_fonts(cx);
        cx.bind_keys([
            gpui::KeyBinding::new("space", PlayPause, Some("Crate && !Input")),
            gpui::KeyBinding::new("n", NextTrack, Some("Crate && !Input")),
            gpui::KeyBinding::new("p", PrevTrack, Some("Crate && !Input")),
            gpui::KeyBinding::new("right", SeekForward, Some("Crate && !Input")),
            gpui::KeyBinding::new("left", SeekBack, Some("Crate && !Input")),
            gpui::KeyBinding::new("escape", Back, Some("Crate && !Input")),
            gpui::KeyBinding::new("f", ToggleNowPlaying, Some("Crate && !Input")),
            gpui::KeyBinding::new("g h", GoHome, Some("Crate && !Input")),
            gpui::KeyBinding::new("g s", GoStations, Some("Crate && !Input")),
            gpui::KeyBinding::new("l", ShowLyrics, Some("Crate && !Input")),
            gpui::KeyBinding::new("=", VolumeUp, Some("Crate && !Input")),
            gpui::KeyBinding::new("-", VolumeDown, Some("Crate && !Input")),
            gpui::KeyBinding::new("q", ShowQueue, Some("Crate && !Input")),
            gpui::KeyBinding::new("j", CursorNext, Some("Crate && !Input")),
            gpui::KeyBinding::new("k", CursorPrev, Some("Crate && !Input")),
            gpui::KeyBinding::new("enter", ActivateCursor, Some("Crate && !Input")),
            gpui::KeyBinding::new("x", MarkCursor, Some("Crate && !Input")),
            gpui::KeyBinding::new("r", RadioFromSelection, Some("Crate && !Input")),
            gpui::KeyBinding::new("1", Rate1, Some("Crate && !Input")),
            gpui::KeyBinding::new("2", Rate2, Some("Crate && !Input")),
            gpui::KeyBinding::new("3", Rate3, Some("Crate && !Input")),
            gpui::KeyBinding::new("4", Rate4, Some("Crate && !Input")),
            gpui::KeyBinding::new("5", Rate5, Some("Crate && !Input")),
            // gpui-component binds tab to IndentInline in its Input; bound later at
            // the same depth, this wins inside the palette's search box.
            gpui::KeyBinding::new("tab", PaletteRadio, Some("Palette > Input")),
            gpui::KeyBinding::new("ctrl-k", FocusSearch, Some("Crate")),
        ]);
        startup_mark("fonts and keys");
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Test runs set CRATE_APP_ID so a window rule can keep them off the
                // desktop being worked in.
                app_id: Some(std::env::var("CRATE_APP_ID").unwrap_or_else(|_| "crate".into())),
                titlebar: Some(gpui::TitlebarOptions { title: Some("Crate".into()), ..Default::default() }),
                ..Default::default()
            },
            move |window, cx| {
                startup_mark("window created");
                let view = cx.new(|cx| restore_session(window, cx, services));
                // The app, cached, with the live visualizer layer above it:
                // the animation repaints only the layer.
                let layer = cx.new(|cx| viz::VizLayer { viz: view.read(cx).viz.clone() });
                view.update(cx, |c, _| c.viz_layer = Some(layer.clone()));
                let shell = cx.new(|_| Shell { app: view, layer });
                cx.new(|cx| gpui_component::Root::new(shell, window, cx))
            },
        )
        .unwrap();
        startup_mark("window opened");
        cx.activate(true);
    });
}

/// The window's content: the app, cached, under the live visualizer layer.
struct Shell {
    app: Entity<Crate>,
    layer: Entity<viz::VizLayer>,
}

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().relative().child(self.app.clone().cached(gpui::StyleRefinement::default().size_full())).child(self.layer.clone())
    }
}
