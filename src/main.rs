//! ntfy-tray: a Windows tray client for ntfy servers. Many servers, many topics, native notifications.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod autostart;
mod config;
mod core;
mod history;
mod icon;
mod notify;
mod protocol;
mod secrets;
mod state;
mod stream;
mod ui;

use anyhow::{Context, Result};
use config::{AppDirs, Config};
use eframe::egui;
use secrets::{CredentialStore, SecretStore};
use state::StateStore;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::channel;
use stream::{Shared, Timing};

fn main() {
    if run().is_err() {
        std::process::exit(1);
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let minimized = args.iter().any(|a| a == "--minimized");
    let tab = args.iter().find_map(|a| a.strip_prefix("--tab=")).and_then(|t| match t {
        "messages" => Some(ui::Tab::Messages),
        "servers" => Some(ui::Tab::Servers),
        "settings" => Some(ui::Tab::Settings),
        _ => None,
    });
    let dirs = AppDirs::discover()?;
    let _log_guard = init_logging(&dirs);
    // The log is the only place a windowless program can say what went wrong, so write it before returning.
    let result = run_app(&dirs, minimized, tab);
    if let Err(e) = &result {
        tracing::error!("ntfy-tray stopped: {e:#}");
    }
    result
}

fn run_app(dirs: &AppDirs, minimized: bool, tab: Option<ui::Tab>) -> Result<()> {
    // One copy only per profile. A second launch (the Start menu) quietly does nothing. A test profile
    // (NTFY_TRAY_HOME) gets its own name so it can run beside the real one.
    let name = match std::env::var_os("NTFY_TRAY_HOME") {
        Some(home) => format!("GazmanDevelopment.NtfyTray.SingleInstance.{:x}", fnv1a(home.to_string_lossy().to_lowercase().as_bytes())),
        None => "GazmanDevelopment.NtfyTray.SingleInstance".to_string(),
    };
    let instance = single_instance::SingleInstance::new(&name).context("cannot check for another copy")?;
    if !instance.is_single() {
        tracing::info!("another copy is already running; exiting");
        return Ok(());
    }

    secrets::init_windows_store()?;
    let secrets: Arc<dyn SecretStore> = Arc::new(CredentialStore);
    let (mut cfg, startup_notice) = load_config(dirs);
    first_run_autostart(dirs, &mut cfg);

    if let Ok(png) = icon::png(icon::IconState::Normal, 64) {
        let _ = std::fs::create_dir_all(dirs.icon_file.parent().unwrap_or(&dirs.log_dir));
        let _ = std::fs::write(&dirs.icon_file, png);
    }
    if let Err(e) = notify::register_app_id(Some(&dirs.icon_file)) {
        tracing::warn!("could not register the notification name: {e:#}");
    }

    let ctx = egui::Context::default();
    let (event_tx, event_rx) = channel();
    let (tray_tx, tray_rx) = channel();
    let paused = Arc::new(AtomicBool::new(cfg.general.paused));
    let state = Arc::new(StateStore::load(dirs.state_file.clone()));

    let wake: Arc<dyn Fn() + Send + Sync> = {
        let ctx = ctx.clone();
        Arc::new(move || ctx.request_repaint())
    };
    let open_window: Arc<dyn Fn() + Send + Sync> = {
        let (ctx, tx) = (ctx.clone(), tray_tx.clone());
        Arc::new(move || {
            let _ = tx.send(ui::TrayCmd::Show);
            ctx.request_repaint();
        })
    };
    let shared = Arc::new(Shared {
        notifier: Arc::new(notify::WinNotifier::new(open_window)),
        events: event_tx,
        wake,
        paused: paused.clone(),
        state: state.clone(),
        timing: Timing::default(),
    });
    let core = core::Core::new(shared, secrets.clone())?;

    let start_hidden = minimized && !cfg.servers.is_empty();
    let icon = icon::rgba(icon::IconState::Normal, 64);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ntfy-tray")
            .with_inner_size([780.0, 600.0])
            .with_min_inner_size([560.0, 420.0])
            .with_visible(!start_hidden)
            .with_icon(egui::IconData { rgba: icon, width: 64, height: 64 }),
        ..Default::default()
    };

    tracing::info!("starting (hidden: {start_hidden}, servers: {})", cfg.servers.len());
    let tray_ctx = ctx.clone();
    eframe::run_native_ext(
        "ntfy-tray",
        options,
        Some(ctx),
        Box::new(move |_cc| {
            // The tray icon has to be created on this thread, once the window system is running.
            let tray = match ui::build_tray(cfg.general.paused) {
                Ok(t) => {
                    ui::wire_tray_events(&t, tray_tx, tray_ctx);
                    Some(t)
                }
                Err(e) => {
                    tracing::error!("cannot create the tray icon: {e:#}");
                    None
                }
            };
            Ok(Box::new(ui::NtfyApp::new(ui::AppParts {
                dirs: dirs.clone(),
                cfg,
                core,
                secrets,
                state,
                events: event_rx,
                tray_cmds: tray_rx,
                tray,
                paused,
                startup_notice,
                start_hidden,
                tab,
            })))
        }),
    )
    .map_err(|e| anyhow::anyhow!("the window system failed: {e}"))?;
    drop(instance);
    Ok(())
}

/// The first time it runs, the app starts with Windows (the Settings tab turns that off, and that choice is
/// kept). Afterwards it only repairs the entry if the program has been moved.
fn first_run_autostart(dirs: &AppDirs, cfg: &mut Config) {
    if !autostart::Autostart::allowed() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let startup = autostart::Autostart::new();
    if !cfg.general.autostart_initialised {
        match startup.set_enabled(true, &exe) {
            Ok(()) => {
                cfg.general.autostart_initialised = true;
                if let Err(e) = cfg.save(&dirs.config_file) {
                    tracing::warn!("could not save the settings: {e:#}");
                }
            }
            Err(e) => tracing::warn!("could not set up starting with Windows: {e:#}"),
        }
    } else if startup.is_enabled()
        && !startup.points_to(&exe)
        && let Err(e) = startup.set_enabled(true, &exe)
    {
        tracing::warn!("could not update the startup entry: {e:#}");
    }
}

/// A damaged settings file is kept (renamed) and the defaults are used, so it is never silently overwritten.
fn load_config(dirs: &AppDirs) -> (Config, Option<String>) {
    match Config::load(&dirs.config_file) {
        Ok(cfg) => (cfg, None),
        Err(e) => {
            tracing::error!("the settings file could not be read");
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let backup = dirs.config_file.with_extension(format!("toml.broken-{stamp}"));
            let kept = std::fs::rename(&dirs.config_file, &backup).is_ok();
            let note = if kept {
                format!(
                    "Your settings file could not be read ({e:#}). It was kept as {} and empty settings are in use.",
                    backup.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
                )
            } else {
                format!("Your settings file could not be read ({e:#}). Empty settings are in use; fix or delete the file to continue.")
            };
            (Config::default(), Some(note))
        }
    }
}

/// Logs go to a daily file under the local profile, seven days kept. They record what the program did (connections, errors),
/// never message text, titles, senders, tokens or topic names.
fn init_logging(dirs: &AppDirs) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_appender::rolling::{RollingFileAppender, Rotation};
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("ntfy-tray")
        .filename_suffix("log")
        .max_log_files(7)
        .build(&dirs.log_dir)
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt().with_writer(writer).with_ansi(false).with_max_level(tracing::Level::INFO).init();
    std::panic::set_hook(Box::new(|info| {
        // The location only: a panic message could contain data.
        if let Some(l) = info.location() {
            tracing::error!("panic at {}:{}", l.file(), l.line());
        }
    }));
    Some(guard)
}
