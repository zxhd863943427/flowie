//! Desktop application host (`macOS`, `Windows`, `Linux`).
//! Owns the window lifecycle, single-instance lock, desktop system tray, URL opening, and shutdown flush.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use flowie_core::{images::ImageDir, Tree, ROOT};
use flowie_doc::Workspace;
use gpui::{
    point, px, size, App, AppContext, Bounds, Entity, Pixels, QuitMode, Size, Subscription, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowDecorations, WindowHandle, WindowKind, WindowOptions,
};

use crate::command_schema::DispatchTarget;
use crate::commands::keymap::KeymapEngine;
use crate::commands::{builtin::register_builtins, install_commands, CommandRegistry};
use crate::components;
use crate::config::ConfigEvent;
#[cfg(feature = "debug-api")]
use crate::debug_api::shots;
use crate::i18n::{self, t};
use crate::overlays::quick_capture::{QuickCaptureEvent, QuickCapturePanel, PANEL_H, PANEL_W};
use crate::platform::desktop::hotkey::{active_display_id, CaptureOrigin, GlobalHotkey, HotkeyEvent};
use crate::platform::desktop::tray::{Tray, TrayEvent, TrayLabels};
use crate::platform::{self, desktop, Os};
use crate::services::file_service::FileService;
use crate::share::{is_package, path_from_url};
use crate::shell::agent_tools::start_agent;
use crate::shell::app_shell::AppShell;
use crate::ui::theme::ActiveTheme;
use crate::{agent, Assets};

/// The outline database: `FLOWIE_DB`, or `flowie.sqlite` in the platform's data folder.
pub fn data_path() -> PathBuf {
    match std::env::var_os("FLOWIE_DB") {
        Some(p) => PathBuf::from(p),
        None => desktop::data_dir().join("flowie.sqlite"),
    }
}

#[derive(Clone)]
struct WindowHost {
    shell: Entity<AppShell>,
    window: Rc<RefCell<Option<WindowHandle<AppShell>>>>,
    default_size: Size<Pixels>,
    min_size: Size<Pixels>,
}

impl WindowHost {
    fn is_open(&self, cx: &App) -> bool {
        self.window.borrow().is_some_and(|h| h.read(cx).is_ok())
    }

    fn is_active(&self, cx: &mut App) -> bool {
        self.window.borrow().and_then(|h| h.update(cx, |_, w, _| w.is_window_active()).ok()).unwrap_or(false)
    }

    fn open(&self, focus: bool, cx: &mut App) -> Option<WindowHandle<AppShell>> {
        if let Some(existing) = *self.window.borrow() {
            if existing
                .update(cx, |_, window, cx| {
                    if focus {
                        cx.activate(true);
                        window.activate_window();
                    }
                })
                .is_ok()
            {
                return Some(existing);
            }
            *self.window.borrow_mut() = None;
        }
        #[cfg(feature = "debug-api")]
        let ignore_saved_bounds = crate::debug_api::is_shot_session() || std::env::var_os("FLOWIE_WINDOW_SIZE").is_some();
        #[cfg(not(feature = "debug-api"))]
        let ignore_saved_bounds = false;
        let saved = if ignore_saved_bounds {
            None
        } else {
            self.shell.read(cx).window_state.place().and_then(|place| place.open_at(self.min_size, cx))
        };
        let (display_id, window_bounds) =
            saved.map_or_else(|| (None, WindowBounds::Windowed(Bounds::centered(None, self.default_size, cx))), |(d, b)| (Some(d), b));
        let shell = self.shell.clone();
        let handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(window_bounds),
                    display_id,
                    titlebar: Some(TitlebarOptions { title: Some("Flowie".into()), ..Default::default() }),
                    window_min_size: Some(self.min_size),
                    app_id: Some("flowie.spokey.cn".into()),
                    window_decorations: Some(gpui::WindowDecorations::Server),
                    focus,
                    ..Default::default()
                },
                move |_, _| shell,
            )
            .ok()?;
        *self.window.borrow_mut() = Some(handle);
        let window_slot = Rc::clone(&self.window);
        handle
            .update(cx, |s, window, cx| {
                s.attach_window(window, cx);
                let weak = cx.weak_entity();
                window.on_window_should_close(cx, move |window, cx| {
                    let close = weak.update(cx, |s, cx| s.handle_window_close(window, cx)).unwrap_or(true);
                    if close {
                        *window_slot.borrow_mut() = None;
                    }
                    close
                });
            })
            .ok();
        if focus {
            cx.activate(true);
        }
        Some(handle)
    }

    fn close_window(&self, capture: &CaptureWindowHost, cx: &mut App) {
        if let Some(cap) = *capture.window.borrow() {
            let active = cap.update(cx, |_, w, _| w.is_window_active()).unwrap_or(false);
            if active {
                capture.dismiss(true, cx);
                return;
            }
        }
        let Some(handle) = *self.window.borrow() else { return };
        let window_slot = Rc::clone(&self.window);
        let _ = handle.update(cx, |shell, window, cx| {
            if shell.handle_window_close(window, cx) {
                *window_slot.borrow_mut() = None;
                window.remove_window();
            }
        });
    }

    fn quit(&self, capture: &CaptureWindowHost, cx: &mut App) {
        capture.close_without_restore(cx);
        if let Some(handle) = *self.window.borrow() {
            let window_slot = Rc::clone(&self.window);
            if handle
                .update(cx, |shell, window, cx| {
                    if shell.request_quit(window, cx) {
                        *window_slot.borrow_mut() = None;
                        cx.quit();
                    }
                })
                .is_ok()
            {
                return;
            }
            *self.window.borrow_mut() = None;
        }
        if self.shell.update(cx, |shell, cx| shell.flush(cx)).is_ok() {
            cx.quit();
        } else if let Some(handle) = self.open(true, cx) {
            let _ = handle.update(cx, |shell, window, cx| {
                if shell.request_quit(window, cx) {
                    cx.quit();
                }
            });
        }
    }
}

#[derive(Clone)]
struct CaptureWindowHost {
    shell: Entity<AppShell>,
    main_host: WindowHost,
    window: Rc<RefCell<Option<WindowHandle<QuickCapturePanel>>>>,
    origin: Rc<RefCell<CaptureOrigin>>,
    panel_subs: Rc<RefCell<Vec<Subscription>>>,
}

impl CaptureWindowHost {
    fn new(shell: Entity<AppShell>, main_host: WindowHost) -> Self {
        Self {
            shell,
            main_host,
            window: Rc::new(RefCell::new(None)),
            origin: Rc::new(RefCell::new(CaptureOrigin::None)),
            panel_subs: Rc::new(RefCell::new(Vec::new())),
        }
    }

    fn is_open(&self, cx: &App) -> bool {
        self.window.borrow().is_some_and(|h| h.read(cx).is_ok())
    }

    fn toggle(&self, cx: &mut App) {
        if let Some(existing) = *self.window.borrow() {
            match existing.update(cx, |_, w, _| w.is_window_active()) {
                Ok(true) => {
                    self.dismiss(true, cx);
                    return;
                }
                Ok(false) => {
                    let _ = existing.update(cx, |panel, window, cx| {
                        cx.activate(true);
                        window.activate_window();
                        panel.focus_initial(window, cx);
                    });
                    return;
                }
                Err(_) => {
                    *self.window.borrow_mut() = None;
                }
            }
        }
        self.open(cx);
    }

    fn open(&self, cx: &mut App) {
        if self.is_open(cx) {
            self.toggle(cx);
            return;
        }
        let main_active = self.main_host.is_active(cx);
        *self.origin.borrow_mut() = CaptureOrigin::snapshot(main_active);

        let k = cx.theme().ui_scale;
        let inset = if platform::OS == Os::Linux { 20.0 } else { 0.0 };
        let win_size = size(px((PANEL_W * k).round() + inset), px((PANEL_H * k).round() + inset));
        let display_id = active_display_id(cx);
        let display = display_id.and_then(|id| cx.find_display(id)).or_else(|| cx.primary_display());
        let bounds = match display {
            Some(d) => {
                let vis = d.visible_bounds();
                let w = win_size.width.min(vis.size.width);
                let h = win_size.height.min(vis.size.height);
                let x = vis.origin.x + ((vis.size.width - w) * 0.5).max(px(0.));
                let top_offset = (vis.size.height * 0.24).min(px(220.)).max(px(24.));
                let y = (vis.origin.y + top_offset).min((vis.origin.y + vis.size.height - h).max(vis.origin.y));
                Bounds::new(point(x, y), size(w, h))
            }
            None => Bounds::centered(None, win_size, cx),
        };

        let (session, config, draft, load_error) = {
            let s = self.shell.read(cx);
            (s.session.clone(), s.config.clone(), s.quick_capture_draft.clone(), s.load_error.clone())
        };
        let kind = if platform::OS == Os::Linux { WindowKind::Floating } else { WindowKind::PopUp };
        let window_decorations = if platform::OS == Os::Linux { Some(WindowDecorations::Client) } else { None };

        let Ok(handle) = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                display_id,
                titlebar: None,
                window_background: WindowBackgroundAppearance::Transparent,
                focus: true,
                show: true,
                kind,
                is_movable: true,
                is_resizable: false,
                is_minimizable: false,
                app_id: Some("flowie.spokey.cn".into()),
                window_decorations,
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| QuickCapturePanel::new(session, Some(config), draft, load_error, true, window, cx)),
        ) else {
            return;
        };

        *self.window.borrow_mut() = Some(handle);
        self.panel_subs.borrow_mut().clear();

        let cap_for_events = self.clone();
        let cap_for_close = self.clone();
        let window_slot = Rc::clone(&self.window);
        let origin_slot = Rc::clone(&self.origin);
        let subs_slot = Rc::clone(&self.panel_subs);

        let _ = handle.update(cx, |panel, window, cx| {
            desktop::window_frame::hide_popup_border(window);
            let entity = cx.entity();
            let sub_ev = cx.subscribe(&entity, move |_, _, ev: &QuickCaptureEvent, cx| {
                cap_for_events.handle_panel_event(ev.clone(), cx);
            });
            let seen_active = Cell::new(window.is_window_active());
            let sub_act = cx.observe_window_activation(window, move |_, window, _| {
                if window.is_window_active() {
                    seen_active.set(true);
                } else if seen_active.get() {
                    *origin_slot.borrow_mut() = CaptureOrigin::None;
                    *window_slot.borrow_mut() = None;
                    window.remove_window();
                }
            });
            subs_slot.borrow_mut().extend([sub_ev, sub_act]);

            window.on_window_should_close(cx, move |_, cx| {
                *cap_for_close.window.borrow_mut() = None;
                *cap_for_close.origin.borrow_mut() = CaptureOrigin::None;
                let _ = cx;
                true
            });
            panel.focus_initial(window, cx);
        });
        cx.activate(true);
        let _ = handle.update(cx, |panel, window, cx| {
            window.activate_window();
            panel.focus_initial(window, cx);
        });
    }

    fn handle_panel_event(&self, event: QuickCaptureEvent, cx: &mut App) {
        match event {
            QuickCaptureEvent::Saved { toast, .. } => {
                if let Some(msg) = toast {
                    self.shell.update(cx, |s, cx| s.show_toast(msg, cx));
                }
                let this = self.clone();
                cx.defer(move |cx| this.dismiss(true, cx));
            }
            QuickCaptureEvent::SaveAndOpen { outcome, toast } => {
                let this = self.clone();
                cx.defer(move |cx| {
                    this.close_without_restore(cx);
                    let _ = this.main_host.open(true, cx);
                    this.shell.update(cx, |s, cx| {
                        if let Some(msg) = toast {
                            s.show_toast(msg, cx);
                        }
                        s.reveal_captured_node(outcome.parent, outcome.first, cx);
                    });
                });
            }
            QuickCaptureEvent::OpenMainWindow => {
                let this = self.clone();
                cx.defer(move |cx| {
                    this.close_without_restore(cx);
                    let _ = this.main_host.open(true, cx);
                });
            }
            QuickCaptureEvent::Dismiss => {
                let this = self.clone();
                cx.defer(move |cx| this.dismiss(true, cx));
            }
        }
    }

    fn close_without_restore(&self, cx: &mut App) {
        *self.origin.borrow_mut() = CaptureOrigin::None;
        self.panel_subs.borrow_mut().clear();
        if let Some(handle) = self.window.borrow_mut().take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    fn dismiss(&self, restore_focus: bool, cx: &mut App) {
        let origin = std::mem::replace(&mut *self.origin.borrow_mut(), CaptureOrigin::None);
        self.panel_subs.borrow_mut().clear();
        if let Some(handle) = self.window.borrow_mut().take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        if !restore_focus {
            return;
        }
        let main_visible = self.main_host.is_open(cx);
        if origin.restore_external(main_visible, cx) {
            if let Some(main) = *self.main_host.window.borrow() {
                let _ = main.update(cx, |_, window, _| window.activate_window());
            }
        }
    }
}

fn stress_tree(n: usize) -> Tree {
    let mut t = Tree::new();
    let words = ["alpha", "beta", "gamma", "delta", "研究", "笔记", "#todo", "@sam", "$x^2$", "**bold**"];
    let mut parents = vec![ROOT];
    for i in 0..n {
        let depth_parent = parents[(i * 7) % parents.len()];
        let text = format!("Item {i} {} {} {}", words[i % 10], words[(i / 10) % 10], words[(i / 100) % 10]);
        let idx = t.children(depth_parent).len();
        let id = t.create_at(depth_parent, idx, &text);
        if i % 5 == 0 && parents.len() < 2000 {
            parents.push(id);
        }
    }
    t.take_journal();
    t.take_dirty();
    t
}

#[cfg(feature = "debug-api")]
const CLI_USAGE: &str = r#"Usage: flowie [OPTIONS] [PACKAGE.flowie]
       flowie <COMMAND> [ARGS...]

Commands:
  mcp           Run the MCP stdio server against the local outline database
  shot          Capture a headless or live UI screenshot
  bench-ui      Run the headless UI frame-pacing benchmark

Options:
  -h, --help        Print help and exit
  -V, --version     Print version and exit
      --background  Start in the background without focusing the window
      --capture     Open the Quick Capture panel on launch
      --stress <N>  Launch with an in-memory stress-test outline of N bullets
      --headless    Run as a headless IPC daemon without opening a desktop window"#;

#[cfg(not(feature = "debug-api"))]
const CLI_USAGE: &str = r#"Usage: flowie [OPTIONS] [PACKAGE.flowie]
       flowie <COMMAND>

Commands:
  mcp           Run the MCP stdio server against the local outline database

Options:
  -h, --help        Print help and exit
  -V, --version     Print version and exit
      --background  Start in the background without focusing the window
      --capture     Open the Quick Capture panel on launch
      --stress <N>  Launch with an in-memory stress-test outline of N bullets"#;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct LaunchOptions {
    background: bool,
    capture: bool,
    open_path: Option<PathBuf>,
    stress: Option<usize>,
    #[cfg(feature = "debug-api")]
    headless: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Help,
    Version,
    Mcp,
    #[cfg(feature = "debug-api")]
    Shot(Vec<String>),
    #[cfg(feature = "debug-api")]
    BenchUi(Vec<String>),
    Launch(LaunchOptions),
}

fn parse_cli_args(args: &[String]) -> Result<CliAction, String> {
    match args.get(1).map(String::as_str) {
        Some("mcp") => return Ok(CliAction::Mcp),
        #[cfg(feature = "debug-api")]
        Some("shot") => return Ok(CliAction::Shot(args[2..].to_vec())),
        #[cfg(feature = "debug-api")]
        Some("bench-ui") => return Ok(CliAction::BenchUi(args[2..].to_vec())),
        _ => {}
    }

    let mut opts = LaunchOptions::default();
    let rest = args.get(1..).unwrap_or(&[]);
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-V" | "--version" => return Ok(CliAction::Version),
            "--background" => opts.background = true,
            "--capture" => opts.capture = true,
            #[cfg(feature = "debug-api")]
            "--headless" => opts.headless = true,
            "--stress" => {
                i += 1;
                let raw = rest.get(i).ok_or_else(|| "missing value after `--stress`".to_string())?;
                let n = raw.parse::<usize>().map_err(|_| format!("invalid value for `--stress`: `{raw}`"))?;
                opts.stress = Some(n);
            }
            _ if arg.starts_with("--stress=") => {
                let raw = &arg["--stress=".len()..];
                let n = raw.parse::<usize>().map_err(|_| format!("invalid value for `--stress`: `{raw}`"))?;
                opts.stress = Some(n);
            }
            #[cfg(target_os = "macos")]
            _ if arg.starts_with("-psn_") => {}
            #[cfg(target_os = "macos")]
            _ if arg.starts_with("-NS") || arg.starts_with("-Apple") => {
                if rest.get(i + 1).is_some_and(|next| !next.starts_with('-')) {
                    i += 1;
                }
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown option `{arg}`"));
            }
            _ => {
                let path = PathBuf::from(arg);
                if is_package(&path) {
                    if opts.open_path.is_some() {
                        return Err(format!("unexpected extra package `{arg}`"));
                    }
                    opts.open_path = Some(path);
                } else {
                    return Err(format!("unknown argument `{arg}`"));
                }
            }
        }
        i += 1;
    }

    Ok(CliAction::Launch(opts))
}

pub fn run_desktop() {
    let t0 = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    let opts = match parse_cli_args(&args) {
        Ok(CliAction::Help) => {
            println!("{CLI_USAGE}");
            std::process::exit(0);
        }
        Ok(CliAction::Version) => {
            println!("flowie {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Ok(CliAction::Mcp) => {
            agent::mcp::run(&data_path());
            return;
        }
        #[cfg(feature = "debug-api")]
        Ok(CliAction::Shot(sub_args)) => {
            if let Err(e) = crate::debug_api::cmd_shot(&sub_args, &data_path()) {
                eprintln!("flowie shot: {e}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(feature = "debug-api")]
        Ok(CliAction::BenchUi(sub_args)) => {
            if let Err(e) = crate::debug_api::cmd_bench_ui(&sub_args) {
                eprintln!("flowie bench-ui: {e}");
                std::process::exit(1);
            }
            return;
        }
        Ok(CliAction::Launch(opts)) => opts,
        Err(e) => {
            eprintln!("flowie: {e}\nTry `flowie --help` for usage.");
            std::process::exit(2);
        }
    };
    let background = opts.background;
    let capture = opts.capture;
    let open_path = opts.open_path.map(|p| std::path::absolute(&p).unwrap_or(p));
    let stress = opts.stress;

    let listener = match stress {
        Some(_) => None,
        None => match agent::claim(&data_path()) {
            agent::Claim::Owner(listener) => Some(listener),
            agent::Claim::Running(running) => {
                agent::hand_off(running, background, capture, open_path.as_deref());
                return;
            }
            agent::Claim::Unresponsive => {
                eprintln!("flowie: another Flowie has {} open but isn't responding", data_path().display());
                std::process::exit(1);
            }
            agent::Claim::Unavailable(e) => {
                eprintln!("flowie: agent socket unavailable, running without it: {e}");
                None
            }
        },
    };

    let (save_err_tx, save_err_rx) = futures::channel::mpsc::unbounded::<Option<String>>();
    let err_tx = save_err_tx.clone();
    // Read the outline on its own thread while the app, its fonts and the platform start up;
    // the window waits for it only when it needs the outline.
    let opening = match stress {
        Some(n) => Opening::Ready(Workspace::new(stress_tree(n))),
        None => {
            let path = data_path();
            let reading = path.clone();
            let thread = std::thread::Builder::new()
                .name("flowie-open".into())
                .spawn(move || {
                    Workspace::open(&reading, ImageDir::beside(&reading), move |status| {
                        let _ = err_tx.unbounded_send(status);
                    })
                })
                .expect("start the thread that opens the outline");
            Opening::Reading(path, thread)
        }
    };

    let host_platform = platform::create_host();
    // The outline's own settings, as long as it opens.
    let config_path = host_platform.config_path(opening.path());
    let config = FileService::load_config_sync(&config_path);
    i18n::set(&config.language);

    #[cfg(feature = "debug-api")]
    if opts.headless || std::env::var_os("FLOWIE_HEADLESS").is_some_and(|v| v != "0" && !v.is_empty()) {
        let opened = opening.join(&host_platform, config_path, config);
        let listener = listener.filter(|_| opened.db_path.is_some());
        let Opened { ws, db_path, meta, config_path, config, load_error } = opened;
        crate::debug_api::run_headless(ws, db_path, meta, config_path, config, load_error, save_err_tx, save_err_rx, listener);
        return;
    }

    if let Opening::Ready(ws) = &opening {
        let t = Instant::now();
        let rows = flowie_core::flatten(&ws.tree, ROOT, &Default::default());
        let flat = t.elapsed();
        let t = Instant::now();
        let opts = flowie_core::ViewOptions { query: Some(flowie_core::Query::parse("gamma 笔记")), ..Default::default() };
        let hits = flowie_core::flatten(&ws.tree, ROOT, &opts);
        let search = t.elapsed();
        eprintln!(
            "flowie: flatten {} rows in {:.2} ms; search -> {} rows in {:.2} ms",
            rows.len(),
            flat.as_secs_f64() * 1e3,
            hits.len(),
            search.as_secs_f64() * 1e3
        );
    }

    let has_initial_open_path = open_path.is_some();
    let (open_tx, mut open_rx) = futures::channel::mpsc::unbounded::<PathBuf>();
    if let Some(p) = open_path {
        let _ = open_tx.unbounded_send(p);
    }
    let app = desktop::choose_display(gpui_platform::application()).with_assets(Assets);
    let url_tx = open_tx.clone();
    app.on_open_urls(move |urls| {
        for p in urls.iter().filter_map(|u| path_from_url(u)).filter(|p| is_package(p)) {
            let _ = url_tx.unbounded_send(p);
        }
    });
    let reopen_slot: Rc<RefCell<Option<WindowHost>>> = Rc::new(RefCell::new(None));
    {
        let reopen_slot = Rc::clone(&reopen_slot);
        app.on_reopen(move |cx| {
            let host = reopen_slot.borrow().clone();
            if let Some(h) = host {
                let _ = h.open(true, cx);
            }
        });
    }

    app.run(move |cx: &mut App| {
        cx.set_quit_mode(QuitMode::Explicit);
        if platform::OS == Os::Linux {
            components::prompt::install(cx);
        }

        #[cfg(feature = "debug-api")]
        shots::apply_appearance();
        #[cfg(feature = "debug-api")]
        let window_size = std::env::var("FLOWIE_WINDOW_SIZE")
            .ok()
            .and_then(|v| v.split_once('x').and_then(|(w, h)| Some(size(px(w.parse().ok()?), px(h.parse().ok()?)))))
            .unwrap_or(size(px(920.), px(760.)));
        #[cfg(not(feature = "debug-api"))]
        let window_size = size(px(920.), px(760.));
        let min_size = size(px(420.), px(300.));

        platform::install_platform(host_platform.clone(), cx);
        let mut reg = CommandRegistry::new();
        register_builtins(&mut reg);
        install_commands(reg, cx);
        mathglyph::load_fonts(cx);
        KeymapEngine::install(&config, host_platform.as_ref(), cx);

        let (tray_tx, mut tray_rx) = futures::channel::mpsc::unbounded::<TrayEvent>();
        let tray_handle = Tray::start(TrayLabels::current(), tray_tx).map(Rc::new);

        let (hotkey_tx, mut hotkey_rx) = futures::channel::mpsc::unbounded::<HotkeyEvent>();
        let global_hotkey = Rc::new(RefCell::new(GlobalHotkey::new(hotkey_tx)));
        let initial_stroke = config.effective_quick_capture_hotkey(platform::OS);
        let initial_hk_err = global_hotkey.borrow_mut().set_shortcut(initial_stroke.as_deref()).err();
        platform::set_global_hotkey_error(initial_hk_err, cx);
        let mac_keep_alive = platform::OS == Os::Mac && global_hotkey.borrow().current_shortcut().is_some();

        let Opened { ws, db_path, meta, config_path, config, load_error } = opening.join(&host_platform, config_path, config);
        let n = ws.tree.len();
        let loaded_at = t0.elapsed();
        let listener = listener.filter(|_| db_path.is_some());
        let shell =
            cx.new(|cx| AppShell::new(ws, db_path, meta, config_path, config, load_error, Some(save_err_tx), save_err_rx, background, cx));
        let host = WindowHost { shell: shell.clone(), window: Rc::new(RefCell::new(None)), default_size: window_size, min_size };
        *reopen_slot.borrow_mut() = Some(host.clone());
        let capture_host = CaptureWindowHost::new(shell.clone(), host.clone());

        shell.update(cx, |s, cx| {
            s.window_state.tray.set(tray_handle);
            let avail = s.window_state.tray_available();
            s.set_tray_available(avail, cx);
            s.keep_alive_on_close = mac_keep_alive;
            let cap = capture_host.clone();
            s.external_quick_capture = Some(Rc::new(move |cx| cap.toggle(cx)));
        });

        {
            let cfg_entity = shell.read(cx).config.clone();
            let hk = Rc::clone(&global_hotkey);
            let shell_weak = shell.downgrade();
            cx.subscribe(&cfg_entity, move |cfg_store, ev: &ConfigEvent, cx| {
                let rebind = match ev {
                    ConfigEvent::Changed { global_hotkey, .. } => *global_hotkey,
                    ConfigEvent::ReloadedFromDisk => true,
                };
                if rebind {
                    let next_stroke = cfg_store.read(cx).config().effective_quick_capture_hotkey(platform::OS);
                    let err = hk.borrow_mut().set_shortcut(next_stroke.as_deref()).err();
                    platform::set_global_hotkey_error(err, cx);
                    if platform::OS == Os::Mac {
                        let keep = hk.borrow().current_shortcut().is_some();
                        let _ = shell_weak.update(cx, |s, _| s.keep_alive_on_close = keep);
                    }
                }
            })
            .detach();
        }

        if capture && !background && !has_initial_open_path {
            capture_host.open(cx);
        } else if !background {
            host.open(true, cx).expect("open window");
        } else if platform::OS != Os::Mac {
            host.open(false, cx).expect("open window");
        }

        {
            let host = host.clone();
            let capture_host = capture_host.clone();
            cx.on_action(move |act: &DispatchTarget, cx| match act.target.simple_command_id() {
                Some("window.close") => {
                    let host = host.clone();
                    let cap = capture_host.clone();
                    cx.defer(move |cx| host.close_window(&cap, cx));
                }
                Some("app.quit") => {
                    let host = host.clone();
                    let cap = capture_host.clone();
                    cx.defer(move |cx| host.quit(&cap, cx));
                }
                Some("app.quick_capture") => {
                    let cap = capture_host.clone();
                    cx.defer(move |cx| cap.toggle(cx));
                }
                _ => {}
            });
        }

        if let Some(listener) = listener {
            let show_host = host.clone();
            let cap_host = capture_host.clone();
            start_agent(
                listener,
                shell.clone(),
                Rc::new(move |cx| {
                    let _ = show_host.open(true, cx);
                }),
                Rc::new(move |cx| {
                    cap_host.toggle(cx);
                }),
                cx,
            );
        }

        {
            let cap = capture_host.clone();
            cx.spawn(async move |cx| {
                use futures::StreamExt;
                while let Some(HotkeyEvent::Triggered) = hotkey_rx.next().await {
                    cx.update(|cx| cap.toggle(cx));
                }
            })
            .detach();
        }

        {
            let host = host.clone();
            let cap = capture_host.clone();
            cx.spawn(async move |cx| {
                use futures::StreamExt;
                while let Some(event) = tray_rx.next().await {
                    cx.update(|cx| match event {
                        TrayEvent::Show => {
                            let _ = host.open(true, cx);
                        }
                        TrayEvent::QuickCapture => cap.toggle(cx),
                        TrayEvent::Quit => host.quit(&cap, cx),
                    });
                }
            })
            .detach();
        }

        {
            let host = host.clone();
            cx.spawn(async move |cx| {
                use futures::StreamExt;
                while let Some(path) = open_rx.next().await {
                    cx.update(|cx| {
                        let _ = host.open(true, cx);
                        host.shell.update(cx, |s, cx| s.open_package_file(&path, cx));
                    });
                }
            })
            .detach();
        }
        drop(open_tx);

        cx.on_app_quit(move |cx| {
            let _ = global_hotkey.borrow_mut().set_shortcut(None);
            capture_host.close_without_restore(cx);
            shell.update(cx, |s, cx| {
                s.window_state.tray.clear();
                if let Err(error) = s.flush(cx) {
                    eprintln!("flowie: could not save before application shutdown: {error}");
                }
            });
            async {}
        })
        .detach();

        eprintln!(
            "flowie: {n} nodes ready at {:.1} ms, window at {:.1} ms",
            loaded_at.as_secs_f64() * 1e3,
            t0.elapsed().as_secs_f64() * 1e3
        );
    });
}

/// The outline the window opens: being read on its own thread, or built in memory.
enum Opening {
    Reading(PathBuf, std::thread::JoinHandle<Result<(Workspace, Vec<(String, String)>), flowie_core::store::OpenError>>),
    Ready(Workspace),
}

/// What [`Opening::join`] gives the shell.
struct Opened {
    ws: Workspace,
    db_path: Option<PathBuf>,
    meta: Vec<(String, String)>,
    config_path: PathBuf,
    config: crate::config::AppConfig,
    load_error: Option<String>,
}

impl Opening {
    /// The database it reads, if any.
    fn path(&self) -> Option<&Path> {
        match self {
            Opening::Reading(path, _) => Some(path),
            Opening::Ready(_) => None,
        }
    }

    /// Wait for the outline. One that fails to open leaves an empty outline, and settings
    /// read from where they are kept without a database.
    fn join(self, host: &Rc<dyn platform::PlatformHost>, config_path: PathBuf, config: crate::config::AppConfig) -> Opened {
        let (path, opened) = match self {
            Opening::Ready(ws) => return Opened { ws, db_path: None, meta: Vec::new(), config_path, config, load_error: None },
            Opening::Reading(path, thread) => {
                let opened = thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                (path, opened)
            }
        };
        match opened {
            Ok((ws, meta)) => Opened { ws, db_path: Some(path), meta, config_path, config, load_error: None },
            Err(e) => {
                eprintln!("flowie: could not load {}: {e}", path.display());
                let load_error =
                    Some(if e.is_too_new() { t!("outline.db_too_new").to_string() } else { t!("outline.load_error", error = e) });
                let config_path = host.config_path(None);
                let config = FileService::load_config_sync(&config_path);
                Opened { ws: Workspace::new(Tree::new()), db_path: None, meta: Vec::new(), config_path, config, load_error }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn cli_help_and_version_flags() {
        assert_eq!(parse_cli_args(&argv(&["flowie", "-h"])), Ok(CliAction::Help));
        assert_eq!(parse_cli_args(&argv(&["flowie", "--help"])), Ok(CliAction::Help));
        assert_eq!(parse_cli_args(&argv(&["flowie", "-V"])), Ok(CliAction::Version));
        assert_eq!(parse_cli_args(&argv(&["flowie", "--version"])), Ok(CliAction::Version));
        assert!(CLI_USAGE.contains("--help"));
        assert!(CLI_USAGE.contains("--version"));
        assert!(CLI_USAGE.contains("mcp"));
        #[cfg(feature = "debug-api")]
        {
            assert!(CLI_USAGE.contains("--headless"));
            assert!(CLI_USAGE.contains("shot"));
            assert!(CLI_USAGE.contains("bench-ui"));
        }
        #[cfg(not(feature = "debug-api"))]
        {
            assert!(!CLI_USAGE.contains("--headless"));
            assert!(!CLI_USAGE.contains("bench-ui"));
        }
    }

    #[test]
    fn cli_subcommands_delegate_cleanly() {
        assert_eq!(parse_cli_args(&argv(&["flowie", "mcp"])), Ok(CliAction::Mcp));
        #[cfg(feature = "debug-api")]
        {
            assert_eq!(
                parse_cli_args(&argv(&["flowie", "shot", "--theme", "dark", "out.png"])),
                Ok(CliAction::Shot(argv(&["--theme", "dark", "out.png"])))
            );
            assert_eq!(
                parse_cli_args(&argv(&["flowie", "bench-ui", "--nodes", "1000"])),
                Ok(CliAction::BenchUi(argv(&["--nodes", "1000"])))
            );
        }
    }

    #[test]
    fn cli_launch_flags_and_package_path() {
        assert_eq!(parse_cli_args(&argv(&["flowie"])), Ok(CliAction::Launch(LaunchOptions::default())));
        assert_eq!(
            parse_cli_args(&argv(&["flowie", "--background", "--capture", "--stress", "500", "notes.flowie"])),
            Ok(CliAction::Launch(LaunchOptions {
                background: true,
                capture: true,
                open_path: Some(PathBuf::from("notes.flowie")),
                stress: Some(500),
                #[cfg(feature = "debug-api")]
                headless: false,
            }))
        );
        assert_eq!(
            parse_cli_args(&argv(&["flowie", "--stress=1200"])),
            Ok(CliAction::Launch(LaunchOptions { stress: Some(1200), ..Default::default() }))
        );
        #[cfg(feature = "debug-api")]
        assert_eq!(
            parse_cli_args(&argv(&["flowie", "--headless"])),
            Ok(CliAction::Launch(LaunchOptions { headless: true, ..Default::default() }))
        );
    }

    #[test]
    fn cli_rejects_unknown_flags_and_bad_arguments() {
        assert!(parse_cli_args(&argv(&["flowie", "--headles"])).unwrap_err().contains("--headles"));
        assert!(parse_cli_args(&argv(&["flowie", "-x"])).unwrap_err().contains("-x"));
        assert!(parse_cli_args(&argv(&["flowie", "unknown-cmd"])).unwrap_err().contains("unknown-cmd"));
        assert!(parse_cli_args(&argv(&["flowie", "a.flowie", "b.flowie"])).unwrap_err().contains("b.flowie"));
        assert!(parse_cli_args(&argv(&["flowie", "--stress"])).unwrap_err().contains("missing value"));
        assert!(parse_cli_args(&argv(&["flowie", "--stress", "abc"])).unwrap_err().contains("invalid value"));
        assert!(parse_cli_args(&argv(&["flowie", "--stress=abc"])).unwrap_err().contains("invalid value"));
        assert!(parse_cli_args(&argv(&["flowie", "--stress="])).unwrap_err().contains("invalid value"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cli_ignores_macos_launchservices_and_cocoa_defaults_args() {
        let parsed = parse_cli_args(&argv(&[
            "flowie",
            "-psn_0_123456",
            "-NSDocumentRevisionsDebugMode",
            "YES",
            "-AppleLanguages",
            "(en)",
            "--background",
            "deck.flowie",
        ]));
        assert_eq!(
            parsed,
            Ok(CliAction::Launch(LaunchOptions {
                background: true,
                capture: false,
                open_path: Some(PathBuf::from("deck.flowie")),
                stress: None,
                #[cfg(feature = "debug-api")]
                headless: false,
            }))
        );

        // A Cocoa flag immediately followed by another flag must not swallow that flag.
        let followed_by_flag = parse_cli_args(&argv(&["flowie", "-NSAppSleepDisabled", "--capture"]));
        assert_eq!(followed_by_flag, Ok(CliAction::Launch(LaunchOptions { capture: true, ..Default::default() })));
    }
}
