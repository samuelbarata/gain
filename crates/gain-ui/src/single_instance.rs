//! Single-instance enforcement and graceful external shutdown for GainMixer.
//!
//! - On Windows: uses a per-session named Mutex (`Local\GainMixer_SingleInstance`) paired
//!   with named auto-reset Events (`Local\GainMixer_ShowWindow`, `Local\GainMixer_Quit`).
//! - On macOS: uses a per-user Unix domain socket (`$TMPDIR/gainmixer-instance.sock`)
//!   accepting `show` and `quit` commands.

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent,
    };
    use windows_core::w;

    const MUTEX_NAME: windows_core::PCWSTR = w!("Local\\GainMixer_SingleInstance");
    const WAKE_EVENT_NAME: windows_core::PCWSTR = w!("Local\\GainMixer_ShowWindow");
    const QUIT_EVENT_NAME: windows_core::PCWSTR = w!("Local\\GainMixer_Quit");

    pub struct SingleInstanceGuard {
        mutex: HANDLE,
        wake_event: HANDLE,
        quit_event: HANDLE,
    }

    // SAFETY: Win32 kernel object handles (`HANDLE`) are process-wide and safe to move across threads.
    unsafe impl Send for SingleInstanceGuard {}

    impl SingleInstanceGuard {
        /// Attempts to acquire the single-instance mutex.
        ///
        /// Returns `Some(guard)` if this is the primary instance, or `None` after
        /// signaling the already-running instance to show its window.
        pub fn acquire() -> Option<Self> {
            unsafe {
                let Ok(mutex) = CreateMutexW(None, false, MUTEX_NAME) else {
                    // Fail open if mutex creation fails unexpectedly.
                    return Some(Self {
                        mutex: HANDLE::default(),
                        wake_event: HANDLE::default(),
                        quit_event: HANDLE::default(),
                    });
                };

                if GetLastError() == ERROR_ALREADY_EXISTS {
                    if let Ok(evt) = OpenEventW(EVENT_MODIFY_STATE, false, WAKE_EVENT_NAME) {
                        let _ = SetEvent(evt);
                        let _ = CloseHandle(evt);
                    }
                    let _ = CloseHandle(mutex);
                    return None;
                }

                let wake_event = CreateEventW(None, false, false, WAKE_EVENT_NAME)
                    .unwrap_or_else(|_| HANDLE::default());
                let quit_event = CreateEventW(None, false, false, QUIT_EVENT_NAME)
                    .unwrap_or_else(|_| HANDLE::default());

                Some(Self {
                    mutex,
                    wake_event,
                    quit_event,
                })
            }
        }

        /// Signals any running GainMixer instance to flush config and exit cleanly.
        pub fn signal_quit() -> bool {
            unsafe {
                if let Ok(evt) = OpenEventW(EVENT_MODIFY_STATE, false, QUIT_EVENT_NAME) {
                    let ok = SetEvent(evt).is_ok();
                    let _ = CloseHandle(evt);
                    ok
                } else {
                    false
                }
            }
        }

        pub fn wake_event_raw(&self) -> Option<isize> {
            if self.wake_event.is_invalid() {
                None
            } else {
                Some(self.wake_event.0 as isize)
            }
        }

        pub fn quit_event_raw(&self) -> Option<isize> {
            if self.quit_event.is_invalid() {
                None
            } else {
                Some(self.quit_event.0 as isize)
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.quit_event.is_invalid() {
                    let _ = CloseHandle(self.quit_event);
                }
                if !self.wake_event.is_invalid() {
                    let _ = CloseHandle(self.wake_event);
                }
                if !self.mutex.is_invalid() {
                    let _ = CloseHandle(self.mutex);
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use crate::tray::TrayAction;

    fn socket_path() -> PathBuf {
        std::env::temp_dir().join("gainmixer-instance.sock")
    }

    #[derive(Clone)]
    pub struct UnixWakeSource(Arc<Mutex<Option<UnixListener>>>);

    impl std::fmt::Debug for UnixWakeSource {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("UnixWakeSource")
        }
    }

    impl UnixWakeSource {
        /// Spawns a blocking background listener forwarding `show` / `quit` commands.
        pub fn start(&self, on_action: impl Fn(TrayAction) + Send + Sync + 'static) {
            let Some(listener) = self.0.lock().ok().and_then(|mut g| g.take()) else {
                return;
            };
            let _ = thread::Builder::new()
                .name("gain-instance-ipc".into())
                .spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let mut reader = BufReader::new(stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_ok() {
                            match line.trim() {
                                "show" => on_action(TrayAction::Open),
                                "quit" => {
                                    on_action(TrayAction::Quit);
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                });
        }
    }

    pub struct SingleInstanceGuard {
        socket_path: PathBuf,
        wake_source: Option<UnixWakeSource>,
    }

    impl SingleInstanceGuard {
        pub fn acquire() -> Option<Self> {
            let path = socket_path();
            if let Ok(mut stream) = UnixStream::connect(&path) {
                let _ = stream.write_all(b"show\n");
                return None;
            }

            let _ = fs::remove_file(&path);
            let listener = UnixListener::bind(&path).ok();
            let wake_source = listener.map(|l| UnixWakeSource(Arc::new(Mutex::new(Some(l)))));

            Some(Self {
                socket_path: path,
                wake_source,
            })
        }

        pub fn signal_quit() -> bool {
            let path = socket_path();
            if let Ok(mut stream) = UnixStream::connect(&path) {
                stream.write_all(b"quit\n").is_ok()
            } else {
                false
            }
        }

        pub fn wake_event_raw(&self) -> Option<isize> {
            None
        }

        pub fn quit_event_raw(&self) -> Option<isize> {
            None
        }

        pub fn unix_wake_source(&self) -> Option<UnixWakeSource> {
            self.wake_source.clone()
        }

        pub fn cleanup() {
            let _ = fs::remove_file(socket_path());
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod non_win {
    pub struct SingleInstanceGuard;

    impl SingleInstanceGuard {
        pub fn acquire() -> Option<Self> {
            Some(Self)
        }

        pub fn signal_quit() -> bool {
            false
        }

        pub fn wake_event_raw(&self) -> Option<isize> {
            None
        }

        pub fn quit_event_raw(&self) -> Option<isize> {
            None
        }
    }
}

#[cfg(target_os = "macos")]
pub use mac::{SingleInstanceGuard, UnixWakeSource};
#[cfg(not(any(windows, target_os = "macos")))]
pub use non_win::SingleInstanceGuard;
#[cfg(windows)]
pub use win::SingleInstanceGuard;
