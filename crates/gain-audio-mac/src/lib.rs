//! macOS CoreAudio Process Tap backend for `gain` (macOS 14.2+).
//!
//! Enumerates active CoreAudio client processes via `kAudioHardwarePropertyProcessObjectList`,
//! folds helper processes (e.g. Chromium / Electron audio services) into their owning GUI app,
//! and applies per-app volume and mute using private CoreAudio Process Taps
//! (`AudioHardwareCreateProcessTap` with `CATapMutedWhenTapped`) paired with private aggregate
//! devices and a lock-free, smoothed real-time IOProc.

#[cfg(target_os = "macos")]
mod ffi;
#[cfg(target_os = "macos")]
mod worker;

use std::fmt;
use std::sync::mpsc::Receiver;
#[cfg(target_os = "macos")]
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "macos")]
use std::thread;
use std::thread::JoinHandle;

use gain_core::{AudioBackend, AudioCommand, AudioEvent, AudioSession};

#[cfg(target_os = "macos")]
use worker::{InitialSnapshot, InternalMsg, run_coreaudio_thread};

/// Optional wakeup callback invoked whenever the CoreAudio worker emits an [`AudioEvent`].
pub type EventNotifier = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// Errors that can occur while initializing the macOS CoreAudio backend.
#[derive(Debug, Clone)]
pub enum MacAudioError {
    UnsupportedPlatform,
    WatcherInit,
    ThreadSpawn(String),
    StartupFailed,
}

impl fmt::Display for MacAudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "MacosAudioBackend is only supported on macOS")
            }
            Self::WatcherInit => {
                write!(f, "failed to initialize CoreAudio property watcher")
            }
            Self::ThreadSpawn(msg) => {
                write!(f, "failed to spawn CoreAudio worker thread: {msg}")
            }
            Self::StartupFailed => {
                write!(f, "CoreAudio worker thread exited before completing startup")
            }
        }
    }
}

impl std::error::Error for MacAudioError {}

/// Live macOS CoreAudio backend implementing [`gain_core::AudioBackend`].
pub struct MacosAudioBackend {
    device_name: String,
    master_volume: f32,
    master_muted: bool,
    sessions: Vec<AudioSession>,
    #[cfg(target_os = "macos")]
    internal_tx: Sender<InternalMsg>,
    event_rx: Receiver<AudioEvent>,
    on_event: EventNotifier,
    worker: Option<JoinHandle<()>>,
}

impl MacosAudioBackend {
    pub fn new() -> Result<Self, MacAudioError> {
        Self::new_with_notifier(None)
    }

    #[cfg(target_os = "macos")]
    pub fn new_with_notifier(
        notifier: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, MacAudioError> {
        let (internal_tx, internal_rx) = mpsc::channel::<InternalMsg>();
        let (event_tx, event_rx) = mpsc::channel::<AudioEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<InitialSnapshot, MacAudioError>>();

        let on_event: EventNotifier = Arc::new(Mutex::new(notifier));
        let worker_tx = internal_tx.clone();
        let worker_notifier = Arc::clone(&on_event);

        let worker = thread::Builder::new()
            .name("gain-coreaudio".into())
            .spawn(move || {
                run_coreaudio_thread(worker_tx, internal_rx, event_tx, worker_notifier, ready_tx);
            })
            .map_err(|e| MacAudioError::ThreadSpawn(e.to_string()))?;

        let snapshot = ready_rx
            .recv()
            .map_err(|_| MacAudioError::StartupFailed)??;

        let mut sessions = snapshot.sessions;
        sessions.sort_by_key(|s| s.id);

        Ok(Self {
            device_name: snapshot.device_name,
            master_volume: snapshot.master_volume,
            master_muted: snapshot.master_muted,
            sessions,
            internal_tx,
            event_rx,
            on_event,
            worker: Some(worker),
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub fn new_with_notifier(
        _notifier: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, MacAudioError> {
        Err(MacAudioError::UnsupportedPlatform)
    }

    pub fn set_on_event(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.on_event.lock() {
            *guard = Some(notifier);
        }
    }

    pub fn master_volume(&self) -> f32 {
        self.master_volume
    }

    pub fn master_muted(&self) -> bool {
        self.master_muted
    }

    /// Stops all active taps and shuts down the CoreAudio worker cleanly.
    pub fn shutdown(&mut self) {
        #[cfg(target_os = "macos")]
        {
            let _ = self.internal_tx.send(InternalMsg::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }

    fn apply_event_to_cache(&mut self, event: &AudioEvent) {
        match event {
            AudioEvent::DeviceChanged { name } => {
                self.device_name = name.clone();
            }
            AudioEvent::MasterChanged { volume, muted } => {
                self.master_volume = *volume;
                self.master_muted = *muted;
            }
            AudioEvent::SessionCreated(session) => {
                if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == session.id) {
                    *existing = session.clone();
                } else {
                    self.sessions.push(session.clone());
                }
            }
            AudioEvent::SessionUpdated(session) => {
                if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == session.id) {
                    *existing = session.clone();
                }
            }
            AudioEvent::SessionRemoved(id) => {
                self.sessions.retain(|s| s.id != *id);
            }
            AudioEvent::ExternalVolumeChanged {
                session_id,
                volume,
                muted,
            } => {
                if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == *session_id) {
                    existing.volume = *volume;
                    existing.muted = *muted;
                }
            }
        }
    }
}

/// Brings the macOS application to the foreground (used when opening from the menu bar).
pub fn activate_app() {
    #[cfg(target_os = "macos")]
    ffi::activate_app();
}

impl AudioBackend for MacosAudioBackend {
    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn sessions(&self) -> &[AudioSession] {
        &self.sessions
    }

    fn send_command(&mut self, cmd: AudioCommand) {
        match &cmd {
            AudioCommand::SetMasterVolume(v) => self.master_volume = v.clamp(0.0, 1.0),
            AudioCommand::SetMasterMute(m) => self.master_muted = *m,
            AudioCommand::SetSessionVolume { session_id, volume } => {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == *session_id) {
                    s.volume = volume.clamp(0.0, 1.0);
                }
            }
            AudioCommand::SetSessionMute { session_id, muted } => {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == *session_id) {
                    s.muted = *muted;
                }
            }
            AudioCommand::Refresh => {}
        }

        #[cfg(target_os = "macos")]
        {
            let _ = self.internal_tx.send(InternalMsg::Command(cmd));
        }
    }

    fn drain_events(&mut self) -> Vec<AudioEvent> {
        let mut events = Vec::new();
        while let Ok(evt) = self.event_rx.try_recv() {
            self.apply_event_to_cache(&evt);
            events.push(evt);
        }
        events
    }
}

impl Drop for MacosAudioBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn initializes_enumerates_and_shuts_down_cleanly() {
        let mut backend = MacosAudioBackend::new().expect("CoreAudio backend should initialize");
        assert!(!backend.device_name().is_empty());
        assert!((0.0..=1.0).contains(&backend.master_volume()));
        // Sending Refresh and draining should succeed without panicking or creating any taps.
        backend.send_command(AudioCommand::Refresh);
        let _ = backend.drain_events();
        for s in backend.sessions() {
            println!(
                "session {:?}: pid={} exe={} title={}",
                s.id, s.pid, s.exe, s.title
            );
        }
        drop(backend);
    }
}
