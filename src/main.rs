#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use aero::{agent, disk, graph, store};

mod action_panel;
mod app;
mod dictate;
mod editor;
mod picker;
mod rail;
mod selection;
mod skin;
mod tablet;

use gpui::*;
use gpui_component::Root;
use gpui_component_assets::Assets;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Cancel all remaining runtime work and bounded-wait for tracked workers and
/// private temp/audio cleanup on every application exit path (normal return,
/// startup failure, or panic caught in `main`).
fn shutdown_runtime() {
    let started = Instant::now();
    let deadline = started + SHUTDOWN_TIMEOUT;

    // Signal cancellation for any agent runs first (non-blocking), then
    // bounded-drain tracked Dictate speech/proposal workers, then wait for
    // every agent worker/reaper join to finish within the shared deadline.
    let _ = agent::shutdown_workers_for_exit(Duration::ZERO);
    let speech_budget = deadline.saturating_duration_since(Instant::now());
    let speech_drained = crate::dictate::shutdown_for_exit(speech_budget, true);
    if !speech_drained {
        eprintln!(
            "aero: speech cleanup did not finish within the shutdown deadline; remaining workers were cancelled"
        );
    }
    let agent_budget = deadline.saturating_duration_since(Instant::now());
    let agents_drained = agent::shutdown_workers_for_exit(agent_budget);
    if !agents_drained {
        eprintln!(
            "aero: agent cleanup did not finish within the shutdown deadline; remaining workers were cancelled"
        );
    }

    aero::private_temp::cleanup_abandoned_tempdirs();
    aero::speech::cleanup_abandoned_artifacts();
}

fn main() {
    let code = match catch_unwind(AssertUnwindSafe(run)) {
        Ok(code) => code,
        Err(payload) => {
            let detail = panic_detail(payload);
            report_error(
                "aero couldn't start",
                &format!(
                    "aero couldn't start because a required window or graphics component failed.\n\n{detail}"
                ),
            );
            1
        }
    };
    shutdown_runtime();
    if code != 0 {
        std::process::exit(code);
    }
}

fn panic_detail(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "an unexpected error occurred while starting aero".to_string()
    }
}

/// Report a startup/open-window failure both to stderr and, when a desktop is
/// available, through a native dialog. The dialog matters on Windows release
/// builds (where the console is hidden) and when launched from a macOS bundle.
fn report_error(title: &str, message: &str) {
    eprintln!("aero: {title}: {message}");
    let desktop = cfg!(any(target_os = "windows", target_os = "macos"))
        || ((std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()))
            && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|value| !value.is_empty()));
    if !desktop {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title(title)
            .set_description(message)
            .show();
    }));
}

fn open_main_window(cx: &mut App) -> anyhow::Result<()> {
    let bounds = Bounds::centered(None, size(px(1320.), px(860.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("aero".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        app_id: Some("aero".to_string()),
        window_min_size: Some(size(px(980.), px(660.))),
        ..Default::default()
    };

    cx.open_window(options, |window, cx| {
        window.set_app_id("aero");
        let view = cx.new(|cx| app::AeroApp::new(window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    })?;
    Ok(())
}

fn run() -> i32 {
    // Best-effort startup reclaim of abandoned, provably app-owned private
    // speech artifacts and repo-managed agent/proposal/selection temp roots
    // (old unlocked adjacent owner markers only; never live jobs).
    aero::private_temp::cleanup_abandoned_tempdirs();
    aero::speech::cleanup_abandoned_artifacts();
    let app = Application::new().with_assets(Assets);
    // On macOS closing the last window leaves the app (and its Dock icon)
    // running. Recreate the main window when the app is reopened from the Dock.
    app.on_reopen(|cx| {
        if !cx.windows().is_empty() {
            return;
        }
        if let Err(err) = open_main_window(cx) {
            report_error(
                "aero couldn't reopen its main window",
                &format!("failed to open the main window: {err:#}"),
            );
            cx.quit();
        }
    });

    app.run(|cx| {
        // gpui-component must be initialised before any of its widgets are created.
        gpui_component::init(cx);
        app::init_theme(cx);
        app::register_key_bindings(cx);

        if let Err(err) = open_main_window(cx) {
            report_error(
                "aero couldn't open its main window",
                &format!("failed to open the main window: {err:#}"),
            );
            // There is no window or event loop to service yet. On headless
            // Linux `cx.quit()` before `run` enters its loop would never stop
            // the loop, so terminate the failed startup directly.
            shutdown_runtime();
            std::process::exit(1);
        }
    });
    // `main` performs the belt-and-suspenders bounded worker/temp cleanup for
    // every return path, including this normal event-loop exit.
    0
}
