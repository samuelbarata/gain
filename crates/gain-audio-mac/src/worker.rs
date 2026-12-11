//! Dedicated CoreAudio worker thread managing macOS audio devices, grouped app sessions,
//! and per-session CoreAudio Process Taps (`CATapMutedWhenTapped`).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::mpsc::{Receiver, Sender};

use gain_core::{AudioCommand, AudioEvent, AudioSession, SessionId};

use crate::ffi::{
    self, EVENT_DEFAULT_DEVICE_CHANGED, EVENT_DEVICE_FORMAT_CHANGED, EVENT_MASTER_CHANGED,
    EVENT_PROCESS_LIST_CHANGED, EVENT_PROCESS_RUNNING_CHANGED, ProcessInfo, TapHandle,
    WatcherHandle, format_osstatus,
};
use crate::{EventNotifier, MacAudioError};

pub enum InternalMsg {
    Command(AudioCommand),
    DefaultDeviceChanged,
    ProcessListChanged,
    MasterChanged,
    ProcessRunningChanged,
    DeviceFormatChanged,
    Shutdown,
}

pub struct InitialSnapshot {
    pub device_name: String,
    pub master_volume: f32,
    pub master_muted: bool,
    pub sessions: Vec<AudioSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SessionKey {
    AppPid(u32),
    SystemSounds,
    RawPid(u32),
}

struct GroupedCandidate {
    key: SessionKey,
    pid: u32,
    exe: String,
    title: String,
    member_object_ids: Vec<u32>,
    is_running_output: bool,
    is_regular_app: bool,
    is_system_sounds: bool,
    output_device_id: u32,
}

struct TrackedSession {
    key: SessionKey,
    data: AudioSession,
    member_object_ids: Vec<u32>,
    is_running_output: bool,
    is_system_sounds: bool,
    output_device_id: u32,
    tap: Option<TapHandle>,
    last_tap_error: Option<i32>,
}

struct MacWorker {
    event_tx: Sender<AudioEvent>,
    on_event: EventNotifier,
    watcher: Option<WatcherHandle>,
    default_output_device: u32,
    default_system_device: u32,
    device_name: String,
    master_volume: f32,
    master_muted: bool,
    has_hw_volume: bool,
    has_hw_mute: bool,
    next_session_id: u64,
    sessions: HashMap<SessionId, TrackedSession>,
    key_to_id: HashMap<SessionKey, SessionId>,
    seen_running_keys: HashSet<SessionKey>,
    watched_object_ids: Vec<u32>,
}

impl MacWorker {
    fn emit(&self, event: AudioEvent) {
        let _ = self.event_tx.send(event);
        if let Ok(guard) = self.on_event.lock()
            && let Some(cb) = guard.as_ref()
        {
            cb();
        }
    }

    fn own_aggregate_devices(&self) -> HashSet<u32> {
        self.sessions
            .values()
            .filter_map(|t| t.tap.as_ref().map(TapHandle::aggregate_device_id))
            .filter(|&id| id != 0)
            .collect()
    }

    fn refresh_default_device(&mut self, emit_events: bool, rebuild_taps: bool) {
        let new_dev = ffi::default_output_device();
        let new_sys = ffi::default_system_output_device();
        let new_name = if new_dev != 0 {
            ffi::device_name(new_dev).unwrap_or_else(|| "Default Audio Output".to_string())
        } else {
            "No audio output device".to_string()
        };

        let device_changed = new_dev != self.default_output_device || new_name != self.device_name;
        let sys_changed = new_sys != self.default_system_device;

        self.default_output_device = new_dev;
        self.default_system_device = new_sys;
        self.device_name = new_name.clone();

        if let Some(watcher) = &mut self.watcher {
            watcher.set_device(new_dev);
        }

        let (hw_vol, has_hw_vol) = if new_dev != 0 {
            ffi::device_volume(new_dev)
        } else {
            (1.0, false)
        };
        let (hw_mute, has_hw_mute) = if new_dev != 0 {
            ffi::device_mute(new_dev)
        } else {
            (false, false)
        };

        self.has_hw_volume = has_hw_vol;
        self.has_hw_mute = has_hw_mute;
        if has_hw_vol {
            self.master_volume = hw_vol;
        } else if device_changed {
            self.master_volume = 1.0;
        }
        if has_hw_mute {
            self.master_muted = hw_mute;
        } else if device_changed {
            self.master_muted = false;
        }

        if emit_events {
            if device_changed {
                self.emit(AudioEvent::DeviceChanged { name: new_name });
            }
            self.emit(AudioEvent::MasterChanged {
                volume: self.master_volume,
                muted: self.master_muted,
            });
        }

        if rebuild_taps || device_changed || sys_changed {
            self.rebuild_all_taps();
        }
    }

    fn refresh_master_from_hw(&mut self) {
        if self.default_output_device == 0 {
            return;
        }
        let mut changed = false;
        if self.has_hw_volume {
            let (vol, supported) = ffi::device_volume(self.default_output_device);
            if supported && (vol - self.master_volume).abs() > 1e-4 {
                self.master_volume = vol;
                changed = true;
            }
        }
        if self.has_hw_mute {
            let (muted, supported) = ffi::device_mute(self.default_output_device);
            if supported && muted != self.master_muted {
                self.master_muted = muted;
                changed = true;
            }
        }
        if changed {
            self.emit(AudioEvent::MasterChanged {
                volume: self.master_volume,
                muted: self.master_muted,
            });
        }
    }

    fn sync_processes(&mut self, emit_events: bool) {
        let raw_procs = ffi::list_processes();
        let own_aggs = self.own_aggregate_devices();

        let mut all_obj_ids: Vec<u32> = raw_procs.iter().map(|p| p.object_id).collect();
        all_obj_ids.sort_unstable();
        all_obj_ids.dedup();
        if all_obj_ids != self.watched_object_ids {
            if let Some(watcher) = &mut self.watcher {
                watcher.set_processes(&all_obj_ids);
            }
            self.watched_object_ids = all_obj_ids;
        }

        let candidates = group_processes(&raw_procs, &own_aggs);

        let mut alive_keys: HashSet<SessionKey> = HashSet::new();
        for cand in &candidates {
            if cand.is_running_output {
                self.seen_running_keys.insert(cand.key);
            }
        }

        // Remove sessions whose CoreAudio processes no longer exist.
        let present_keys: HashSet<SessionKey> = candidates.iter().map(|c| c.key).collect();
        let stale_ids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, tracked)| !present_keys.contains(&tracked.key))
            .map(|(&id, _)| id)
            .collect();

        for sid in stale_ids {
            if let Some(removed) = self.sessions.remove(&sid) {
                self.key_to_id.remove(&removed.key);
                self.seen_running_keys.remove(&removed.key);
                drop(removed.tap);
                if emit_events {
                    self.emit(AudioEvent::SessionRemoved(sid));
                }
            }
        }

        for cand in candidates {
            let visible = cand.is_running_output
                || cand.is_regular_app
                || cand.is_system_sounds
                || self.seen_running_keys.contains(&cand.key)
                || self.key_to_id.contains_key(&cand.key);

            if !visible {
                continue;
            }
            alive_keys.insert(cand.key);

            if let Some(&sid) = self.key_to_id.get(&cand.key) {
                let mut metadata_changed = false;
                let mut members_changed = false;
                let mut running_changed = false;
                let mut device_changed = false;

                if let Some(tracked) = self.sessions.get_mut(&sid) {
                    if tracked.data.exe != cand.exe && !cand.exe.is_empty() {
                        tracked.data.exe = cand.exe;
                        metadata_changed = true;
                    }
                    if tracked.data.title != cand.title && !cand.title.is_empty() {
                        tracked.data.title = cand.title;
                        metadata_changed = true;
                    }
                    if tracked.member_object_ids != cand.member_object_ids {
                        tracked.member_object_ids = cand.member_object_ids;
                        members_changed = true;
                    }
                    if tracked.is_running_output != cand.is_running_output {
                        tracked.is_running_output = cand.is_running_output;
                        running_changed = true;
                    }
                    if cand.output_device_id != 0
                        && tracked.output_device_id != cand.output_device_id
                    {
                        tracked.output_device_id = cand.output_device_id;
                        device_changed = true;
                    }
                }

                if members_changed || running_changed || device_changed {
                    self.sync_session_tap(sid, members_changed, device_changed);
                }

                if metadata_changed
                    && emit_events
                    && let Some(tracked) = self.sessions.get(&sid)
                {
                    self.emit(AudioEvent::SessionUpdated(tracked.data.clone()));
                }
            } else {
                let sid = SessionId(self.next_session_id);
                self.next_session_id += 1;

                let session = AudioSession {
                    id: sid,
                    pid: cand.pid,
                    exe: cand.exe,
                    title: cand.title,
                    volume: 1.0,
                    muted: false,
                };

                self.key_to_id.insert(cand.key, sid);
                self.sessions.insert(
                    sid,
                    TrackedSession {
                        key: cand.key,
                        data: session.clone(),
                        member_object_ids: cand.member_object_ids,
                        is_running_output: cand.is_running_output,
                        is_system_sounds: cand.is_system_sounds,
                        output_device_id: cand.output_device_id,
                        tap: None,
                        last_tap_error: None,
                    },
                );

                if emit_events {
                    self.emit(AudioEvent::SessionCreated(session));
                }
            }
        }

        self.seen_running_keys.retain(|k| alive_keys.contains(k));
    }

    fn effective_tap_gain(&self, tracked: &TrackedSession) -> (f32, bool) {
        let session_gain = if tracked.data.muted {
            0.0
        } else {
            tracked.data.volume.clamp(0.0, 1.0)
        };
        let sw_master = if self.has_hw_volume {
            1.0
        } else {
            self.master_volume.clamp(0.0, 1.0)
        };
        let sw_master_muted = !self.has_hw_mute && self.master_muted;
        let effective = if sw_master_muted {
            0.0
        } else {
            (session_gain * sw_master).clamp(0.0, 1.0)
        };
        let needs_tap = effective < 0.999 || tracked.data.muted || sw_master_muted;
        (effective, needs_tap)
    }

    fn target_output_device_for(&self, tracked: &TrackedSession) -> u32 {
        if tracked.output_device_id != 0 {
            return tracked.output_device_id;
        }
        if tracked.is_system_sounds && self.default_system_device != 0 {
            return self.default_system_device;
        }
        self.default_output_device
    }

    fn sync_session_tap(
        &mut self,
        session_id: SessionId,
        members_changed: bool,
        force_rebuild: bool,
    ) {
        let Some(tracked) = self.sessions.get(&session_id) else {
            return;
        };
        let (gain, needs_tap) = self.effective_tap_gain(tracked);
        let target_dev = self.target_output_device_for(tracked);

        let Some(tracked) = self.sessions.get_mut(&session_id) else {
            return;
        };

        if !needs_tap || target_dev == 0 || tracked.member_object_ids.is_empty() {
            if tracked.tap.is_some() {
                tracked.tap = None;
            }
            tracked.last_tap_error = None;
            return;
        }

        if let Some(tap) = &mut tracked.tap {
            if force_rebuild || tap.output_device_id() != target_dev {
                tracked.tap = None;
            } else {
                if members_changed
                    && tap.update_processes(&tracked.member_object_ids).is_err()
                {
                    tracked.tap = None;
                }
                if let Some(tap) = &mut tracked.tap {
                    tap.set_gain(gain);
                    return;
                }
            }
        }

        // Pre-arm idle taps with `tap_auto_start = true` so CoreAudio does not keep
        // hardware awake until the process begins outputting audio; start immediately
        // when the process is already mid-stream.
        let tap_auto_start = !tracked.is_running_output;
        match TapHandle::create(
            session_id.0,
            &tracked.member_object_ids,
            target_dev,
            gain,
            tap_auto_start,
        ) {
            Ok(tap) => {
                tracked.tap = Some(tap);
                tracked.last_tap_error = None;
            }
            Err(status) => {
                if tracked.last_tap_error != Some(status) {
                    eprintln!(
                        "gain: failed to create macOS CoreAudio tap for {} (pid {}): OSStatus {}. \
                         Ensure GainMixer has 'System Audio Recording Only' permission in System Settings > Privacy & Security.",
                        tracked.data.display_name(),
                        tracked.data.pid,
                        format_osstatus(status),
                    );
                    tracked.last_tap_error = Some(status);
                }
            }
        }
    }

    fn sync_all_taps(&mut self) {
        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for sid in ids {
            self.sync_session_tap(sid, false, false);
        }
    }

    fn rebuild_all_taps(&mut self) {
        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        for sid in ids {
            let had_tap = self
                .sessions
                .get(&sid)
                .is_some_and(|t| t.tap.is_some());
            if had_tap {
                self.sync_session_tap(sid, false, true);
            }
        }
    }

    fn refresh_titles(&mut self) {
        let mut updates = Vec::new();
        for tracked in self.sessions.values_mut() {
            if tracked.is_system_sounds {
                continue;
            }
            if let Some(title) = ffi::window_title(tracked.data.pid)
                && title != tracked.data.title
            {
                tracked.data.title = title;
                updates.push(tracked.data.clone());
            }
        }
        for session in updates {
            self.emit(AudioEvent::SessionUpdated(session));
        }
    }

    fn handle_commands(&mut self, cmds: Vec<AudioCommand>) {
        let mut dirty_sessions = HashSet::new();
        let mut sync_all = false;
        let mut needs_refresh = false;

        for cmd in cmds {
            match cmd {
                AudioCommand::SetSessionVolume { session_id, volume } => {
                    let vol = volume.clamp(0.0, 1.0);
                    if let Some(tracked) = self.sessions.get_mut(&session_id) {
                        tracked.data.volume = vol;
                        dirty_sessions.insert(session_id);
                    }
                }
                AudioCommand::SetSessionMute { session_id, muted } => {
                    if let Some(tracked) = self.sessions.get_mut(&session_id) {
                        tracked.data.muted = muted;
                        dirty_sessions.insert(session_id);
                    }
                }
                AudioCommand::SetMasterVolume(volume) => {
                    let vol = volume.clamp(0.0, 1.0);
                    self.master_volume = vol;
                    if self.has_hw_volume && self.default_output_device != 0 {
                        ffi::set_device_volume(self.default_output_device, vol);
                    } else {
                        sync_all = true;
                    }
                }
                AudioCommand::SetMasterMute(muted) => {
                    self.master_muted = muted;
                    if self.has_hw_mute && self.default_output_device != 0 {
                        ffi::set_device_mute(self.default_output_device, muted);
                    } else {
                        sync_all = true;
                    }
                }
                AudioCommand::Refresh => {
                    needs_refresh = true;
                }
            }
        }

        if needs_refresh {
            self.refresh_titles();
            self.sync_processes(true);
        }

        if sync_all {
            self.sync_all_taps();
        } else {
            for sid in dirty_sessions {
                self.sync_session_tap(sid, false, false);
            }
        }
    }
}

impl Drop for MacWorker {
    fn drop(&mut self) {
        // Destroy all process taps before tearing down the watcher so audio returns
        // cleanly to direct hardware playback.
        for tracked in self.sessions.values_mut() {
            tracked.tap = None;
        }
        self.watcher = None;
    }
}

fn clean_display_text(s: &str) -> String {
    s.chars()
        .filter(|&c| !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn group_processes(procs: &[ProcessInfo], own_aggs: &HashSet<u32>) -> Vec<GroupedCandidate> {
    let mut by_key: HashMap<SessionKey, GroupedCandidate> = HashMap::new();

    for p in procs {
        let key = if p.is_system_sounds {
            SessionKey::SystemSounds
        } else if p.is_regular_app {
            SessionKey::AppPid(p.owner_pid)
        } else {
            SessionKey::RawPid(p.pid)
        };

        let output_dev = if p.output_device_id != 0 && !own_aggs.contains(&p.output_device_id) {
            p.output_device_id
        } else {
            0
        };

        let cleaned_win_title = clean_display_text(&p.window_title);
        let cleaned_app_name = clean_display_text(&p.app_name);
        let preferred_title = if !cleaned_win_title.is_empty() && !p.is_system_sounds {
            cleaned_win_title.clone()
        } else {
            cleaned_app_name.clone()
        };

        let exe = if !p.exe_path.trim().is_empty() {
            p.exe_path.clone()
        } else if !p.bundle_id.trim().is_empty() {
            p.bundle_id.clone()
        } else {
            cleaned_app_name.clone()
        };

        let entry = by_key.entry(key).or_insert_with(|| GroupedCandidate {
            key,
            pid: if p.is_regular_app { p.owner_pid } else { p.pid },
            exe: exe.clone(),
            title: preferred_title.clone(),
            member_object_ids: Vec::new(),
            is_running_output: false,
            is_regular_app: p.is_regular_app,
            is_system_sounds: p.is_system_sounds,
            output_device_id: output_dev,
        });

        entry.member_object_ids.push(p.object_id);
        entry.is_running_output |= p.is_running_output;
        entry.is_regular_app |= p.is_regular_app;
        entry.is_system_sounds |= p.is_system_sounds;
        if output_dev != 0 && (entry.output_device_id == 0 || p.is_running_output) {
            entry.output_device_id = output_dev;
        }
        if entry.exe.is_empty() && !exe.is_empty() {
            entry.exe = exe;
        }
        if !cleaned_win_title.is_empty() && !p.is_system_sounds {
            entry.title = cleaned_win_title;
        }
    }

    let mut out: Vec<GroupedCandidate> = by_key.into_values().collect();
    for cand in &mut out {
        cand.member_object_ids.sort_unstable();
        cand.member_object_ids.dedup();
    }
    out.sort_by_key(|c| (c.pid, c.exe.clone()));
    out
}

extern "C" fn coreaudio_event_callback(user_data: *mut c_void, event_kind: u32, _object_id: u32) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` points to a heap-allocated `Sender<InternalMsg>` kept alive
    // until after `WatcherHandle` is dropped (which drains its serial dispatch queue).
    let tx = unsafe { &*(user_data as *const Sender<InternalMsg>) };
    let msg = match event_kind {
        EVENT_DEFAULT_DEVICE_CHANGED => InternalMsg::DefaultDeviceChanged,
        EVENT_PROCESS_LIST_CHANGED => InternalMsg::ProcessListChanged,
        EVENT_MASTER_CHANGED => InternalMsg::MasterChanged,
        EVENT_PROCESS_RUNNING_CHANGED => InternalMsg::ProcessRunningChanged,
        EVENT_DEVICE_FORMAT_CHANGED => InternalMsg::DeviceFormatChanged,
        _ => return,
    };
    let _ = tx.send(msg);
}

pub fn run_coreaudio_thread(
    internal_tx: Sender<InternalMsg>,
    internal_rx: Receiver<InternalMsg>,
    event_tx: Sender<AudioEvent>,
    on_event: EventNotifier,
    ready_tx: Sender<Result<InitialSnapshot, MacAudioError>>,
) {
    // Heap-allocate the callback sender so its address stays stable across the watcher's life.
    let cb_tx = Box::into_raw(Box::new(internal_tx));
    let watcher = unsafe { WatcherHandle::new(coreaudio_event_callback, cb_tx as *mut c_void) };
    let Some(watcher) = watcher else {
        unsafe {
            drop(Box::from_raw(cb_tx));
        }
        let _ = ready_tx.send(Err(MacAudioError::WatcherInit));
        return;
    };

    let mut worker = MacWorker {
        event_tx,
        on_event,
        watcher: Some(watcher),
        default_output_device: 0,
        default_system_device: 0,
        device_name: "No audio output device".to_string(),
        master_volume: 1.0,
        master_muted: false,
        has_hw_volume: false,
        has_hw_mute: false,
        next_session_id: 1,
        sessions: HashMap::new(),
        key_to_id: HashMap::new(),
        seen_running_keys: HashSet::new(),
        watched_object_ids: Vec::new(),
    };

    worker.refresh_default_device(false, false);
    worker.sync_processes(false);

    let mut initial_sessions: Vec<AudioSession> =
        worker.sessions.values().map(|t| t.data.clone()).collect();
    initial_sessions.sort_by_key(|s| s.id);

    let snapshot = InitialSnapshot {
        device_name: worker.device_name.clone(),
        master_volume: worker.master_volume,
        master_muted: worker.master_muted,
        sessions: initial_sessions,
    };
    let _ = ready_tx.send(Ok(snapshot));

    // Blocking event loop: 0% CPU when idle.
    while let Ok(first_msg) = internal_rx.recv() {
        let mut pending_cmds = Vec::new();
        let mut default_device_changed = false;
        let mut process_list_changed = false;
        let mut master_changed = false;
        let mut format_changed = false;
        let mut shutdown = false;

        let mut ingest = |msg: InternalMsg| -> bool {
            match msg {
                InternalMsg::Command(cmd) => pending_cmds.push(cmd),
                InternalMsg::DefaultDeviceChanged => default_device_changed = true,
                InternalMsg::ProcessListChanged | InternalMsg::ProcessRunningChanged => {
                    process_list_changed = true;
                }
                InternalMsg::MasterChanged => master_changed = true,
                InternalMsg::DeviceFormatChanged => format_changed = true,
                InternalMsg::Shutdown => {
                    shutdown = true;
                    return true;
                }
            }
            false
        };

        if !ingest(first_msg) {
            while let Ok(next_msg) = internal_rx.try_recv() {
                if ingest(next_msg) {
                    break;
                }
            }
        }

        if shutdown {
            break;
        }

        if default_device_changed {
            worker.refresh_default_device(true, true);
        } else if format_changed {
            worker.rebuild_all_taps();
        }

        if master_changed && !default_device_changed {
            worker.refresh_master_from_hw();
        }

        if process_list_changed {
            worker.sync_processes(true);
        }

        if !pending_cmds.is_empty() {
            worker.handle_commands(pending_cmds);
        }
    }

    // Drop `worker` (stopping taps and draining the watcher dispatch queue) BEFORE freeing `cb_tx`.
    drop(worker);
    unsafe {
        drop(Box::from_raw(cb_tx));
    }
}
