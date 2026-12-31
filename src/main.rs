//! Jalb desktop application entry point.
//!
//! Builds the application paths, starts the download manager on its own Tokio
//! runtime and opens the GPUI window. The UI thread never performs downloads
//! or database work.

rust_i18n::i18n!("locales", fallback = "en");

mod ui;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext as _, QuitMode, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions, px,
    size,
};
use gpui_base::LayoutDirection;
use tracing_subscriber::EnvFilter;

use jalb::core::spawn_manager;
use jalb::engines::EngineRegistry;
use jalb::storage::{AppPaths, Database, Settings};

fn main() {
    init_tracing();

    if let Err(error) = run() {
        tracing::error!("could not start Jalb: {error:#}");
        eprintln!("could not start Jalb: {error:#}");
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("jalb=info,warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn run() -> Result<()> {
    let paths = AppPaths::resolve();
    paths.ensure().context("create application directories")?;

    let settings = Settings::load(&paths.config_path());
    rust_i18n::set_locale(&settings.language);

    let database = Database::open(&paths.db_path()).context("open task database")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("jalb-worker")
        .build()
        .context("start Tokio runtime")?;
    let _runtime_guard = runtime.enter();

    let engines = Arc::new(EngineRegistry::production(paths.temp_dir()));
    let handle = spawn_manager(
        database,
        settings.clone(),
        Some(paths.config_path()),
        engines,
        true,
    );
    let ui_commands = handle.commands.clone();
    let events = handle.events;
    let ui_settings = settings.clone();

    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            LayoutDirection::from_locale(&ui_settings.language).set_global(cx);
            gpui_component::init(cx);
            ui::theme::apply(cx, &ui_settings.theme, cx.window_appearance());

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(
                    None,
                    size(px(1100.0), px(760.0)),
                    cx,
                )),
                titlebar: Some(TitlebarOptions {
                    title: Some("Jalb".into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                window_min_size: Some(size(px(720.0), px(520.0))),
                app_id: Some("jalb".into()),
                ..Default::default()
            };

            let open = cx.open_window(options, move |window, cx| {
                let settings = ui_settings.clone();
                let commands = ui_commands.clone();
                let view = cx.new(|cx| ui::MainWindow::new(window, cx, commands, events, settings));
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            });
            open.detach_and_log_err(cx);
            cx.activate(true);
        });

    // `runtime` and its enter guard stay alive for the whole event loop and
    // are dropped after the last window closes, which stops the manager.
    Ok(())
}
