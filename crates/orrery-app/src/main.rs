//! Orrery: a native, multi-cluster Kubernetes desktop client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod app;
mod assets;
mod config;
mod export;
mod layout;
mod logfile;
mod nav;
mod pace;
mod pages;
mod palette;
mod rewatch;
mod saved_forwards;
mod settings;
#[cfg(any(target_os = "macos", test))]
mod shellenv;
mod sidebar;
mod state;
mod terminal;
mod theme;
mod throttle;
mod titlebar;
mod tooltip;
mod updater;
mod widgets;
// The Windows resource writer of build.rs, compiled here for its tests.
#[cfg(test)]
#[path = "../build/winres.rs"]
mod winres;

use gpui_kit::*;

actions!(
    orrery,
    [
        GoBack,
        GoForward,
        OpenPalette,
        ClosePalette,
        SplitPane,
        FocusOtherPane,
        Quit
    ]
);

/// Process start, for startup timing.
pub static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() {
    START.get_or_init(std::time::Instant::now);
    if orrery_update::run_helper_if_asked() {
        return;
    }
    #[cfg(target_os = "macos")]
    let shell_env = {
        if shellenv::print_if_asked() {
            return;
        }
        // Before anything starts a thread: this sets environment variables.
        shellenv::import()
    };
    init_logging();
    orrery_update::cleanup_stale_files();
    #[cfg(target_os = "macos")]
    match shell_env {
        shellenv::Outcome::FromTerminal => {}
        shellenv::Outcome::Imported { shell, count } => {
            tracing::info!(shell, count, "environment taken from the login shell")
        }
        shellenv::Outcome::Failed { shell, error } => tracing::warn!(
            shell,
            "cannot read the login shell's environment, exec plugins may not be found: {error}"
        ),
    }

    gpui_kit::application()
        .with_assets(assets::OrreryAssets)
        .run(|cx| {
            let loaded_settings = settings::load();
            gpui_kit::init(cx);
            tooltip::init(cx);
            theme::install(loaded_settings.theme, cx);
            settings::init(loaded_settings.clone(), cx);
            updater::init(loaded_settings.auto_update, cx);

            // "secondary" = cmd on macOS, ctrl elsewhere.
            #[cfg(target_os = "macos")]
            let k = ["cmd-k", "cmd-[", "cmd-]", "cmd-q", "cmd-\\"];
            #[cfg(not(target_os = "macos"))]
            let k = ["ctrl-k", "ctrl-[", "ctrl-]", "ctrl-q", "ctrl-\\"];
            cx.bind_keys([
                KeyBinding::new(k[0], OpenPalette, None),
                KeyBinding::new("alt-left", GoBack, None),
                KeyBinding::new("alt-right", GoForward, None),
                KeyBinding::new(k[1], GoBack, None),
                KeyBinding::new(k[2], GoForward, None),
                KeyBinding::new(k[3], Quit, None),
                KeyBinding::new(k[4], SplitPane, None),
                KeyBinding::new("f6", FocusOtherPane, None),
            ]);
            // In a pod's shell these keys belong to the shell (ctrl-k kills
            // the line, ctrl-[ is Escape, ctrl-\ quits, alt-arrows move by
            // word, F6 is a key in mc and others).
            cx.bind_keys(
                ["alt-left", "alt-right", "f6"]
                    .into_iter()
                    .chain(
                        cfg!(not(target_os = "macos"))
                            .then_some(k)
                            .into_iter()
                            .flatten(),
                    )
                    .map(|key| KeyBinding::new(key, NoAction, Some("Terminal"))),
            );
            cx.on_action(|_: &Quit, cx| cx.quit());

            let manager =
                orrery_kube::ClusterManager::start_with_extra(loaded_settings.extra_kubeconfigs);
            {
                let manager = manager.clone();
                cx.on_app_quit(move |cx| {
                    updater::shutdown(cx);
                    let rx = manager.shutdown();
                    async move {
                        let _ = rx.await;
                        config::flush();
                    }
                })
                .detach();
            }
            let state = cx.new(|cx| state::AppState::new(manager, cx));
            let displays: Vec<Bounds<Pixels>> = cx
                .displays()
                .into_iter()
                .map(|d| d.visible_bounds())
                .collect();
            let saved_window = layout::load()
                .and_then(|l| l.window)
                .and_then(|w| w.to_window_bounds_on(&displays));
            layout::init(state.clone(), cx);
            saved_forwards::init(state.clone(), cx);
            let window_bounds = saved_window.unwrap_or_else(|| {
                WindowBounds::Windowed(Bounds::centered(None, size(px(1440.), px(900.)), cx))
            });
            let options = WindowOptions {
                window_bounds: Some(window_bounds),
                window_min_size: Some(size(px(960.), px(600.))),
                app_id: Some("dev.orrery.Orrery".into()),
                ..titlebar::window_options()
            };
            let open = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| app::OrreryApp::new(state, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(err) = open.await {
                    tracing::error!("failed to open the Orrery window: {err:#}");
                    cx.update(|cx| cx.quit());
                    return;
                }
                cx.update(|cx| cx.activate(true));
            })
            .detach();
        });
}

/// Logs to stderr and, when the platform's log folder can be written, to a
/// size-capped file there (see [`logfile`]). Panics are logged too, so a crash
/// leaves its message in the file.
/// Panics logged by the hook, kept out of stderr where Rust prints them anyway.
const PANIC_TARGET: &str = "orrery::panic";

fn init_logging() {
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "orrery=info,orrery_kube=info,warn".into());
    let opened =
        logfile::default_dir().map(|dir| logfile::RollingFile::open(&dir).map_err(|e| (dir, e)));
    let (file, failed) = match opened {
        Some(Ok(f)) => (Some(f), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let path = file.as_ref().map(|f| f.current());
    tracing_subscriber::registry()
        .with(filter)
        // The default panic hook already prints panics to stderr.
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(tracing_subscriber::filter::filter_fn(|m| {
                    m.target() != PANIC_TARGET
                })),
        )
        .with(file.map(|f| {
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(f)
        }))
        .init();
    match (path, failed) {
        (Some(path), _) => tracing::info!(path = %path.display(), "logging to file"),
        (None, Some((dir, e))) => {
            tracing::warn!(dir = %dir.display(), "cannot write the log file: {e}")
        }
        (None, None) => tracing::warn!("no home directory: logging to stderr only"),
    }

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(no message)");
        tracing::error!(
            target: PANIC_TARGET,
            at,
            thread = std::thread::current().name().unwrap_or("?"),
            "panic: {msg}"
        );
        previous(info);
    }));
}
