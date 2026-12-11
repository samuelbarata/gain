#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod icons;
mod single_instance;
mod theme;
mod tray;
mod updater;
mod widgets;
mod win_actions;

use std::path::PathBuf;

use app::{GainApp, LaunchOptions};
use single_instance::SingleInstanceGuard;

fn main() -> iced::Result {
    let mut mock = false;
    let mut start_minimized = false;
    let mut quit_running = false;
    let mut screenshot_path: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mock" => mock = true,
            "--minimized" | "--tray" => start_minimized = true,
            "--quit" => quit_running = true,
            "--screenshot" => {
                if let Some(path) = args.next() {
                    screenshot_path = Some(PathBuf::from(path));
                }
            }
            other => {
                if let Some(path) = other.strip_prefix("--screenshot=") {
                    screenshot_path = Some(PathBuf::from(path));
                }
            }
        }
    }

    if quit_running {
        SingleInstanceGuard::signal_quit();
        return Ok(());
    }

    let mut opts = LaunchOptions {
        mock,
        start_minimized: start_minimized && screenshot_path.is_none(),
        screenshot_path,
        wake_event_raw: None,
        quit_event_raw: None,
        #[cfg(target_os = "macos")]
        unix_wake_source: None,
    };

    // Enforce single instance for live runs (allow `--mock` / `--screenshot` alongside live GainMixer).
    let _instance_guard = if opts.mock || opts.screenshot_path.is_some() {
        None
    } else {
        match SingleInstanceGuard::acquire() {
            Some(guard) => {
                opts.wake_event_raw = guard.wake_event_raw();
                opts.quit_event_raw = guard.quit_event_raw();
                #[cfg(target_os = "macos")]
                {
                    opts.unix_wake_source = guard.unix_wake_source();
                }
                Some(guard)
            }
            None => return Ok(()),
        }
    };

    iced::daemon(
        move || GainApp::boot(opts.clone()),
        GainApp::update,
        GainApp::view,
    )
        .title(GainApp::title)
        .theme(GainApp::theme)
        .subscription(GainApp::subscription)
        .run()
}
