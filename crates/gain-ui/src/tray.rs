//! System tray / menu bar icon and menu integration for `gain` daemon mode.
//!
//! - On Windows: runs a dedicated blocking Win32 message loop (`GetMessageW`) so the
//!   tray icon stays responsive at 0% idle CPU even when all Iced windows are closed.
//! - On macOS: creates a native `NSStatusItem` on the main AppKit thread.

#[cfg(any(windows, target_os = "macos"))]
use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::thread::{self, JoinHandle};

use iced::window;
#[cfg(any(windows, target_os = "macos"))]
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
#[cfg(any(windows, target_os = "macos"))]
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

#[cfg(any(windows, target_os = "macos"))]
const MENU_OPEN_ID: &str = "gain-tray-open";
#[cfg(any(windows, target_os = "macos"))]
const MENU_CHECK_UPDATES_ID: &str = "gain-tray-check-updates";
#[cfg(any(windows, target_os = "macos"))]
const MENU_QUIT_ID: &str = "gain-tray-quit";
const APP_ICON_SVG: &[u8] = include_bytes!("../assets/icons/app_icon.svg");

/// Actions triggered by interacting with the system tray icon or its menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    CheckUpdates,
    Quit,
}

/// Rasterizes `assets/icons/app_icon.svg` into straight (unpremultiplied) RGBA bytes
/// at `size × size` pixels for the system tray and Iced window icon.
pub fn rasterize_app_icon_rgba(size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(APP_ICON_SVG, &opts).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;

    let svg_size = tree.size();
    let sx = size as f32 / svg_size.width();
    let sy = size as f32 / svg_size.height();
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Convert premultiplied RGBA from `tiny_skia::Pixmap` to straight RGBA.
    let mut rgba = pixmap.take();
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u16;
        if a > 0 && a < 255 {
            px[0] = (((px[0] as u16) * 255 + a / 2) / a).min(255) as u8;
            px[1] = (((px[1] as u16) * 255 + a / 2) / a).min(255) as u8;
            px[2] = (((px[2] as u16) * 255 + a / 2) / a).min(255) as u8;
        }
    }

    Some((rgba, size, size))
}

/// Builds an Iced window icon from the embedded SVG app icon.
pub fn window_icon() -> Option<window::Icon> {
    let (rgba, w, h) = rasterize_app_icon_rgba(64)?;
    window::icon::from_rgba(rgba, w, h).ok()
}

/// Owns the system tray / menu bar icon and cleans it up on drop.
pub struct TrayHandle {
    #[cfg(windows)]
    thread_id: u32,
    #[cfg(windows)]
    quit_flag: Arc<AtomicBool>,
    #[cfg(windows)]
    join: Option<JoinHandle<()>>,
    #[cfg(target_os = "macos")]
    _tray_icon: tray_icon::TrayIcon,
}

impl TrayHandle {
    /// Spawns the system tray icon and invokes `on_action` on click, menu selection,
    /// or external single-instance wake/quit signals.
    #[cfg(windows)]
    pub fn spawn(
        wake_event_raw: Option<isize>,
        quit_event_raw: Option<isize>,
        on_action: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Option<Self> {
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{GetCurrentThreadId, INFINITE};
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
            PostQuitMessage, QS_ALLINPUT, TranslateMessage, WM_QUIT,
        };

        let on_action = Arc::new(on_action);
        let quit_flag = Arc::new(AtomicBool::new(false));

        let tray_cb = Arc::clone(&on_action);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                tray_cb(TrayAction::Open);
            }
            _ => {}
        }));

        let menu_cb = Arc::clone(&on_action);
        let menu_quit = Arc::clone(&quit_flag);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == MenuId::new(MENU_OPEN_ID) {
                menu_cb(TrayAction::Open);
            } else if event.id == MenuId::new(MENU_CHECK_UPDATES_ID) {
                menu_cb(TrayAction::CheckUpdates);
            } else if event.id == MenuId::new(MENU_QUIT_ID) {
                // Signal our own message loop to exit cleanly even if `PostThreadMessageW`
                // from the main thread arrives while `TrackPopupMenu` is still unwinding.
                menu_quit.store(true, Ordering::SeqCst);
                unsafe {
                    PostQuitMessage(0);
                }
                menu_cb(TrayAction::Quit);
            }
        }));

        let (tid_tx, tid_rx) = std::sync::mpsc::channel::<Option<u32>>();
        let loop_quit = Arc::clone(&quit_flag);
        let wake_cb = Arc::clone(&on_action);
        let join = thread::Builder::new()
            .name("gain-tray".into())
            .spawn(move || {
                let Some((rgba, w, h)) = rasterize_app_icon_rgba(32) else {
                    let _ = tid_tx.send(None);
                    return;
                };
                let Ok(icon) = Icon::from_rgba(rgba, w, h) else {
                    let _ = tid_tx.send(None);
                    return;
                };

                let menu = Menu::new();
                let open_item = MenuItem::with_id(MENU_OPEN_ID, "Open", true, None);
                let check_updates_item =
                    MenuItem::with_id(MENU_CHECK_UPDATES_ID, "Check for Updates", true, None);
                let quit_item = MenuItem::with_id(MENU_QUIT_ID, "Quit", true, None);
                let _ = menu.append(&open_item);
                let _ = menu.append(&check_updates_item);
                let _ = menu.append(&quit_item);

                let Ok(_tray_icon) = TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_menu_on_left_click(false)
                    .with_tooltip("GainMixer")
                    .with_icon(icon)
                    .build()
                else {
                    let _ = tid_tx.send(None);
                    return;
                };

                let tid = unsafe { GetCurrentThreadId() };
                let _ = tid_tx.send(Some(tid));

                let mut msg = MSG::default();
                unsafe {
                    let mut handles: Vec<HANDLE> = Vec::with_capacity(2);
                    let mut actions: Vec<TrayAction> = Vec::with_capacity(2);
                    if let Some(raw) = wake_event_raw {
                        handles.push(HANDLE(raw as *mut core::ffi::c_void));
                        actions.push(TrayAction::Open);
                    }
                    if let Some(raw) = quit_event_raw {
                        handles.push(HANDLE(raw as *mut core::ffi::c_void));
                        actions.push(TrayAction::Quit);
                    }

                    if !handles.is_empty() {
                        while !loop_quit.load(Ordering::SeqCst) {
                            let wait = MsgWaitForMultipleObjects(
                                Some(&handles),
                                false,
                                INFINITE,
                                QS_ALLINPUT,
                            );
                            if let Some(offset) = wait.0.checked_sub(WAIT_OBJECT_0.0)
                                && (offset as usize) < handles.len()
                            {
                                let action = actions[offset as usize];
                                if action == TrayAction::Quit {
                                    loop_quit.store(true, Ordering::SeqCst);
                                    wake_cb(TrayAction::Quit);
                                    break;
                                }
                                wake_cb(action);
                            }
                            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                                if msg.message == WM_QUIT {
                                    loop_quit.store(true, Ordering::SeqCst);
                                    break;
                                }
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                                if loop_quit.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                        }
                    } else {
                        while !loop_quit.load(Ordering::SeqCst)
                            && GetMessageW(&mut msg, None, 0, 0).as_bool()
                        {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                            if loop_quit.load(Ordering::SeqCst) {
                                break;
                            }
                        }
                    }
                }
            })
            .ok()?;

        match tid_rx.recv().ok().flatten() {
            Some(thread_id) => Some(Self {
                thread_id,
                quit_flag,
                join: Some(join),
            }),
            None => {
                let _ = join.join();
                None
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn spawn(
        _wake_event_raw: Option<isize>,
        _quit_event_raw: Option<isize>,
        on_action: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Option<Self> {
        let on_action = Arc::new(on_action);

        let tray_cb = Arc::clone(&on_action);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                tray_cb(TrayAction::Open);
            }
            _ => {}
        }));

        let menu_cb = Arc::clone(&on_action);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == MenuId::new(MENU_OPEN_ID) {
                menu_cb(TrayAction::Open);
            } else if event.id == MenuId::new(MENU_CHECK_UPDATES_ID) {
                menu_cb(TrayAction::CheckUpdates);
            } else if event.id == MenuId::new(MENU_QUIT_ID) {
                menu_cb(TrayAction::Quit);
            }
        }));

        let (rgba, w, h) = rasterize_app_icon_rgba(36)?;
        let icon = Icon::from_rgba(rgba, w, h).ok()?;

        let menu = Menu::new();
        let open_item = MenuItem::with_id(MENU_OPEN_ID, "Open", true, None);
        let check_updates_item =
            MenuItem::with_id(MENU_CHECK_UPDATES_ID, "Check for Updates", true, None);
        let quit_item = MenuItem::with_id(MENU_QUIT_ID, "Quit", true, None);
        let _ = menu.append(&open_item);
        let _ = menu.append(&check_updates_item);
        let _ = menu.append(&quit_item);

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("GainMixer")
            .with_icon(icon)
            .build()
            .ok()?;

        Some(Self {
            _tray_icon: tray_icon,
        })
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn spawn(
        _wake_event_raw: Option<isize>,
        _quit_event_raw: Option<isize>,
        _on_action: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Option<Self> {
        None
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            self.quit_flag.store(true, Ordering::SeqCst);
            unsafe {
                use windows::Win32::Foundation::{LPARAM, WPARAM};
                use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_app_icon_svg() {
        let (rgba32, w32, h32) = rasterize_app_icon_rgba(32).expect("32px icon should rasterize");
        assert_eq!((w32, h32), (32, 32));
        assert_eq!(rgba32.len(), 32 * 32 * 4);
        assert!(rgba32.iter().any(|&b| b > 0));

        let (rgba64, w64, h64) = rasterize_app_icon_rgba(64).expect("64px icon should rasterize");
        assert_eq!((w64, h64), (64, 64));
        assert_eq!(rgba64.len(), 64 * 64 * 4);
    }
}
