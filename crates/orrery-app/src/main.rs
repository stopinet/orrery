//! Orrery: a native, multi-cluster Kubernetes desktop client.

mod app;
mod assets;
mod nav;
mod pace;
mod pages;
mod palette;
mod rewatch;
mod sidebar;
mod state;
mod theme;
mod throttle;
mod widgets;

use gpui_kit::*;

actions!(orrery, [GoBack, GoForward, OpenPalette, ClosePalette, Quit]);

/// Process start, for startup timing.
pub static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() {
    START.get_or_init(std::time::Instant::now);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "orrery=info,orrery_kube=info,warn".into()),
        )
        .init();

    gpui_kit::application()
        .with_assets(assets::OrreryAssets)
        .run(|cx| {
            gpui_kit::init(cx);
            theme::install(cx);

            // "secondary" = cmd on macOS, ctrl elsewhere.
            #[cfg(target_os = "macos")]
            let k = ["cmd-k", "cmd-[", "cmd-]", "cmd-q"];
            #[cfg(not(target_os = "macos"))]
            let k = ["ctrl-k", "ctrl-[", "ctrl-]", "ctrl-q"];
            cx.bind_keys([
                KeyBinding::new(k[0], OpenPalette, None),
                KeyBinding::new("alt-left", GoBack, None),
                KeyBinding::new("alt-right", GoForward, None),
                KeyBinding::new(k[1], GoBack, None),
                KeyBinding::new(k[2], GoForward, None),
                KeyBinding::new(k[3], Quit, None),
            ]);
            cx.on_action(|_: &Quit, cx| cx.quit());

            let manager = orrery_kube::ClusterManager::start();
            let state = cx.new(|cx| state::AppState::new(manager, cx));
            let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Orrery".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(960.), px(600.))),
                app_id: Some("dev.orrery.Orrery".into()),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| app::OrreryApp::new(state, window, cx))
            })
            .expect("failed to open the Orrery window");
            cx.activate(true);
        });
}
