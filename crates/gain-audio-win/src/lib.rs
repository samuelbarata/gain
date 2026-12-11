//! Ergonomic Windows Core Audio (WASAPI) backend for `gain`.
//!
//! Encapsulates all COM audio interfaces (`IMMDeviceEnumerator`, `IMMDevice`,
//! `IAudioEndpointVolume`, `IAudioSessionManager2`, `IAudioSessionControl2`,
//! `ISimpleAudioVolume`) on a single dedicated MTA thread and communicates with
//! the rest of the application via `gain_core` commands and events.

#[cfg(windows)]
mod callbacks;
#[cfg(windows)]
mod com_thread;
#[cfg(windows)]
mod metadata;
#[cfg(windows)]
mod title_hook;

use std::fmt;
use std::sync::mpsc::Receiver;
#[cfg(windows)]
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::thread;
use std::thread::JoinHandle;

use gain_core::{AudioBackend, AudioCommand, AudioEvent, AudioSession};

#[cfg(windows)]
use com_thread::{InitialSnapshot, InternalMsg, run_com_thread};

/// Optional wakeup callback invoked whenever the WASAPI thread emits an [`AudioEvent`].
pub type EventNotifier = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// Errors that can occur while initializing the Windows WASAPI backend.
#[derive(Debug, Clone)]
pub enum WinAudioError {
    UnsupportedPlatform,
    ComInit(String),
    Enumerator(String),
    CallbackRegistration(String),
    ThreadSpawn(String),
    StartupFailed,
}

impl fmt::Display for WinAudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "WindowsAudioBackend is only supported on Windows")
            }
            Self::ComInit(msg) => write!(f, "COM initialization failed: {msg}"),
            Self::Enumerator(msg) => write!(f, "failed to create MMDeviceEnumerator: {msg}"),
            Self::CallbackRegistration(msg) => {
                write!(f, "failed to register WASAPI notification callback: {msg}")
            }
            Self::ThreadSpawn(msg) => write!(f, "failed to spawn WASAPI COM thread: {msg}"),
            Self::StartupFailed => write!(f, "WASAPI COM thread exited before completing startup"),
        }
    }
}

impl std::error::Error for WinAudioError {}

/// Live Windows WASAPI backend implementing [`gain_core::AudioBackend`].
pub struct WindowsAudioBackend {
    device_name: String,
    master_volume: f32,
    master_muted: bool,
    sessions: Vec<AudioSession>,
    #[cfg(windows)]
    internal_tx: Sender<InternalMsg>,
    event_rx: Receiver<AudioEvent>,
    on_event: EventNotifier,
    worker: Option<JoinHandle<()>>,
}

impl WindowsAudioBackend {
    /// Starts the dedicated MTA COM thread and enumerates the default output device
    /// and all active audio sessions.
    pub fn new() -> Result<Self, WinAudioError> {
        Self::new_with_notifier(None)
    }

    /// Starts the backend with an optional wakeup callback invoked whenever a new
    /// [`AudioEvent`] is pushed (enabling zero-polling UI / controller subscriptions).
    #[cfg(windows)]
    pub fn new_with_notifier(
        notifier: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, WinAudioError> {
        let (internal_tx, internal_rx) = mpsc::channel::<InternalMsg>();
        let (event_tx, event_rx) = mpsc::channel::<AudioEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<InitialSnapshot, WinAudioError>>();

        let on_event: EventNotifier = Arc::new(Mutex::new(notifier));
        let worker_tx = internal_tx.clone();
        let worker_notifier = Arc::clone(&on_event);

        let worker = thread::Builder::new()
            .name("gain-wasapi-mta".into())
            .spawn(move || {
                run_com_thread(worker_tx, internal_rx, event_tx, worker_notifier, ready_tx);
            })
            .map_err(|e| WinAudioError::ThreadSpawn(e.to_string()))?;

        let snapshot = ready_rx
            .recv()
            .map_err(|_| WinAudioError::StartupFailed)??;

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

    #[cfg(not(windows))]
    pub fn new_with_notifier(
        _notifier: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, WinAudioError> {
        Err(WinAudioError::UnsupportedPlatform)
    }

    /// Registers or replaces the wakeup callback invoked on every incoming [`AudioEvent`].
    pub fn set_on_event(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.on_event.lock() {
            *guard = Some(notifier);
        }
    }

    /// Returns the last known master volume (`0.0..=1.0`) of the default render endpoint.
    pub fn master_volume(&self) -> f32 {
        self.master_volume
    }

    /// Returns the last known master mute state of the default render endpoint.
    pub fn master_muted(&self) -> bool {
        self.master_muted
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

impl AudioBackend for WindowsAudioBackend {
    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn sessions(&self) -> &[AudioSession] {
        &self.sessions
    }

    fn send_command(&mut self, cmd: AudioCommand) {
        // Optimistically keep cached values aligned with commands we send.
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

        #[cfg(windows)]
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

impl Drop for WindowsAudioBackend {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let _ = self.internal_tx.send(InternalMsg::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn initializes_and_shuts_down_cleanly() {
        let mut backend = WindowsAudioBackend::new().expect("WASAPI backend should initialize");
        assert!(!backend.device_name().is_empty());
        assert!((0.0..=1.0).contains(&backend.master_volume()));
        // Sending Refresh and draining should succeed without panicking.
        backend.send_command(AudioCommand::Refresh);
        let _ = backend.drain_events();
        drop(backend);
    }
}
