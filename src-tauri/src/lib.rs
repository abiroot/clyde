//! Clyde — multi-account switcher for Claude Code.

mod alerts;
mod autoswitch;
mod browser;
mod chrome_link;
mod claude_sync;
mod commands;
mod engine;
mod history;
mod import_claude;
mod model;
mod oauth;
mod provider;
mod relay;
mod routing;
mod sessions;
mod settings;
mod updater;
mod usage;
mod vault;

use engine::Core;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, PhysicalPosition, Rect, WindowEvent};

use commands::PendingLogins;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_logging();

    let core = Core::new().expect("failed to initialize Clyde engine");
    let core_for_exit = core.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            // `clyde --pin <target>` from a terminal: pin the folder it ran in.
            if let Some(target) = pin_arg(&argv) {
                let core = app.state::<engine::SharedCore>().inner().clone();
                std::thread::spawn(move || cli_pin(&core, &cwd, &target));
                return;
            }
            // `clyde --switch <who>` from a terminal: the second process hands
            // its arguments to this one and exits.
            if let Some(who) = switch_arg(&argv) {
                let core = app.state::<engine::SharedCore>().inner().clone();
                // Not `async_runtime::spawn`: this callback runs on a runtime
                // worker the plugin keeps blocked in `accept()`, and a task
                // spawned from it would wait in that worker's queue until the
                // *next* connection arrived (seen live: every switch one behind).
                std::thread::spawn(move || {
                    tauri::async_runtime::block_on(cli_switch(&core, &who));
                });
                return;
            }
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        toggle_popover(app, last_tray_rect(app));
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(core.clone())
        .manage(PendingLogins::default())
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::get_chrome_link,
            commands::get_browser,
            commands::browser_open_store,
            commands::browser_setup,
            commands::browser_remove,
            commands::browser_remove_legacy,
            commands::browser_test,
            commands::set_builtin_chrome,
            commands::open_chrome_extensions_page,
            commands::check_for_update,
            commands::install_update,
            open_main_window,
            quit_app,
            js_log,
            commands::copy_text,
            commands::get_settings,
            commands::set_settings,
            commands::get_history,
            commands::list_sessions,
            commands::test_notification,
            commands::get_autostart,
            commands::set_autostart,
            commands::set_active_account,
            commands::connect_provider,
            commands::set_provider_model,
            commands::set_provider_compact,
            commands::get_routing,
            commands::set_folder_pin,
            commands::set_session_account,
            commands::install_commands,
            commands::rename_account,
            commands::remove_account,
            commands::begin_login,
            commands::complete_login,
            commands::import_token,
            commands::discover_claude_accounts,
            commands::import_claude_accounts,
            commands::start_claude_login,
        ])
        .setup(move |app| {
            core.attach_app(app.handle().clone());

            // Self-heal any stale proxy integration an older Clyde left in
            // settings.json, then reflect whichever account Claude Code is set to.
            if let Ok(true) = claude_sync::cleanup_legacy_integration() {
                tracing::info!("removed a stale Clyde proxy integration from settings.json");
            }
            core.detect_active();
            core.sync_session_follow();
            core.cleanup_orphan_login_dirs();

            // The provider relay, then (wherever Claude Code is on a provider)
            // route through it.
            let core_for_relay = core.clone();
            tauri::async_runtime::block_on(async {
                let dir: std::sync::Arc<dyn relay::Directory> = core_for_relay.clone();
                match relay::start(core_for_relay.http.clone(), dir).await {
                    Ok(()) => core_for_relay.set_relay_running(true),
                    Err(e) => tracing::warn!("relay not started, using providers directly: {e:#}"),
                }
            });
            // Sessions kept on an account before a restart: route the ones
            // still running again, let the others' folders go.
            core.sync_session_routes();
            core.load_provider_keys();
            core.retry_vault_load();
            let args: Vec<String> = std::env::args().collect();
            if let Some(target) = pin_arg(&args) {
                let cwd = std::env::current_dir()
                    .unwrap_or_default()
                    .display()
                    .to_string();
                let core = core.clone();
                std::thread::spawn(move || cli_pin(&core, &cwd, &target));
            }
            if let Some(who) = switch_arg(&args) {
                let core = core.clone();
                tauri::async_runtime::spawn(async move { cli_switch(&core, &who).await });
            }

            // Poll usage so the gauges fill even when no traffic flows: once now,
            // then on a steady interval.
            let core_for_poll = core.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    core_for_poll.poll_usage().await;
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                }
            });

            // `/model` saves its pick into settings.json; catch a provider's
            // model id there within seconds (see `Core::watch_model_setting`).
            let core_for_watch = core.clone();
            std::thread::spawn(move || loop {
                core_for_watch.watch_model_setting();
                std::thread::sleep(std::time::Duration::from_secs(3));
            });

            updater::spawn_background_checks(app.handle().clone(), core.clone());

            build_tray(app)?;
            core.update_tray_readout();
            apply_shortcut(app.handle(), &core.settings().shortcut);

            // Debug builds only: `CLYDE_SHOW_POPOVER=1` opens the popover at launch,
            // anchored to the top-right of the main screen, for screenshots.
            // Debug builds only: `CLYDE_PAGE=usage` opens that page of the main window.
            #[cfg(debug_assertions)]
            if let (Ok(page), Some(main)) =
                (std::env::var("CLYDE_PAGE"), app.get_webview_window("main"))
            {
                let page: String = page.chars().filter(|c| c.is_ascii_alphabetic()).collect();
                // After the page has loaded; an earlier hash change is lost on load.
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(6));
                    let _ = main.eval(format!("window.location.hash = '{page}'"));
                });
            }

            #[cfg(debug_assertions)]
            if std::env::var("CLYDE_SHOW_POPOVER").is_ok() {
                toggle_popover(app.handle(), last_tray_rect(app.handle()));
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            // Menubar-style: closing the window hides it instead of quitting.
            WindowEvent::CloseRequested { api, .. } => {
                let _ = window.hide();
                api.prevent_close();
            }
            // The popover behaves like a native menubar popover: click away, it goes.
            WindowEvent::Focused(false) if window.label() == POPOVER => {
                let _ = window.hide();
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while building Clyde")
        .run(move |_app, event| {
            if let tauri::RunEvent::Exit = event {
                core_for_exit.on_exit();
            }
        });
}

/// Log to the terminal and to `~/Library/Logs/Clyde/clyde.log` (the previous
/// run's past 5 MB moves to `clyde.old.log`). Nothing secret is ever logged:
/// errors carry what Anthropic answered, never a token.
fn init_logging() {
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "clyde=info,warn".into());
    let file = log_file().map(|f| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
    });
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(file)
        .try_init();
}

fn log_file() -> Option<std::fs::File> {
    let dir = std::path::PathBuf::from(std::env::var_os("HOME")?).join("Library/Logs/Clyde");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("clyde.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
        let _ = std::fs::rename(&path, dir.join("clyde.old.log"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Clyde", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Clyde", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;

    TrayIconBuilder::with_id(engine::TRAY_ID)
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("Clyde — Claude account switcher")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                *LAST_TRAY_RECT.lock().unwrap() = Some(rect);
                toggle_popover(tray.app_handle(), rect);
            }
        })
        .build(app)?;
    Ok(())
}

const POPOVER: &str = "popover";

/// Where the tray icon was last clicked, so the global shortcut can open the
/// popover in the same place.
static LAST_TRAY_RECT: std::sync::Mutex<Option<Rect>> = std::sync::Mutex::new(None);

/// The last known tray rect, or a guess near the right of the main screen's
/// menu bar (before the icon has ever been clicked).
fn last_tray_rect(app: &tauri::AppHandle) -> Rect {
    if let Some(r) = *LAST_TRAY_RECT.lock().unwrap() {
        return r;
    }
    let (right, scale) = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| {
            (
                (m.position().x + m.size().width as i32) as f64,
                m.scale_factor(),
            )
        })
        .unwrap_or((1440.0, 2.0));
    Rect {
        position: tauri::PhysicalPosition::new(right - 240.0 * scale, 0.0).into(),
        size: tauri::PhysicalSize::new(22.0 * scale, 24.0 * scale).into(),
    }
}

/// (Re)register the popover shortcut; an empty string disables it.
pub(crate) fn apply_shortcut(app: &tauri::AppHandle, shortcut: &str) {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    if !shortcut.is_empty() {
        if let Err(e) = gs.register(shortcut) {
            tracing::warn!("couldn't register shortcut {shortcut}: {e}");
        }
    }
}

/// Gap between the menu bar and the popover, in logical points.
const POPOVER_GAP: f64 = 6.0;

/// Show the popover centred under the tray icon, or hide it if it's open.
fn toggle_popover(app: &tauri::AppHandle, tray: Rect) {
    let Some(pop) = app.get_webview_window(POPOVER) else {
        return show_main(app);
    };
    if pop.is_visible().unwrap_or(false) {
        let _ = pop.hide();
        return;
    }

    let scale = pop.scale_factor().unwrap_or(2.0);
    let icon_pos = tray.position.to_physical::<f64>(scale);
    let icon_size = tray.size.to_physical::<f64>(scale);
    let win = pop
        .outer_size()
        .map(|s| s.cast::<f64>())
        .unwrap_or_default();

    let mut x = icon_pos.x + icon_size.width / 2.0 - win.width / 2.0;
    let y = icon_pos.y + icon_size.height + POPOVER_GAP * scale;
    // Keep it on the screen the icon is on (icons near the right edge).
    if let Ok(Some(m)) = app.monitor_from_point(icon_pos.x, icon_pos.y) {
        let left = m.position().x as f64;
        let right = left + m.size().width as f64;
        x = x.clamp(
            left + 8.0 * scale,
            (right - win.width - 8.0 * scale).max(left),
        );
    }

    let _ = pop.set_position(PhysicalPosition::new(x, y));
    let _ = pop.show();
    let _ = pop.set_focus();
}

/// The account named by `--switch <who>` / `--switch=<who>`, if any.
fn switch_arg(argv: &[String]) -> Option<String> {
    argv.iter().enumerate().find_map(|(i, a)| {
        a.strip_prefix("--switch=").map(str::to_string).or_else(|| {
            (a == "--switch")
                .then(|| argv.get(i + 1).cloned())
                .flatten()
        })
    })
}

/// The target named by `--pin <target>` / `--pin=<target>`, if any.
fn pin_arg(argv: &[String]) -> Option<String> {
    argv.iter().enumerate().find_map(|(i, a)| {
        a.strip_prefix("--pin=")
            .map(str::to_string)
            .or_else(|| (a == "--pin").then(|| argv.get(i + 1).cloned()).flatten())
    })
}

/// Pin the folder a `clyde --pin <target>` ran in: `claude`, `kimi`,
/// `refuseless`, or `follow` to follow Clyde's choice again.
fn cli_pin(core: &engine::SharedCore, folder: &str, target: &str) {
    let parsed = match target.trim().to_lowercase().as_str() {
        "follow" | "none" | "off" | "global" => Ok(None),
        t => routing::Target::parse(t)
            .map(Some)
            .ok_or_else(|| format!("No target \"{t}\" (claude, kimi, refuseless, follow).")),
    };
    let result = parsed.and_then(|t| {
        core.set_folder_pin(folder, t)
            .map(|_| t)
            .map_err(|e| format!("{e:#}"))
    });
    match result {
        Ok(t) => {
            let what = t.map_or("Clyde's choice".to_string(), |t| t.id().to_string());
            tracing::info!("pinned {folder} to {what} from the command line");
            core.notify("Folder pinned", &format!("{folder} now runs on {what}."));
        }
        Err(e) => {
            tracing::warn!("clyde --pin {target} in {folder}: {e}");
            core.notify("Clyde couldn't pin the folder", &e);
        }
    }
}

/// Switch accounts on behalf of the command line, as if clicked (so
/// auto-switch treats it as the user's choice).
async fn cli_switch(core: &engine::SharedCore, who: &str) {
    let Some(id) = core.resolve_account(who) else {
        core.notify(
            "Clyde couldn't switch",
            &format!("No account matches \"{who}\"."),
        );
        return;
    };
    match core.set_active_by_user(&id).await {
        Ok(()) => tracing::info!("switched to {id} from the command line"),
        Err(e) => {
            tracing::warn!("command-line switch to {id} failed: {e:#}");
            core.notify("Clyde couldn't switch", &format!("{e:#}"));
        }
    }
}

/// "Open Clyde" from the popover: bring up the full window, optionally on a
/// page (`"autoswitch"`, `"browser"`, …).
#[tauri::command]
fn open_main_window(app: tauri::AppHandle, page: Option<String>) {
    if let Some(pop) = app.get_webview_window(POPOVER) {
        let _ = pop.hide();
    }
    show_main(&app);
    if let (Some(page), Some(main)) = (page, app.get_webview_window("main")) {
        let page: String = page.chars().filter(|c| c.is_ascii_alphabetic()).collect();
        let _ = main.eval(format!("window.location.hash = '{page}'"));
    }
}

/// Frontend errors, forwarded to the Rust log (the webview console isn't
/// visible outside devtools).
#[tauri::command]
fn js_log(window: tauri::Window, message: String) {
    tracing::warn!("[{}] {message}", window.label());
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}
