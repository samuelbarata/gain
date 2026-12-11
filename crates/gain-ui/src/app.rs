//! Main Iced application state, update loop, and views for `gain`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use gain_app::{ConfigStore, MixerController, default_config_path, load_or_default};
#[cfg(target_os = "macos")]
use gain_audio_mac::MacosAudioBackend;
#[cfg(windows)]
use gain_audio_win::WindowsAudioBackend;
use gain_core::{
    AudioBackend, AudioCommand, AudioEvent, AudioSession, CloseBehavior, DropPosition,
    EvaluatedRule, Group, GroupId, MatchReport, MidiButtonBinding, MidiButtonKind,
    MidiVolumeBinding, MidiVolumeKind, MixerItem, MockAudioBackend, MutedLedRingMode,
    RelativeEncoding, Rule, RuleDropTarget, RuleId, SessionId, VolumeScale, sample_mixer_config,
};
use gain_midi::{MidiEngine, MidiMessage};
use iced::alignment::{Horizontal, Vertical};
use iced::futures::channel::mpsc as futures_mpsc;
use iced::futures::{SinkExt, Stream, StreamExt};
use iced::keyboard::{self, Key, key::Named};
use iced::widget::{
    Column, Row, Space, button, checkbox, column, container, pick_list, row, scrollable, stack,
    text, text_input, tooltip,
};
use iced::{
    Alignment, Element, Event, Font, Length, Point, Size, Subscription, Task, Theme, Vector, event,
    mouse, stream, window,
};

use crate::icons;
use crate::theme;
use crate::tray::{TrayAction, TrayHandle, window_icon};
use crate::updater::{self, UpdateCheckResult};
use crate::widgets::{drag_handle, drop_zone, dual_slider, floating};
use crate::win_actions::{self, MediaKey};

/// Launch configuration parsed from CLI flags.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub mock: bool,
    pub start_minimized: bool,
    pub screenshot_path: Option<PathBuf>,
    pub wake_event_raw: Option<isize>,
    pub quit_event_raw: Option<isize>,
    #[cfg(target_os = "macos")]
    pub unix_wake_source: Option<crate::single_instance::UnixWakeSource>,
}

/// Runtime audio backend selector (live OS audio backend or simulated mock backend).
pub enum ActiveBackend {
    #[cfg(windows)]
    Windows(WindowsAudioBackend),
    #[cfg(target_os = "macos")]
    Macos(MacosAudioBackend),
    Mock(MockAudioBackend),
}

impl ActiveBackend {
    pub fn is_mock(&self) -> bool {
        matches!(self, Self::Mock(_))
    }

    #[cfg(target_os = "macos")]
    pub fn shutdown(&mut self) {
        if let Self::Macos(mac) = self {
            mac.shutdown();
        }
    }

    pub fn simulate_launch(&mut self, exe: String, title: String) {
        if let Self::Mock(mock) = self {
            mock.simulate_launch(exe, title);
        }
    }

    pub fn close_session(&mut self, id: SessionId) {
        if let Self::Mock(mock) = self {
            mock.close_session(id);
        }
    }
}

impl AudioBackend for ActiveBackend {
    fn device_name(&self) -> &str {
        match self {
            #[cfg(windows)]
            Self::Windows(b) => b.device_name(),
            #[cfg(target_os = "macos")]
            Self::Macos(b) => b.device_name(),
            Self::Mock(b) => b.device_name(),
        }
    }

    fn sessions(&self) -> &[AudioSession] {
        match self {
            #[cfg(windows)]
            Self::Windows(b) => b.sessions(),
            #[cfg(target_os = "macos")]
            Self::Macos(b) => b.sessions(),
            Self::Mock(b) => b.sessions(),
        }
    }

    fn send_command(&mut self, cmd: AudioCommand) {
        match self {
            #[cfg(windows)]
            Self::Windows(b) => b.send_command(cmd),
            #[cfg(target_os = "macos")]
            Self::Macos(b) => b.send_command(cmd),
            Self::Mock(b) => b.send_command(cmd),
        }
    }

    fn drain_events(&mut self) -> Vec<AudioEvent> {
        match self {
            #[cfg(windows)]
            Self::Windows(b) => b.drain_events(),
            #[cfg(target_os = "macos")]
            Self::Macos(b) => b.drain_events(),
            Self::Mock(b) => b.drain_events(),
        }
    }
}

/// Hashable holder passing our one-shot async event receiver into `Subscription::run_with`.
#[derive(Clone)]
struct EventStreamHolder(Arc<Mutex<Option<futures_mpsc::UnboundedReceiver<Message>>>>);

impl Hash for EventStreamHolder {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Stable subscription identity for the lifetime of the daemon.
        0x6761_696e_7569_u64.hash(state);
    }
}

fn event_stream(holder: &EventStreamHolder) -> impl Stream<Item = Message> + use<> {
    let rx = holder.0.lock().ok().and_then(|mut g| g.take());
    stream::channel(32, move |mut output: futures_mpsc::Sender<Message>| async move {
        let Some(mut rx) = rx else {
            std::future::pending::<()>().await;
            return;
        };
        while let Some(msg) = rx.next().await {
            let _ = output.send(msg).await;
        }
    })
}

fn main_window_settings() -> window::Settings {
    window::Settings {
        size: Size::new(680.0, 700.0),
        min_size: Some(Size::new(560.0, 460.0)),
        exit_on_close_request: false,
        icon: window_icon(),
        ..window::Settings::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Mixer,
    LiveSessions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMode {
    Smart,
    Active,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragPayload {
    Group(GroupId),
    Rule(RuleId),
}

#[derive(Debug, Clone, Copy)]
pub struct DragState {
    pub payload: DragPayload,
    pub initial_cursor: Point,
    pub grab_offset: Vector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDropTarget {
    Rule(RuleDropTarget),
    GroupAroundGroup(GroupId, DropPosition),
    GroupAroundRule(RuleId, DropPosition),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupOption {
    pub id: Option<GroupId>,
    pub label: String,
}

impl fmt::Display for GroupOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiLearnTarget {
    MasterVolume,
    MasterMute,
    RuleVolume,
    RuleMute,
    GroupVolume,
    GroupMute,
    GroupAddFocused,
    ActionAddFocusedStandalone,
    ActionToggleFocusedMute,
    ActionToggleWindow,
    ActionMediaPlayPause,
    ActionMediaPrev,
    ActionMediaNext,
    ActionMediaStop,
}

#[derive(Debug, Clone)]
pub enum ModalState {
    RuleEditor {
        editing_id: Option<RuleId>,
        name: String,
        exe_pattern: String,
        title_contains: String,
        group_id: Option<GroupId>,
        scale: VolumeScale,
        midi_volume: Option<MidiVolumeBinding>,
        midi_mute: Option<MidiButtonBinding>,
    },
    GroupEditor {
        editing_id: Option<GroupId>,
        name: String,
        scale: VolumeScale,
        keep_rules_on_delete: bool,
        midi_volume: Option<MidiVolumeBinding>,
        midi_mute: Option<MidiButtonBinding>,
        midi_add_focused: Option<MidiButtonBinding>,
    },
    SimulateLaunch {
        exe: String,
        title: String,
    },
    UpdatePrompt {
        latest: String,
        url: String,
        dont_ask_again: bool,
    },
    UpdateStatus {
        message: String,
    },
    ClosePrompt {
        window_id: window::Id,
        remember: bool,
    },
    Settings,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectTab(Tab),
    SetFilterMode(FilterMode),
    SearchChanged(String),
    ClearSearch,

    MasterVolumeChanged(f32),
    ToggleMasterMute,

    GroupVolumeChanged(GroupId, f32),
    ToggleGroupMute(GroupId),
    ToggleGroupScale(GroupId),
    ToggleGroupCollapse(GroupId),
    ToggleInactiveFold(GroupId),

    RuleVolumeChanged(RuleId, f32),
    ToggleRuleMute(RuleId),
    ToggleRuleScale(RuleId),

    DragStart {
        payload: DragPayload,
        cursor: Point,
        grab_offset: Vector,
    },
    DragHoverGroup {
        group_id: GroupId,
        is_upper: bool,
    },
    DragHoverRule {
        rule_id: RuleId,
        in_group: bool,
        is_upper: bool,
    },
    DragHoverListEnd,
    DragEnd,
    DragCancel,

    OpenNewRuleModal(Option<GroupId>),
    OpenEditRuleModal(RuleId),
    PromoteSession(SessionId),
    OpenNewGroupModal,
    OpenEditGroupModal(GroupId),
    OpenSettingsModal,
    OpenSimulateLaunchModal,
    CloseModal,

    RuleNameChanged(String),
    RuleExeChanged(String),
    RuleTitleChanged(String),
    RuleGroupSelected(GroupOption),
    RuleScaleSelected(VolumeScale),
    SaveRule,
    DeleteRule,

    GroupNameChanged(String),
    GroupScaleSelected(VolumeScale),
    GroupKeepRulesToggled(bool),
    SaveGroup,
    DeleteGroup,

    SimExeChanged(String),
    SimTitleChanged(String),
    LaunchSimulatedSession,
    CloseSession(SessionId),

    // Daemon, backend, tray, and debounced persistence events
    BackendEvent,
    MidiEvent,
    MidiLedPulseOff { channel: u8, note: u8 },
    FlushConfigSave,
    WindowOpened(window::Id),
    ScreenshotCaptured(window::Screenshot),
    CloseRequested(window::Id),
    WindowCheckMinimized(window::Id),
    WindowMinimizedResult(window::Id, Option<bool>),
    TrayOpen,
    TrayCheckUpdates,
    TrayQuit,

    // Close confirmation modal events
    ClosePromptRememberToggled(bool),
    ClosePromptMinimizeToTray,
    ClosePromptQuit,

    // Update notification modal events
    UpdateChecked {
        manual: bool,
        result: UpdateCheckResult,
    },
    UpdateDontAskToggled(bool),
    OpenUpdateReleases,
    DismissUpdatePrompt,

    // Settings modal events
    SettingsDefaultScaleChanged(VolumeScale),
    SettingsDefaultRuleVolumeChanged(f32),
    SettingsDefaultGroupVolumeChanged(f32),
    SettingsMinimizeToTrayToggled(bool),
    SettingsCloseBehaviorChanged(CloseBehavior),
    SettingsCheckUpdatesToggled(bool),
    SettingsMidiEnabledToggled(bool),
    SettingsMidiDeviceSelected(String),
    SettingsMidiRefreshDevices,
    SettingsMidiMcModeToggled(bool),
    SettingsMidiMutedRingModeChanged(MutedLedRingMode),
    StartMidiLearn(MidiLearnTarget),
    CancelMidiLearn,
    ClearMidiBinding(MidiLearnTarget),
    ToggleMidiVolumeMode(MidiLearnTarget),
    OpenConfigFolder,
}

pub struct GainApp {
    controller: MixerController<ActiveBackend>,
    midi: MidiEngine,
    midi_devices: Vec<String>,
    midi_status: Option<String>,
    midi_learn: Option<MidiLearnTarget>,
    main_window: Option<window::Id>,
    screenshot_path: Option<PathBuf>,
    ui_tx: futures_mpsc::UnboundedSender<Message>,
    ui_rx_holder: EventStreamHolder,
    _tray: Option<TrayHandle>,
    save_timer_armed: bool,
    active_tab: Tab,
    filter_mode: FilterMode,
    search: String,
    expanded_inactive_groups: HashSet<GroupId>,
    drag_state: Option<DragState>,
    drop_target: Option<ActiveDropTarget>,
    modal: Option<ModalState>,
}

impl GainApp {
    pub fn boot(opts: LaunchOptions) -> (Self, Task<Message>) {
        let (ui_tx, ui_rx) = futures_mpsc::unbounded::<Message>();

        let controller = if opts.mock {
            let mut ctrl = MixerController::new(
                sample_mixer_config(),
                ActiveBackend::Mock(MockAudioBackend::with_sample_sessions()),
                None,
            );
            ctrl.set_master_volume(ctrl.config().master_volume);
            ctrl
        } else {
            let config_path = default_config_path();
            let config = load_or_default(&config_path);
            let store = ConfigStore::new(config_path);

            let wake_tx = ui_tx.clone();
            let notifier = Arc::new(move || {
                let _ = wake_tx.unbounded_send(Message::BackendEvent);
            });

            #[cfg(windows)]
            let ctrl = match WindowsAudioBackend::new_with_notifier(Some(notifier)) {
                Ok(win_backend) => {
                    let master_vol = win_backend.master_volume();
                    let master_muted = win_backend.master_muted();
                    let mut ctrl = MixerController::new(
                        config,
                        ActiveBackend::Windows(win_backend),
                        Some(store),
                    );
                    ctrl.sync_master_from_backend(master_vol, master_muted);
                    ctrl
                }
                Err(err) => {
                    eprintln!("gain: failed to initialize Windows WASAPI backend ({err}); falling back to mock backend");
                    MixerController::new(
                        sample_mixer_config(),
                        ActiveBackend::Mock(MockAudioBackend::with_sample_sessions()),
                        None,
                    )
                }
            };

            #[cfg(target_os = "macos")]
            let ctrl = match MacosAudioBackend::new_with_notifier(Some(notifier)) {
                Ok(mac_backend) => {
                    let master_vol = mac_backend.master_volume();
                    let master_muted = mac_backend.master_muted();
                    let mut ctrl = MixerController::new(
                        config,
                        ActiveBackend::Macos(mac_backend),
                        Some(store),
                    );
                    ctrl.sync_master_from_backend(master_vol, master_muted);
                    ctrl
                }
                Err(err) => {
                    eprintln!("gain: failed to initialize macOS CoreAudio backend ({err}); falling back to mock backend");
                    MixerController::new(
                        sample_mixer_config(),
                        ActiveBackend::Mock(MockAudioBackend::with_sample_sessions()),
                        None,
                    )
                }
            };

            #[cfg(not(any(windows, target_os = "macos")))]
            let ctrl = {
                let _ = (config, store, notifier);
                eprintln!("gain: live audio backend is only supported on Windows and macOS; falling back to mock backend");
                MixerController::new(
                    sample_mixer_config(),
                    ActiveBackend::Mock(MockAudioBackend::with_sample_sessions()),
                    None,
                )
            };

            ctrl
        };

        let is_screenshot = opts.screenshot_path.is_some();

        let tray = if is_screenshot {
            None
        } else {
            let tray_tx = ui_tx.clone();
            let handle = TrayHandle::spawn(opts.wake_event_raw, opts.quit_event_raw, move |action| {
                match action {
                    TrayAction::Open => {
                        let _ = tray_tx.unbounded_send(Message::TrayOpen);
                    }
                    TrayAction::CheckUpdates => {
                        let _ = tray_tx.unbounded_send(Message::TrayCheckUpdates);
                    }
                    TrayAction::Quit => {
                        let _ = tray_tx.unbounded_send(Message::TrayQuit);
                    }
                }
            });

            #[cfg(target_os = "macos")]
            if let Some(wake_source) = &opts.unix_wake_source {
                let ipc_tx = ui_tx.clone();
                wake_source.start(move |action| match action {
                    TrayAction::Open => {
                        let _ = ipc_tx.unbounded_send(Message::TrayOpen);
                    }
                    TrayAction::CheckUpdates => {
                        let _ = ipc_tx.unbounded_send(Message::TrayCheckUpdates);
                    }
                    TrayAction::Quit => {
                        let _ = ipc_tx.unbounded_send(Message::TrayQuit);
                    }
                });
            }

            handle
        };

        let should_check_updates =
            !opts.mock && !is_screenshot && controller.config().check_updates_on_startup;
        if should_check_updates {
            let update_tx = ui_tx.clone();
            thread::spawn(move || {
                // Slight delay so startup stays snappy; runs once with zero polling afterward.
                thread::sleep(std::time::Duration::from_secs(2));
                let result = updater::check_for_update();
                let _ = update_tx.unbounded_send(Message::UpdateChecked {
                    manual: false,
                    result,
                });
            });
        }

        let midi_tx = ui_tx.clone();
        let midi_notifier = Arc::new(move || {
            let _ = midi_tx.unbounded_send(Message::MidiEvent);
        });
        let midi = MidiEngine::new(Some(midi_notifier));
        let midi_devices = if is_screenshot {
            Vec::new()
        } else {
            gain_midi::list_input_devices()
        };

        let mut app = Self {
            controller,
            midi,
            midi_devices,
            midi_status: None,
            midi_learn: None,
            main_window: None,
            screenshot_path: opts.screenshot_path,
            ui_tx,
            ui_rx_holder: EventStreamHolder(Arc::new(Mutex::new(Some(ui_rx)))),
            _tray: tray,
            save_timer_armed: false,
            active_tab: Tab::Mixer,
            filter_mode: FilterMode::Smart,
            search: String::new(),
            expanded_inactive_groups: HashSet::new(),
            drag_state: None,
            drop_target: None,
            modal: None,
        };

        if !is_screenshot && app.controller.config().midi.enabled {
            app.reconnect_midi();
        }

        app.arm_save_timer_if_dirty();

        let open_task = if opts.start_minimized {
            Task::none()
        } else {
            app.open_or_focus_window()
        };

        (app, open_task)
    }

    pub fn title(&self, _window: window::Id) -> String {
        if self.controller.backend().is_mock() && self.screenshot_path.is_none() {
            "GainMixer (Mock)".to_string()
        } else {
            "GainMixer".to_string()
        }
    }

    pub fn theme(&self, _window: window::Id) -> Theme {
        Theme::Dark
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            window::close_requests().map(Message::CloseRequested),
            Subscription::run_with(self.ui_rx_holder.clone(), event_stream),
        ];

        if self.drag_state.is_some() {
            subs.push(event::listen_with(|evt, _status, _id| match evt {
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    Some(Message::DragEnd)
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: Key::Named(Named::Escape),
                    ..
                }) => Some(Message::DragCancel),
                _ => None,
            }));
        } else if self.modal.is_some() {
            subs.push(event::listen_with(|evt, _status, _id| match evt {
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: Key::Named(Named::Escape),
                    ..
                }) => Some(Message::DragCancel),
                _ => None,
            }));
        }

        if self.screenshot_path.is_some() {
            subs.push(window::open_events().map(Message::WindowOpened));
        }

        if self.main_window.is_some() && self.controller.config().minimize_to_tray {
            subs.push(event::listen_with(|evt, _status, id| match evt {
                Event::Window(window::Event::Resized(_) | window::Event::Unfocused) => {
                    Some(Message::WindowCheckMinimized(id))
                }
                _ => None,
            }));
        }

        Subscription::batch(subs)
    }

    fn hide_window_to_tray(&mut self, id: window::Id) -> Task<Message> {
        let _ = self.controller.flush_save_now();
        if self.main_window == Some(id) {
            self.main_window = None;
            self.drag_state = None;
            self.drop_target = None;
            self.modal = None;
            self.midi.sync_feedback(self.controller.config(), false);
        }
        window::close(id)
    }

    fn quit_app(&mut self) -> ! {
        let _ = self.controller.flush_save_now();
        self.midi.disconnect();
        #[cfg(target_os = "macos")]
        {
            self.controller.backend_mut().shutdown();
            crate::single_instance::SingleInstanceGuard::cleanup();
        }
        // Drop tray handle first so the tray/menu bar icon is removed cleanly,
        // then exit immediately so winit/iced daemon threads cannot keep the process alive.
        self._tray.take();
        std::process::exit(0);
    }

    fn reconnect_midi(&mut self) {
        self.midi_devices = gain_midi::list_input_devices();
        let cfg = &self.controller.config().midi;
        if !cfg.enabled {
            self.midi.disconnect();
            self.midi_status = None;
            return;
        }
        let pref = cfg.device_name.clone();
        let mc_mode = cfg.mc_mode;
        match self.midi.connect(pref.as_deref(), mc_mode) {
            Ok(name) => {
                self.midi_status = Some(format!("Connected: {name}"));
                if self.controller.config().midi.device_name.is_none() {
                    self.controller.set_midi_device(Some(name));
                    let _ = self.controller.flush_save_now();
                }
                self.midi
                    .sync_feedback(self.controller.config(), self.main_window.is_some());
            }
            Err(err) => {
                self.midi_status = Some(err);
            }
        }
    }

    fn trigger_midi_button_flash(&mut self, binding: MidiButtonBinding) {
        if let MidiButtonKind::Note { note } = binding.kind {
            self.midi.pulse_note_led(binding.channel, note, true);
            let tx = self.ui_tx.clone();
            let ch = binding.channel;
            thread::spawn(move || {
                thread::sleep(std::time::Duration::from_millis(180));
                let _ = tx.unbounded_send(Message::MidiLedPulseOff { channel: ch, note });
            });
        }
    }

    fn handle_midi_messages(&mut self) -> Task<Message> {
        let messages = self.midi.drain_messages();
        if messages.is_empty() {
            return Task::none();
        }

        let mc_mode = self.controller.config().midi.mc_mode;
        let rel_step = self.controller.config().midi.relative_step;
        let mut window_task: Option<Task<Message>> = None;

        // Coalesce rapid volume changes (e.g. fast fader sweeps) across the drained
        // batch so WASAPI only receives one update per target per UI frame.
        let mut master_vol_next: Option<f32> = None;
        let mut master_mute_toggle = false;
        let mut group_vols: HashMap<GroupId, f32> = HashMap::new();
        let mut group_mutes: Vec<GroupId> = Vec::new();
        let mut group_add_focused: Vec<(GroupId, MidiButtonBinding)> = Vec::new();
        let mut rule_vols: HashMap<RuleId, f32> = HashMap::new();
        let mut rule_mutes: Vec<RuleId> = Vec::new();
        let mut flashes: Vec<MidiButtonBinding> = Vec::new();
        let mut add_standalone = false;
        let mut toggle_focused_mute = false;
        let mut toggle_window = false;
        let mut media_keys: Vec<MediaKey> = Vec::new();

        for msg in messages {
            if let Some(target) = self.midi_learn {
                let learned = match target {
                    MidiLearnTarget::MasterVolume
                    | MidiLearnTarget::RuleVolume
                    | MidiLearnTarget::GroupVolume => learn_volume_binding(msg, mc_mode).map(|b| {
                        match target {
                            MidiLearnTarget::MasterVolume => {
                                self.controller.set_master_midi_volume(Some(b));
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::RuleVolume => {
                                if let Some(ModalState::RuleEditor { midi_volume, .. }) =
                                    &mut self.modal
                                {
                                    *midi_volume = Some(b);
                                }
                            }
                            MidiLearnTarget::GroupVolume => {
                                if let Some(ModalState::GroupEditor { midi_volume, .. }) =
                                    &mut self.modal
                                {
                                    *midi_volume = Some(b);
                                }
                            }
                            _ => {}
                        }
                    }),
                    MidiLearnTarget::MasterMute
                    | MidiLearnTarget::RuleMute
                    | MidiLearnTarget::GroupMute
                    | MidiLearnTarget::GroupAddFocused
                    | MidiLearnTarget::ActionAddFocusedStandalone
                    | MidiLearnTarget::ActionToggleFocusedMute
                    | MidiLearnTarget::ActionToggleWindow
                    | MidiLearnTarget::ActionMediaPlayPause
                    | MidiLearnTarget::ActionMediaPrev
                    | MidiLearnTarget::ActionMediaNext
                    | MidiLearnTarget::ActionMediaStop => learn_button_binding(msg).map(|b| {
                        match target {
                            MidiLearnTarget::MasterMute => {
                                self.controller.set_master_midi_mute(Some(b));
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::RuleMute => {
                                if let Some(ModalState::RuleEditor { midi_mute, .. }) =
                                    &mut self.modal
                                {
                                    *midi_mute = Some(b);
                                }
                            }
                            MidiLearnTarget::GroupMute => {
                                if let Some(ModalState::GroupEditor { midi_mute, .. }) =
                                    &mut self.modal
                                {
                                    *midi_mute = Some(b);
                                }
                            }
                            MidiLearnTarget::GroupAddFocused => {
                                if let Some(ModalState::GroupEditor {
                                    midi_add_focused, ..
                                }) = &mut self.modal
                                {
                                    *midi_add_focused = Some(b);
                                }
                            }
                            MidiLearnTarget::ActionAddFocusedStandalone => {
                                self.controller.update_midi_actions(|a| {
                                    a.add_focused_standalone = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::ActionToggleFocusedMute => {
                                self.controller.update_midi_actions(|a| {
                                    a.toggle_focused_mute = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::ActionToggleWindow => {
                                self.controller.update_midi_actions(|a| {
                                    a.toggle_window = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::ActionMediaPlayPause => {
                                self.controller.update_midi_actions(|a| {
                                    a.media_play_pause = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::ActionMediaPrev => {
                                self.controller.update_midi_actions(|a| {
                                    a.media_prev = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::ActionMediaNext => {
                                self.controller.update_midi_actions(|a| {
                                    a.media_next = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            MidiLearnTarget::ActionMediaStop => {
                                self.controller.update_midi_actions(|a| {
                                    a.media_stop = Some(b);
                                });
                                let _ = self.controller.flush_save_now();
                            }
                            _ => {}
                        }
                    }),
                };
                if learned.is_some() {
                    self.midi_learn = None;
                }
                continue;
            }

            let cfg = self.controller.config();
            if let Some(vb) = cfg.midi.master_volume {
                let cur = master_vol_next.unwrap_or(cfg.master_volume);
                if let Some(next) = apply_midi_volume(vb, msg, cur, rel_step) {
                    master_vol_next = Some(next);
                }
            }
            if let Some(mb) = cfg.midi.master_mute
                && matches_midi_button(mb, msg)
            {
                master_mute_toggle = !master_mute_toggle;
            }

            let acts = &cfg.midi.actions;
            if let Some(mb) = acts.add_focused_standalone
                && matches_midi_button(mb, msg)
            {
                add_standalone = true;
                flashes.push(mb);
            }
            if let Some(mb) = acts.toggle_focused_mute
                && matches_midi_button(mb, msg)
            {
                toggle_focused_mute = !toggle_focused_mute;
                flashes.push(mb);
            }
            if let Some(mb) = acts.toggle_window
                && matches_midi_button(mb, msg)
            {
                toggle_window = !toggle_window;
            }
            if let Some(mb) = acts.media_play_pause
                && matches_midi_button(mb, msg)
            {
                media_keys.push(MediaKey::PlayPause);
                flashes.push(mb);
            }
            if let Some(mb) = acts.media_prev
                && matches_midi_button(mb, msg)
            {
                media_keys.push(MediaKey::PrevTrack);
                flashes.push(mb);
            }
            if let Some(mb) = acts.media_next
                && matches_midi_button(mb, msg)
            {
                media_keys.push(MediaKey::NextTrack);
                flashes.push(mb);
            }
            if let Some(mb) = acts.media_stop
                && matches_midi_button(mb, msg)
            {
                media_keys.push(MediaKey::Stop);
                flashes.push(mb);
            }

            for item in &cfg.items {
                match item {
                    MixerItem::Group(g) => {
                        if let Some(vb) = g.midi_volume {
                            let cur = group_vols.get(&g.id).copied().unwrap_or(g.volume);
                            if let Some(next) = apply_midi_volume(vb, msg, cur, rel_step) {
                                group_vols.insert(g.id, next);
                            }
                        }
                        if let Some(mb) = g.midi_mute
                            && matches_midi_button(mb, msg)
                        {
                            group_mutes.push(g.id);
                        }
                        if let Some(mb) = g.midi_add_focused
                            && matches_midi_button(mb, msg)
                        {
                            group_add_focused.push((g.id, mb));
                        }
                        for r in &g.rules {
                            if let Some(vb) = r.midi_volume {
                                let cur = rule_vols.get(&r.id).copied().unwrap_or(r.volume);
                                if let Some(next) = apply_midi_volume(vb, msg, cur, rel_step) {
                                    rule_vols.insert(r.id, next);
                                }
                            }
                            if let Some(mb) = r.midi_mute
                                && matches_midi_button(mb, msg)
                            {
                                rule_mutes.push(r.id);
                            }
                        }
                    }
                    MixerItem::Rule(r) => {
                        if let Some(vb) = r.midi_volume {
                            let cur = rule_vols.get(&r.id).copied().unwrap_or(r.volume);
                            if let Some(next) = apply_midi_volume(vb, msg, cur, rel_step) {
                                rule_vols.insert(r.id, next);
                            }
                        }
                        if let Some(mb) = r.midi_mute
                            && matches_midi_button(mb, msg)
                        {
                            rule_mutes.push(r.id);
                        }
                    }
                }
            }
        }

        if let Some(v) = master_vol_next {
            self.controller.set_master_volume(v);
        }
        if master_mute_toggle {
            self.controller.toggle_master_mute();
        }
        for (gid, v) in group_vols {
            self.controller.set_group_volume(gid, v);
            self.arm_save_timer_if_dirty();
        }
        for gid in group_mutes {
            self.controller.toggle_group_mute(gid);
            self.arm_save_timer_if_dirty();
        }
        for (rid, v) in rule_vols {
            self.controller.set_rule_volume(rid, v);
            self.arm_save_timer_if_dirty();
        }
        for rid in rule_mutes {
            self.controller.toggle_rule_mute(rid);
            self.arm_save_timer_if_dirty();
        }

        if (!group_add_focused.is_empty() || add_standalone || toggle_focused_mute)
            && let Some(fg) = win_actions::foreground_app()
        {
            for (gid, mb) in group_add_focused {
                if self
                    .controller
                    .add_or_move_focused_app_rule(&fg.exe_name, Some(gid))
                {
                    let _ = self.controller.flush_save_now();
                }
                flashes.push(mb);
            }
            if add_standalone
                && self
                    .controller
                    .add_or_move_focused_app_rule(&fg.exe_name, None)
            {
                let _ = self.controller.flush_save_now();
            }
            if toggle_focused_mute
                && self
                    .controller
                    .toggle_focused_app_mute(fg.pid, &fg.exe_name, &fg.title)
            {
                self.arm_save_timer_if_dirty();
            }
        }

        for key in media_keys {
            win_actions::send_media_key(key);
        }

        if toggle_window {
            window_task = Some(if let Some(id) = self.main_window {
                self.hide_window_to_tray(id)
            } else {
                self.open_or_focus_window()
            });
        }

        for mb in flashes {
            self.trigger_midi_button_flash(mb);
        }

        window_task.unwrap_or_else(Task::none)
    }

    fn open_or_focus_window(&mut self) -> Task<Message> {
        #[cfg(target_os = "macos")]
        gain_audio_mac::activate_app();

        if let Some(id) = self.main_window {
            self.midi.sync_feedback(self.controller.config(), true);
            Task::batch([window::minimize(id, false), window::gain_focus(id)])
        } else {
            let (id, task) = window::open(main_window_settings());
            self.main_window = Some(id);
            self.midi.sync_feedback(self.controller.config(), true);
            task.discard()
        }
    }

    fn arm_save_timer_if_dirty(&mut self) {
        if self.save_timer_armed {
            return;
        }
        let Some(delay) = self.controller.next_save_delay() else {
            return;
        };
        self.save_timer_armed = true;
        let tx = self.ui_tx.clone();
        let sleep_for = delay + std::time::Duration::from_millis(25);
        thread::spawn(move || {
            thread::sleep(sleep_for);
            let _ = tx.unbounded_send(Message::FlushConfigSave);
        });
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SelectTab(tab) => {
                self.active_tab = tab;
            }
            Message::SetFilterMode(mode) => {
                self.filter_mode = mode;
            }
            Message::SearchChanged(q) => {
                self.search = q;
            }
            Message::ClearSearch => {
                self.search.clear();
            }
            Message::MasterVolumeChanged(v) => {
                self.controller.set_master_volume(v);
            }
            Message::ToggleMasterMute => {
                self.controller.toggle_master_mute();
            }
            Message::GroupVolumeChanged(gid, v) => {
                self.controller.set_group_volume(gid, v);
                self.arm_save_timer_if_dirty();
            }
            Message::ToggleGroupMute(gid) => {
                self.controller.toggle_group_mute(gid);
                self.arm_save_timer_if_dirty();
            }
            Message::ToggleGroupScale(gid) => {
                self.controller.toggle_group_scale(gid);
                self.arm_save_timer_if_dirty();
            }
            Message::ToggleGroupCollapse(gid) => {
                self.controller.toggle_group_collapse(gid);
                self.arm_save_timer_if_dirty();
            }
            Message::ToggleInactiveFold(gid) => {
                if !self.expanded_inactive_groups.remove(&gid) {
                    self.expanded_inactive_groups.insert(gid);
                }
            }
            Message::RuleVolumeChanged(rid, v) => {
                self.controller.set_rule_volume(rid, v);
                self.arm_save_timer_if_dirty();
            }
            Message::ToggleRuleMute(rid) => {
                self.controller.toggle_rule_mute(rid);
                self.arm_save_timer_if_dirty();
            }
            Message::ToggleRuleScale(rid) => {
                self.controller.toggle_rule_scale(rid);
                self.arm_save_timer_if_dirty();
            }
            Message::DragStart {
                payload,
                cursor,
                grab_offset,
            } => {
                self.drag_state = Some(DragState {
                    payload,
                    initial_cursor: cursor,
                    grab_offset,
                });
                self.drop_target = None;
            }
            Message::DragHoverGroup { group_id, is_upper } => {
                let Some(drag) = self.drag_state else {
                    return Task::none();
                };
                let next = match drag.payload {
                    DragPayload::Group(drag_gid) if drag_gid == group_id => None,
                    DragPayload::Group(_) => Some(ActiveDropTarget::GroupAroundGroup(
                        group_id,
                        if is_upper {
                            DropPosition::Before
                        } else {
                            DropPosition::After
                        },
                    )),
                    DragPayload::Rule(_) => {
                        if is_upper {
                            Some(ActiveDropTarget::Rule(RuleDropTarget::AroundGroup(
                                group_id,
                                DropPosition::Before,
                            )))
                        } else {
                            Some(ActiveDropTarget::Rule(RuleDropTarget::IntoGroup(group_id)))
                        }
                    }
                };
                self.drop_target = next;
            }
            Message::DragHoverRule {
                rule_id,
                in_group,
                is_upper,
            } => {
                let Some(drag) = self.drag_state else {
                    return Task::none();
                };
                let pos = if is_upper {
                    DropPosition::Before
                } else {
                    DropPosition::After
                };
                match drag.payload {
                    DragPayload::Rule(drag_rid) if drag_rid == rule_id => {
                        self.drop_target = None;
                    }
                    DragPayload::Rule(_) => {
                        self.drop_target = Some(ActiveDropTarget::Rule(
                            RuleDropTarget::AroundRule(rule_id, pos),
                        ));
                    }
                    DragPayload::Group(_) => {
                        if !in_group {
                            self.drop_target =
                                Some(ActiveDropTarget::GroupAroundRule(rule_id, pos));
                        }
                    }
                }
            }
            Message::DragHoverListEnd => {
                let Some(drag) = self.drag_state else {
                    return Task::none();
                };
                let last_item = self.controller.config().items.last();
                self.drop_target = match (drag.payload, last_item) {
                    (DragPayload::Rule(_), Some(MixerItem::Group(g))) => Some(
                        ActiveDropTarget::Rule(RuleDropTarget::AroundGroup(
                            g.id,
                            DropPosition::After,
                        )),
                    ),
                    (DragPayload::Rule(drag_rid), Some(MixerItem::Rule(r)))
                        if drag_rid != r.id =>
                    {
                        Some(ActiveDropTarget::Rule(RuleDropTarget::AroundRule(
                            r.id,
                            DropPosition::After,
                        )))
                    }
                    (DragPayload::Group(drag_gid), Some(MixerItem::Group(g)))
                        if drag_gid != g.id =>
                    {
                        Some(ActiveDropTarget::GroupAroundGroup(
                            g.id,
                            DropPosition::After,
                        ))
                    }
                    (DragPayload::Group(_), Some(MixerItem::Rule(r))) => Some(
                        ActiveDropTarget::GroupAroundRule(r.id, DropPosition::After),
                    ),
                    _ => None,
                };
            }
            Message::DragEnd => {
                if let (Some(drag), Some(target)) = (self.drag_state.take(), self.drop_target.take())
                {
                    let changed = match (drag.payload, target) {
                        (DragPayload::Rule(rid), ActiveDropTarget::Rule(drop_target)) => {
                            self.controller.move_rule(rid, drop_target)
                        }
                        (
                            DragPayload::Group(gid),
                            ActiveDropTarget::GroupAroundGroup(target_gid, pos),
                        ) => self
                            .controller
                            .move_group_around_group(gid, target_gid, pos),
                        (
                            DragPayload::Group(gid),
                            ActiveDropTarget::GroupAroundRule(target_rid, pos),
                        ) => self
                            .controller
                            .move_group_around_rule(gid, target_rid, pos),
                        _ => false,
                    };
                    if changed {
                        self.arm_save_timer_if_dirty();
                    }
                } else {
                    self.drag_state = None;
                    self.drop_target = None;
                }
            }
            Message::DragCancel => {
                if self.drag_state.is_some() {
                    self.drag_state = None;
                    self.drop_target = None;
                } else if self.midi_learn.is_some() {
                    self.midi_learn = None;
                } else if self.modal.is_some() {
                    self.modal = None;
                }
            }
            Message::OpenNewRuleModal(group_id) => {
                self.midi_learn = None;
                self.modal = Some(ModalState::RuleEditor {
                    editing_id: None,
                    name: String::new(),
                    exe_pattern: String::new(),
                    title_contains: String::new(),
                    group_id,
                    scale: self.controller.config().default_volume_scale,
                    midi_volume: None,
                    midi_mute: None,
                });
            }
            Message::OpenEditRuleModal(rid) => {
                self.midi_learn = None;
                if let Some((rule, group_id)) = self.controller.config().find_rule(rid) {
                    self.modal = Some(ModalState::RuleEditor {
                        editing_id: Some(rule.id),
                        name: rule.name.clone(),
                        exe_pattern: rule.exe_pattern.clone(),
                        title_contains: rule.title_contains.clone(),
                        group_id,
                        scale: rule.scale,
                        midi_volume: rule.midi_volume,
                        midi_mute: rule.midi_mute,
                    });
                }
            }
            Message::PromoteSession(sid) => {
                self.midi_learn = None;
                if let Some(session) = self.controller.sessions().iter().find(|s| s.id == sid) {
                    let exe_name = session
                        .exe
                        .rsplit(['\\', '/'])
                        .next()
                        .unwrap_or(&session.exe);
                    let clean_name = if exe_name.eq_ignore_ascii_case("systemsoundserverd") {
                        "System Sounds".to_string()
                    } else {
                        exe_name
                            .trim_end_matches(".exe")
                            .trim_end_matches(".EXE")
                            .to_string()
                    };
                    let matched_group = self
                        .controller
                        .report()
                        .match_by_session
                        .get(&sid)
                        .and_then(|eval| eval.group_id);
                    self.modal = Some(ModalState::RuleEditor {
                        editing_id: None,
                        name: clean_name,
                        exe_pattern: exe_name.to_string(),
                        title_contains: String::new(),
                        group_id: matched_group,
                        scale: self.controller.config().default_volume_scale,
                        midi_volume: None,
                        midi_mute: None,
                    });
                }
            }
            Message::OpenNewGroupModal => {
                self.midi_learn = None;
                self.modal = Some(ModalState::GroupEditor {
                    editing_id: None,
                    name: String::new(),
                    scale: self.controller.config().default_volume_scale,
                    keep_rules_on_delete: true,
                    midi_volume: None,
                    midi_mute: None,
                    midi_add_focused: None,
                });
            }
            Message::OpenEditGroupModal(gid) => {
                self.midi_learn = None;
                if let Some(group) = self.controller.config().find_group(gid) {
                    self.modal = Some(ModalState::GroupEditor {
                        editing_id: Some(gid),
                        name: group.name.clone(),
                        scale: group.scale,
                        keep_rules_on_delete: true,
                        midi_volume: group.midi_volume,
                        midi_mute: group.midi_mute,
                        midi_add_focused: group.midi_add_focused,
                    });
                }
            }
            Message::OpenSettingsModal => {
                self.midi_learn = None;
                self.midi_devices = gain_midi::list_input_devices();
                self.modal = Some(ModalState::Settings);
            }
            Message::OpenSimulateLaunchModal => {
                self.midi_learn = None;
                self.modal = Some(ModalState::SimulateLaunch {
                    exe: "app.exe".to_string(),
                    title: "Application".to_string(),
                });
            }
            Message::CloseModal => {
                self.midi_learn = None;
                self.modal = None;
            }
            Message::RuleNameChanged(v) => {
                if let Some(ModalState::RuleEditor { name, .. }) = &mut self.modal {
                    *name = v;
                }
            }
            Message::RuleExeChanged(v) => {
                if let Some(ModalState::RuleEditor { exe_pattern, .. }) = &mut self.modal {
                    *exe_pattern = v;
                }
            }
            Message::RuleTitleChanged(v) => {
                if let Some(ModalState::RuleEditor { title_contains, .. }) = &mut self.modal {
                    *title_contains = v;
                }
            }
            Message::RuleGroupSelected(opt) => {
                if let Some(ModalState::RuleEditor { group_id, .. }) = &mut self.modal {
                    *group_id = opt.id;
                }
            }
            Message::RuleScaleSelected(next) => {
                if let Some(ModalState::RuleEditor { scale, .. }) = &mut self.modal {
                    *scale = next;
                }
            }
            Message::SaveRule => {
                if let Some(ModalState::RuleEditor {
                    editing_id,
                    name,
                    exe_pattern,
                    title_contains,
                    group_id,
                    scale,
                    midi_volume,
                    midi_mute,
                }) = self.modal.clone()
                {
                    let trimmed_name = name.trim();
                    if trimmed_name.is_empty() {
                        return Task::none();
                    }
                    let default_vol = self.controller.config().default_rule_volume;
                    let mut rule = if let Some(eid) = editing_id {
                        if let Some((existing, _)) = self.controller.config().find_rule(eid) {
                            let mut updated = existing.clone();
                            updated.name = trimmed_name.to_string();
                            updated.exe_pattern = exe_pattern.trim().to_string();
                            updated.title_contains = title_contains.trim().to_string();
                            updated.set_scale_preserving_audible(scale);
                            updated
                        } else {
                            Rule::new(
                                eid,
                                trimmed_name,
                                exe_pattern.trim(),
                                title_contains.trim(),
                                default_vol,
                            )
                            .with_scale(scale)
                        }
                    } else {
                        Rule::new(
                            self.controller.config().next_rule_id(),
                            trimmed_name,
                            exe_pattern.trim(),
                            title_contains.trim(),
                            default_vol,
                        )
                        .with_scale(scale)
                    };
                    rule.volume = rule.volume.clamp(0.0, 1.0);
                    rule.midi_volume = midi_volume;
                    rule.midi_mute = midi_mute;
                    self.controller.upsert_rule(rule, group_id);
                    self.midi_learn = None;
                    self.modal = None;
                    let _ = self.controller.flush_save_now();
                }
            }
            Message::DeleteRule => {
                if let Some(ModalState::RuleEditor {
                    editing_id: Some(eid),
                    ..
                }) = self.modal
                {
                    self.controller.remove_rule(eid);
                    self.modal = None;
                    let _ = self.controller.flush_save_now();
                }
            }
            Message::GroupNameChanged(v) => {
                if let Some(ModalState::GroupEditor { name, .. }) = &mut self.modal {
                    *name = v;
                }
            }
            Message::GroupScaleSelected(next) => {
                if let Some(ModalState::GroupEditor { scale, .. }) = &mut self.modal {
                    *scale = next;
                }
            }
            Message::GroupKeepRulesToggled(keep) => {
                if let Some(ModalState::GroupEditor {
                    keep_rules_on_delete,
                    ..
                }) = &mut self.modal
                {
                    *keep_rules_on_delete = keep;
                }
            }
            Message::SaveGroup => {
                if let Some(ModalState::GroupEditor {
                    editing_id,
                    name,
                    scale,
                    midi_volume,
                    midi_mute,
                    midi_add_focused,
                    ..
                }) = self.modal.clone()
                {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        let gid = if let Some(gid) = editing_id {
                            self.controller.rename_group(gid, trimmed);
                            self.controller.set_group_scale(gid, scale);
                            gid
                        } else {
                            let gid = self.controller.add_group(trimmed);
                            self.controller.set_group_scale(gid, scale);
                            gid
                        };
                        self.controller.set_group_midi_bindings(
                            gid,
                            midi_volume,
                            midi_mute,
                            midi_add_focused,
                        );
                        self.midi_learn = None;
                        self.modal = None;
                        let _ = self.controller.flush_save_now();
                    }
                }
            }
            Message::DeleteGroup => {
                if let Some(ModalState::GroupEditor {
                    editing_id: Some(gid),
                    keep_rules_on_delete,
                    ..
                }) = self.modal
                {
                    self.controller.delete_group(gid, keep_rules_on_delete);
                    self.expanded_inactive_groups.remove(&gid);
                    self.modal = None;
                    let _ = self.controller.flush_save_now();
                }
            }
            Message::SimExeChanged(v) => {
                if let Some(ModalState::SimulateLaunch { exe, .. }) = &mut self.modal {
                    *exe = v;
                }
            }
            Message::SimTitleChanged(v) => {
                if let Some(ModalState::SimulateLaunch { title, .. }) = &mut self.modal {
                    *title = v;
                }
            }
            Message::LaunchSimulatedSession => {
                if let Some(ModalState::SimulateLaunch { exe, title }) = self.modal.clone() {
                    let exe_trimmed = exe.trim();
                    if !exe_trimmed.is_empty() {
                        self.controller
                            .backend_mut()
                            .simulate_launch(exe_trimmed.to_string(), title.trim().to_string());
                        self.modal = None;
                        self.controller.process_events();
                        self.controller.reconcile_sessions();
                    }
                }
            }
            Message::CloseSession(sid) => {
                self.controller.backend_mut().close_session(sid);
                self.controller.process_events();
                self.controller.reconcile_sessions();
            }
            Message::BackendEvent => {
                self.controller.process_events();
                self.arm_save_timer_if_dirty();
            }
            Message::MidiEvent => {
                let task = self.handle_midi_messages();
                if self.midi.connected_device().is_some() {
                    self.midi
                    .sync_feedback(self.controller.config(), self.main_window.is_some());
                }
                return task;
            }
            Message::MidiLedPulseOff { channel, note } => {
                self.midi.pulse_note_led(channel, note, false);
            }
            Message::FlushConfigSave => {
                self.save_timer_armed = false;
                let _ = self.controller.flush_save_if_due();
                self.arm_save_timer_if_dirty();
            }
            Message::WindowOpened(id) => {
                if self.screenshot_path.is_some() && self.main_window == Some(id) {
                    return window::screenshot(id).map(Message::ScreenshotCaptured);
                }
            }
            Message::ScreenshotCaptured(shot) => {
                if let Some(path) = self.screenshot_path.take() {
                    match save_screenshot_png(&shot, &path) {
                        Ok(()) => std::process::exit(0),
                        Err(err) => {
                            eprintln!("gain: failed to save screenshot to {}: {err}", path.display());
                            std::process::exit(1);
                        }
                    }
                }
            }
            Message::CloseRequested(id) => match self.controller.config().close_behavior {
                CloseBehavior::MinimizeToTray => {
                    return self.hide_window_to_tray(id);
                }
                CloseBehavior::Exit => {
                    self.quit_app();
                }
                CloseBehavior::Ask => {
                    self.modal = Some(ModalState::ClosePrompt {
                        window_id: id,
                        remember: false,
                    });
                }
            },
            Message::WindowCheckMinimized(id) => {
                if self.main_window == Some(id) && self.controller.config().minimize_to_tray {
                    return window::is_minimized(id)
                        .map(move |minimized| Message::WindowMinimizedResult(id, minimized));
                }
            }
            Message::WindowMinimizedResult(id, Some(true)) => {
                if self.main_window == Some(id) && self.controller.config().minimize_to_tray {
                    return self.hide_window_to_tray(id);
                }
            }
            Message::WindowMinimizedResult(_, _) => {}
            Message::TrayOpen => {
                return self.open_or_focus_window();
            }
            Message::TrayCheckUpdates => {
                let update_tx = self.ui_tx.clone();
                thread::spawn(move || {
                    let result = updater::check_for_update();
                    let _ = update_tx.unbounded_send(Message::UpdateChecked {
                        manual: true,
                        result,
                    });
                });
            }
            Message::TrayQuit => {
                self.quit_app();
            }
            Message::ClosePromptRememberToggled(checked) => {
                if let Some(ModalState::ClosePrompt { remember, .. }) = &mut self.modal {
                    *remember = checked;
                }
            }
            Message::ClosePromptMinimizeToTray => {
                if let Some(ModalState::ClosePrompt {
                    window_id,
                    remember,
                }) = self.modal.take()
                {
                    if remember {
                        self.controller
                            .set_close_behavior(CloseBehavior::MinimizeToTray);
                    }
                    return self.hide_window_to_tray(window_id);
                }
            }
            Message::ClosePromptQuit => {
                if let Some(ModalState::ClosePrompt { remember, .. }) = self.modal.take() {
                    if remember {
                        self.controller.set_close_behavior(CloseBehavior::Exit);
                    }
                    self.quit_app();
                }
            }
            Message::UpdateChecked { manual, result } => match result {
                UpdateCheckResult::Available { latest, url } => {
                    self.modal = Some(ModalState::UpdatePrompt {
                        latest,
                        url,
                        dont_ask_again: !self.controller.config().check_updates_on_startup,
                    });
                    return self.open_or_focus_window();
                }
                UpdateCheckResult::UpToDate => {
                    if manual {
                        self.modal = Some(ModalState::UpdateStatus {
                            message: format!("GainMixer v{} is up to date.", env!("CARGO_PKG_VERSION")),
                        });
                        return self.open_or_focus_window();
                    }
                }
                UpdateCheckResult::Failed(err) => {
                    if manual {
                        self.modal = Some(ModalState::UpdateStatus {
                            message: format!("Could not check for updates ({err})."),
                        });
                        return self.open_or_focus_window();
                    }
                }
            },
            Message::UpdateDontAskToggled(checked) => {
                if let Some(ModalState::UpdatePrompt { dont_ask_again, .. }) = &mut self.modal {
                    *dont_ask_again = checked;
                }
            }
            Message::OpenUpdateReleases => {
                if let Some(ModalState::UpdatePrompt {
                    url,
                    dont_ask_again,
                    ..
                }) = self.modal.take()
                {
                    if dont_ask_again {
                        self.controller.set_check_updates_on_startup(false);
                        let _ = self.controller.flush_save_now();
                    }
                    updater::open_releases_page(&url);
                }
            }
            Message::DismissUpdatePrompt => {
                if let Some(ModalState::UpdatePrompt { dont_ask_again, .. }) = self.modal.take()
                    && dont_ask_again
                {
                    self.controller.set_check_updates_on_startup(false);
                    let _ = self.controller.flush_save_now();
                } else {
                    self.modal = None;
                }
            }
            Message::SettingsDefaultScaleChanged(scale) => {
                self.controller.set_default_volume_scale(scale);
                let _ = self.controller.flush_save_now();
            }
            Message::SettingsDefaultRuleVolumeChanged(v) => {
                self.controller.set_default_rule_volume(v);
                self.arm_save_timer_if_dirty();
            }
            Message::SettingsDefaultGroupVolumeChanged(v) => {
                self.controller.set_default_group_volume(v);
                self.arm_save_timer_if_dirty();
            }
            Message::SettingsMinimizeToTrayToggled(enabled) => {
                self.controller.set_minimize_to_tray(enabled);
                let _ = self.controller.flush_save_now();
            }
            Message::SettingsCloseBehaviorChanged(behavior) => {
                self.controller.set_close_behavior(behavior);
                let _ = self.controller.flush_save_now();
            }
            Message::SettingsCheckUpdatesToggled(enabled) => {
                self.controller.set_check_updates_on_startup(enabled);
                let _ = self.controller.flush_save_now();
            }
            Message::SettingsMidiEnabledToggled(enabled) => {
                self.controller.set_midi_enabled(enabled);
                let _ = self.controller.flush_save_now();
                self.reconnect_midi();
            }
            Message::SettingsMidiDeviceSelected(name) => {
                self.controller.set_midi_device(Some(name));
                let _ = self.controller.flush_save_now();
                if self.controller.config().midi.enabled {
                    self.reconnect_midi();
                }
            }
            Message::SettingsMidiRefreshDevices => {
                self.midi_devices = gain_midi::list_input_devices();
                if self.controller.config().midi.enabled {
                    self.reconnect_midi();
                }
            }
            Message::SettingsMidiMcModeToggled(enabled) => {
                self.controller.set_midi_mc_mode(enabled);
                let _ = self.controller.flush_save_now();
                if self.controller.config().midi.enabled {
                    self.reconnect_midi();
                }
            }
            Message::SettingsMidiMutedRingModeChanged(mode) => {
                self.controller.set_midi_muted_ring_mode(mode);
                let _ = self.controller.flush_save_now();
            }
            Message::StartMidiLearn(target) => {
                if self.controller.config().midi.enabled && self.midi.connected_device().is_none() {
                    self.reconnect_midi();
                }
                self.midi_learn = Some(target);
            }
            Message::CancelMidiLearn => {
                self.midi_learn = None;
            }
            Message::ClearMidiBinding(target) => {
                if self.midi_learn == Some(target) {
                    self.midi_learn = None;
                }
                match target {
                    MidiLearnTarget::MasterVolume => {
                        self.controller.set_master_midi_volume(None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::MasterMute => {
                        self.controller.set_master_midi_mute(None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::RuleVolume => {
                        if let Some(ModalState::RuleEditor { midi_volume, .. }) = &mut self.modal {
                            *midi_volume = None;
                        }
                    }
                    MidiLearnTarget::RuleMute => {
                        if let Some(ModalState::RuleEditor { midi_mute, .. }) = &mut self.modal {
                            *midi_mute = None;
                        }
                    }
                    MidiLearnTarget::GroupVolume => {
                        if let Some(ModalState::GroupEditor { midi_volume, .. }) = &mut self.modal {
                            *midi_volume = None;
                        }
                    }
                    MidiLearnTarget::GroupMute => {
                        if let Some(ModalState::GroupEditor { midi_mute, .. }) = &mut self.modal {
                            *midi_mute = None;
                        }
                    }
                    MidiLearnTarget::GroupAddFocused => {
                        if let Some(ModalState::GroupEditor {
                            midi_add_focused, ..
                        }) = &mut self.modal
                        {
                            *midi_add_focused = None;
                        }
                    }
                    MidiLearnTarget::ActionAddFocusedStandalone => {
                        self.controller
                            .update_midi_actions(|a| a.add_focused_standalone = None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::ActionToggleFocusedMute => {
                        self.controller
                            .update_midi_actions(|a| a.toggle_focused_mute = None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::ActionToggleWindow => {
                        self.controller
                            .update_midi_actions(|a| a.toggle_window = None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::ActionMediaPlayPause => {
                        self.controller
                            .update_midi_actions(|a| a.media_play_pause = None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::ActionMediaPrev => {
                        self.controller
                            .update_midi_actions(|a| a.media_prev = None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::ActionMediaNext => {
                        self.controller
                            .update_midi_actions(|a| a.media_next = None);
                        let _ = self.controller.flush_save_now();
                    }
                    MidiLearnTarget::ActionMediaStop => {
                        self.controller
                            .update_midi_actions(|a| a.media_stop = None);
                        let _ = self.controller.flush_save_now();
                    }
                }
            }
            Message::ToggleMidiVolumeMode(target) => match target {
                MidiLearnTarget::MasterVolume => {
                    if let Some(mut b) = self.controller.config().midi.master_volume {
                        b.toggle_cc_mode();
                        self.controller.set_master_midi_volume(Some(b));
                        let _ = self.controller.flush_save_now();
                    }
                }
                MidiLearnTarget::RuleVolume => {
                    if let Some(ModalState::RuleEditor {
                        midi_volume: Some(b),
                        ..
                    }) = &mut self.modal
                    {
                        b.toggle_cc_mode();
                    }
                }
                MidiLearnTarget::GroupVolume => {
                    if let Some(ModalState::GroupEditor {
                        midi_volume: Some(b),
                        ..
                    }) = &mut self.modal
                    {
                        b.toggle_cc_mode();
                    }
                }
                _ => {}
            },
            Message::OpenConfigFolder => {
                let config_path = default_config_path();
                if let Some(dir) = config_path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                    if let Some(dir_str) = dir.to_str() {
                        updater::open_releases_page(dir_str);
                    }
                }
            }
        }
        if self.midi.connected_device().is_some() {
            self.midi
                .sync_feedback(self.controller.config(), self.main_window.is_some());
        }
        Task::none()
    }

    pub fn view(&self, _window: window::Id) -> Element<'_, Message> {
        let header = self.view_header();
        let report = self.controller.report();
        let body: Element<'_, Message> = match self.active_tab {
            Tab::Mixer => self.view_mixer(report),
            Tab::LiveSessions => self.view_sessions(report),
        };

        let main_layout = container(
            column![header, body]
                .spacing(12)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .padding(14)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::window_bg);

        if let Some(modal) = &self.modal {
            // Render modal inside an opaque full-window backdrop instead of stacking
            // a translucent overlay over `main_layout`, preventing tiny-skia partial-damage
            // alpha darkening when hovering text inputs.
            self.view_modal(modal)
        } else if let Some(drag) = self.drag_state {
            let ghost = self.view_drag_ghost(drag.payload);
            stack![
                main_layout,
                floating(ghost, drag.initial_cursor, drag.grab_offset, 600.0)
            ]
            .into()
        } else {
            main_layout.into()
        }
    }

    fn view_header(&self) -> Element<'_, Message> {
        let session_count = self.controller.sessions().len();
        let tabs = container(
            row![
                button(text("Mixer").size(13))
                    .padding([5, 10])
                    .style(theme::tab_button(self.active_tab == Tab::Mixer))
                    .on_press(Message::SelectTab(Tab::Mixer)),
                button(text(format!("Live Sessions ({session_count})")).size(13))
                    .padding([5, 10])
                    .style(theme::tab_button(self.active_tab == Tab::LiveSessions))
                    .on_press(Message::SelectTab(Tab::LiveSessions)),
            ]
            .spacing(2),
        )
        .padding(3)
        .style(theme::segmented_bar);

        let actions = row![
            button(text("+ Group").size(13))
                .padding([5, 10])
                .style(theme::secondary_button)
                .on_press(Message::OpenNewGroupModal),
            button(text("+ Rule").size(13).font(theme::FONT_SEMIBOLD))
                .padding([5, 10])
                .style(theme::primary_button)
                .on_press(Message::OpenNewRuleModal(None)),
            tooltip(
                button(icons::settings(15.0, theme::TEXT_MUTED))
                    .width(28)
                    .height(28)
                    .padding(0)
                    .style(theme::subtle_icon_button)
                    .on_press(Message::OpenSettingsModal),
                container(text("Settings").size(12))
                    .padding([4, 8])
                    .style(theme::tooltip_box),
                tooltip::Position::Bottom,
            ),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let top_bar = row![tabs, Space::new().width(Length::Fill), actions]
            .spacing(10)
            .align_y(Alignment::Center);

        // Master volume strip (aligned with group and rule slider columns)
        let config = self.controller.config();
        let master_icon_color = if config.master_muted {
            theme::DANGER
        } else {
            theme::TEXT_MUTED
        };
        let master_pct = if config.master_muted {
            "Muted".to_string()
        } else {
            format!("{}%", config.master_percent())
        };

        let master_text = row![
            text("Master")
                .size(14)
                .font(theme::FONT_SEMIBOLD)
                .color(theme::TEXT),
            text(self.controller.device_name())
                .size(13)
                .color(theme::TEXT_MUTED),
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .clip(true);
        let mut master_label = row![master_text]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fixed(221.0));
        if let Some(badge) = midi_indicator_badge(
            config.midi.master_volume,
            config.midi.master_mute,
            None,
            config.midi.enabled,
        ) {
            master_label = master_label.push(badge);
        }

        let master_row = container(
            row![
                button(icons::volume(config.master_muted, 14.0, master_icon_color))
                    .width(24)
                    .height(24)
                    .padding(0)
                    .style(theme::mute_icon_button(config.master_muted))
                    .on_press(Message::ToggleMasterMute),
                master_label,
                dual_slider(
                    config.master_volume,
                    None,
                    config.master_muted,
                    Message::MasterVolumeChanged,
                ),
                text(master_pct)
                    .size(13)
                    .font(Font::MONOSPACE)
                    .color(if config.master_muted {
                        theme::TEXT_DIM
                    } else {
                        theme::TEXT
                    })
                    .width(Length::Fixed(88.0))
                    .align_x(Horizontal::Right),
                Space::new().width(Length::Fixed(86.0)),
            ]
            .spacing(7)
            .align_y(Alignment::Center),
        )
        .padding([4, 11])
        .width(Length::Fill);

        column![
            top_bar,
            master_row,
            container(Space::new().height(1).width(Length::Fill)).style(theme::divider),
        ]
        .spacing(8)
        .width(Length::Fill)
        .into()
    }

    fn view_mixer<'a>(&'a self, report: &'a MatchReport) -> Element<'a, Message> {
        let q = self.search.trim().to_lowercase();

        // Search + Filter bar
        let mut search_bar = row![
            text_input("Search rules, exe, or title...", &self.search)
            .size(13)
            .padding([6, 10])
            .style(theme::input_style)
            .on_input(Message::SearchChanged)
            .width(Length::Fill),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if !self.search.is_empty() {
            search_bar = search_bar.push(
                button(icons::close(12.0, theme::TEXT_MUTED))
                    .width(26)
                    .height(26)
                    .padding(0)
                    .style(theme::subtle_icon_button)
                    .on_press(Message::ClearSearch),
            );
        }

        let filter_pills = container(
            row![
                button(text("Compact").size(13))
                    .padding([5, 10])
                    .style(theme::tab_button(self.filter_mode == FilterMode::Smart))
                    .on_press(Message::SetFilterMode(FilterMode::Smart)),
                button(text("Active").size(13))
                    .padding([5, 10])
                    .style(theme::tab_button(self.filter_mode == FilterMode::Active))
                    .on_press(Message::SetFilterMode(FilterMode::Active)),
                button(text("All").size(13))
                    .padding([5, 10])
                    .style(theme::tab_button(self.filter_mode == FilterMode::All))
                    .on_press(Message::SetFilterMode(FilterMode::All)),
            ]
            .spacing(2),
        )
        .padding(3)
        .style(theme::segmented_bar);

        let toolbar = row![search_bar, filter_pills]
            .spacing(8)
            .align_y(Alignment::Center);

        // Priority list (consecutive standalone rules share a single flat list container)
        let mut list_col = Column::new().spacing(10).width(Length::Fill);
        let mut standalone_col: Option<Column<'a, Message>> = None;
        let mut standalone_count = 0usize;
        let mut rendered_count = 0usize;

        let flush_standalone = |list: Column<'a, Message>,
                                pending: &mut Option<Column<'a, Message>>,
                                count: &mut usize|
         -> Column<'a, Message> {
            if let Some(col) = pending.take() {
                *count = 0;
                list.push(container(col).width(Length::Fill).style(theme::card))
            } else {
                list
            }
        };

        let dragged_group_id = match self.drag_state {
            Some(DragState {
                payload: DragPayload::Group(gid),
                ..
            }) => Some(gid),
            _ => None,
        };
        let dragged_rule_id = match self.drag_state {
            Some(DragState {
                payload: DragPayload::Rule(rid),
                ..
            }) => Some(rid),
            _ => None,
        };

        for item in &self.controller.config().items {
            match item {
                MixerItem::Group(group) => {
                    list_col = flush_standalone(list_col, &mut standalone_col, &mut standalone_count);
                    if dragged_group_id == Some(group.id) {
                        if self.drop_target.is_none() {
                            list_col = list_col.push(self.view_drop_gap(38.0, false));
                            rendered_count += 1;
                        }
                        continue;
                    }
                    if let Some(card) = self.view_group_card(group, report, &q) {
                        list_col = list_col.push(card);
                        rendered_count += 1;
                    }
                }
                MixerItem::Rule(rule) => {
                    if dragged_rule_id == Some(rule.id) {
                        if self.drop_target.is_none() {
                            let mut col = standalone_col
                                .take()
                                .unwrap_or_else(|| Column::new().width(Length::Fill));
                            if standalone_count > 0 {
                                col = col.push(
                                    container(Space::new().height(1).width(Length::Fill))
                                        .style(theme::divider),
                                );
                            }
                            col = col.push(self.view_drop_gap(34.0, true));
                            standalone_col = Some(col);
                            standalone_count += 1;
                            rendered_count += 1;
                        }
                        continue;
                    }
                    if !q.is_empty() && !rule.matches_search(&q) {
                        continue;
                    }
                    let is_active = report
                        .sessions_by_rule
                        .get(&rule.id)
                        .is_some_and(|s| !s.is_empty());
                    if q.is_empty() && self.filter_mode == FilterMode::Active && !is_active {
                        continue;
                    }
                    if let Some(eval) = report.evaluated_by_rule.get(&rule.id) {
                        let is_rule_drop_before = matches!(
                            self.drop_target,
                            Some(ActiveDropTarget::Rule(RuleDropTarget::AroundRule(
                                id,
                                DropPosition::Before
                            ))) if id == rule.id
                        );
                        let is_rule_drop_after = matches!(
                            self.drop_target,
                            Some(ActiveDropTarget::Rule(RuleDropTarget::AroundRule(
                                id,
                                DropPosition::After
                            ))) if id == rule.id
                        );
                        let is_group_drop_before = matches!(
                            self.drop_target,
                            Some(ActiveDropTarget::GroupAroundRule(id, DropPosition::Before))
                                if id == rule.id
                        );
                        let is_group_drop_after = matches!(
                            self.drop_target,
                            Some(ActiveDropTarget::GroupAroundRule(id, DropPosition::After))
                                if id == rule.id
                        );

                        if is_group_drop_before {
                            list_col = flush_standalone(
                                list_col,
                                &mut standalone_col,
                                &mut standalone_count,
                            );
                            list_col = list_col.push(self.view_drop_gap(38.0, false));
                        }

                        let mut col = standalone_col
                            .take()
                            .unwrap_or_else(|| Column::new().width(Length::Fill));
                        if standalone_count > 0 {
                            col = col.push(
                                container(Space::new().height(1).width(Length::Fill))
                                    .style(theme::divider),
                            );
                        }
                        if is_rule_drop_before {
                            col = col.push(self.view_drop_gap(34.0, true));
                        }
                        col = col.push(self.view_rule_row(rule, eval, None, is_active));
                        if is_rule_drop_after {
                            col = col.push(self.view_drop_gap(34.0, true));
                        }
                        standalone_col = Some(col);
                        standalone_count += 1;
                        rendered_count += 1;

                        if is_group_drop_after {
                            list_col = flush_standalone(
                                list_col,
                                &mut standalone_col,
                                &mut standalone_count,
                            );
                            list_col = list_col.push(self.view_drop_gap(38.0, false));
                        }
                    }
                }
            }
        }

        list_col = flush_standalone(list_col, &mut standalone_col, &mut standalone_count);

        if self.drag_state.is_some() && rendered_count > 0 {
            let tail_zone: Element<'_, Message> = drop_zone(
                Space::new().width(Length::Fill).height(Length::Fixed(64.0)),
                true,
                0.5,
                |_| Message::DragHoverListEnd,
            )
            .into();
            list_col = list_col.push(tail_zone);
        }

        if rendered_count == 0 {
            let empty_msg = if !q.is_empty() {
                format!("No rules match \"{}\".", self.search.trim())
            } else if self.filter_mode == FilterMode::Active {
                "No active rules.".to_string()
            } else {
                "No rules yet.".to_string()
            };
            list_col = list_col.push(
                container(text(empty_msg).size(12).color(theme::TEXT_DIM))
                    .padding(24)
                    .width(Length::Fill)
                    .align_x(Horizontal::Center)
                    .style(theme::card),
            );
        }

        let mut layout = column![
            toolbar,
            scrollable(list_col).height(Length::Fill),
        ]
        .spacing(10)
        .width(Length::Fill)
        .height(Length::Fill);

        if self.drag_state.is_some() {
            layout = layout.push(
                container(
                    text("Drop onto a row or group header · Esc to cancel")
                        .size(11)
                        .color(theme::ACCENT),
                )
                .padding([0, 4]),
            );
        }

        layout.into()
    }

    fn view_group_card<'a>(
        &'a self,
        group: &'a Group,
        report: &'a MatchReport,
        q: &str,
    ) -> Option<Element<'a, Message>> {
        let group_matches_name = !q.is_empty() && group.name.to_lowercase().contains(q);
        let matching_rules: Vec<&Rule> = group
            .rules
            .iter()
            .filter(|r| group_matches_name || r.matches_search(q))
            .collect();

        let active_rules: Vec<&Rule> = matching_rules
            .iter()
            .copied()
            .filter(|r| {
                report
                    .sessions_by_rule
                    .get(&r.id)
                    .is_some_and(|s| !s.is_empty())
            })
            .collect();

        let inactive_rules: Vec<&Rule> = matching_rules
            .iter()
            .copied()
            .filter(|r| {
                !report
                    .sessions_by_rule
                    .get(&r.id)
                    .is_some_and(|s| !s.is_empty())
            })
            .collect();

        if !q.is_empty() && matching_rules.is_empty() && !group_matches_name {
            return None;
        }
        if q.is_empty() && self.filter_mode == FilterMode::Active && active_rules.is_empty() {
            return None;
        }

        let gid = group.id;
        let is_drop_before = matches!(
            self.drop_target,
            Some(ActiveDropTarget::Rule(RuleDropTarget::AroundGroup(id, DropPosition::Before)))
                | Some(ActiveDropTarget::GroupAroundGroup(id, DropPosition::Before))
                if id == gid
        );
        let is_drop_after = matches!(
            self.drop_target,
            Some(ActiveDropTarget::Rule(RuleDropTarget::AroundGroup(id, DropPosition::After)))
                | Some(ActiveDropTarget::GroupAroundGroup(id, DropPosition::After))
                if id == gid
        );
        let is_drop_into_header = matches!(
            self.drop_target,
            Some(ActiveDropTarget::Rule(RuleDropTarget::IntoGroup(id))) if id == gid
        );
        let is_group_highlighted = is_drop_into_header
            || matches!(
                self.drop_target,
                Some(ActiveDropTarget::Rule(RuleDropTarget::AroundRule(rid, _)))
                    if group.rules.iter().any(|r| r.id == rid)
            );

        let handle = drag_handle(move |cursor, grab_offset| Message::DragStart {
            payload: DragPayload::Group(gid),
            cursor,
            grab_offset,
        });

        let collapse_btn = button(icons::chevron_centered(
            group.collapsed,
            13.0,
            theme::TEXT_MUTED,
        ))
        .width(22)
        .height(22)
        .padding(0)
        .style(theme::subtle_icon_button)
        .on_press(Message::ToggleGroupCollapse(gid));

        let group_mute_color = if group.muted {
            theme::DANGER
        } else {
            theme::TEXT_MUTED
        };
        let mute_btn = button(icons::volume(group.muted, 13.0, group_mute_color))
            .width(24)
            .height(24)
            .padding(0)
            .style(theme::mute_icon_button(group.muted))
            .on_press(Message::ToggleGroupMute(gid));

        let active_count_meta = row![
            text(format!("{}", active_rules.len()))
                .size(12)
                .color(if active_rules.is_empty() {
                    theme::TEXT_DIM
                } else {
                    theme::SUCCESS
                }),
            text(format!("/{}", group.rules.len()))
                .size(12)
                .color(theme::TEXT_DIM),
        ]
        .spacing(0)
        .align_y(Alignment::Center);

        let group_text = row![
            text(&group.name)
                .size(14)
                .font(theme::FONT_SEMIBOLD)
                .color(theme::TEXT),
            active_count_meta,
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .clip(true);
        let mut name_block = row![group_text]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fixed(165.0));
        if let Some(badge) = midi_indicator_badge(
            group.midi_volume,
            group.midi_mute,
            group.midi_add_focused,
            self.controller.config().midi.enabled,
        ) {
            name_block = name_block.push(badge);
        }

        let vol_label = if group.muted {
            "Muted".to_string()
        } else {
            format!("{}%", group.volume_percent())
        };

        let scale_btn = tooltip(
            button(icons::scale_centered(
                group.scale == VolumeScale::Logarithmic,
                13.0,
                theme::TEXT_MUTED,
            ))
            .width(24)
            .height(24)
            .padding(0)
            .style(theme::subtle_icon_button)
            .on_press(Message::ToggleGroupScale(gid)),
            container(
                text(match group.scale {
                    VolumeScale::Logarithmic => "Logarithmic scale (click for linear)",
                    VolumeScale::Linear => "Linear scale (click for logarithmic)",
                })
                .size(11),
            )
            .padding([4, 8])
            .style(theme::tooltip_box),
            tooltip::Position::Top,
        );

        let add_rule_btn = tooltip(
            button(icons::plus(13.0, theme::TEXT_MUTED))
                .width(24)
                .height(24)
                .padding(0)
                .style(theme::subtle_icon_button)
                .on_press(Message::OpenNewRuleModal(Some(gid))),
            container(text("Add rule to group").size(11))
                .padding([4, 8])
                .style(theme::tooltip_box),
            tooltip::Position::Top,
        );

        let edit_group_btn = tooltip(
            button(icons::edit(12.0, theme::TEXT_MUTED))
                .width(24)
                .height(24)
                .padding(0)
                .style(theme::subtle_icon_button)
                .on_press(Message::OpenEditGroupModal(gid)),
            container(text("Edit group").size(11))
                .padding([4, 8])
                .style(theme::tooltip_box),
            tooltip::Position::Top,
        );

        let header_content = row![
            handle,
            collapse_btn,
            mute_btn,
            name_block,
            dual_slider(group.volume, None, group.muted, move |v| {
                Message::GroupVolumeChanged(gid, v)
            }),
            text(vol_label)
                .size(13)
                .font(Font::MONOSPACE)
                .color(if group.muted {
                    theme::TEXT_DIM
                } else {
                    theme::TEXT
                })
                .width(Length::Fixed(88.0))
                .align_x(Horizontal::Right),
            scale_btn,
            add_rule_btn,
            edit_group_btn,
        ]
        .spacing(7)
        .align_y(Alignment::Center);

        let collapsed = group.collapsed;
        let header_box = container(header_content)
            .padding([7, 10])
            .width(Length::Fill)
            .style(move |t| {
                if is_group_highlighted {
                    theme::group_header_drop_into(collapsed)(t)
                } else {
                    theme::group_header(collapsed)(t)
                }
            });

        let header_split = match self.drag_state {
            Some(DragState {
                payload: DragPayload::Rule(_),
                ..
            }) => 0.25,
            _ => 0.5,
        };
        let header_zone: Element<'a, Message> = drop_zone(
            header_box,
            self.drag_state.is_some(),
            header_split,
            move |is_upper| Message::DragHoverGroup {
                group_id: gid,
                is_upper,
            },
        )
        .into();

        let mut card_col = Column::new().width(Length::Fill);
        card_col = card_col.push(header_zone);

        let dragged_rule_id = match self.drag_state {
            Some(DragState {
                payload: DragPayload::Rule(rid),
                ..
            }) => Some(rid),
            _ => None,
        };

        if !group.collapsed {
            card_col = card_col.push(
                container(Space::new().height(1).width(Length::Fill)).style(theme::divider),
            );

            let mut body_col = Column::new().width(Length::Fill);
            let mut has_rows = false;

            if is_drop_into_header {
                body_col = body_col.push(self.view_drop_gap(34.0, true));
                has_rows = true;
            }

            let push_rules = |mut col: Column<'a, Message>, rules: &[&'a Rule], had_prev: bool| {
                let mut count = 0usize;
                for rule in rules {
                    if dragged_rule_id == Some(rule.id) {
                        if self.drop_target.is_none() {
                            if had_prev || count > 0 {
                                col = col.push(
                                    container(Space::new().height(1).width(Length::Fill))
                                        .style(theme::divider),
                                );
                            }
                            col = col.push(self.view_drop_gap(34.0, true));
                            count += 1;
                        }
                        continue;
                    }
                    if had_prev || count > 0 {
                        col = col.push(
                            container(Space::new().height(1).width(Length::Fill))
                                .style(theme::divider),
                        );
                    }
                    if let Some(eval) = report.evaluated_by_rule.get(&rule.id) {
                        let is_active = report
                            .sessions_by_rule
                            .get(&rule.id)
                            .is_some_and(|s| !s.is_empty());
                        col = col.push(self.view_rule_row(rule, eval, Some(group), is_active));
                        count += 1;
                    }
                }
                (col, count > 0)
            };

            if q.is_empty() && self.filter_mode == FilterMode::Smart {
                // Active rules always render at the top of the group.
                if !active_rules.is_empty() {
                    let (next_col, added) = push_rules(body_col, &active_rules, has_rows);
                    body_col = next_col;
                    has_rows |= added;
                }

                // Smart fold toggle sits directly BELOW active rules and ABOVE expanded inactive rules!
                if !inactive_rules.is_empty() {
                    if has_rows {
                        body_col = body_col.push(
                            container(Space::new().height(1).width(Length::Fill))
                                .style(theme::divider),
                        );
                    }
                    let is_expanded = self.expanded_inactive_groups.contains(&gid);
                    let noun = if inactive_rules.len() == 1 {
                        "rule"
                    } else {
                        "rules"
                    };
                    let fold_label = if is_expanded {
                        format!("Hide {} inactive {noun}", inactive_rules.len())
                    } else {
                        format!("Show {} inactive {noun}", inactive_rules.len())
                    };

                    let fold_row = Row::new()
                        .spacing(6)
                        .width(Length::Fill)
                        .align_y(Alignment::Center)
                        .push(icons::chevron(!is_expanded, 12.0, theme::TEXT_MUTED))
                        .push(text(fold_label).size(12));

                    body_col = body_col.push(
                        button(fold_row)
                            .padding([6, 12])
                            .width(Length::Fill)
                            .style(theme::fold_button)
                            .on_press(Message::ToggleInactiveFold(gid)),
                    );

                    if is_expanded {
                        let (next_col, _) = push_rules(body_col, &inactive_rules, true);
                        body_col = next_col;
                    }
                    has_rows = true;
                }
            } else {
                let visible = if !q.is_empty() || self.filter_mode == FilterMode::All {
                    &matching_rules
                } else {
                    &active_rules
                };
                if !visible.is_empty() {
                    let (next_col, added) = push_rules(body_col, visible, has_rows);
                    body_col = next_col;
                    has_rows |= added;
                }
            }

            if !has_rows {
                let empty_body = container(
                    text("No rules in this group.")
                        .size(11)
                        .color(theme::TEXT_DIM),
                )
                .padding([8, 12])
                .width(Length::Fill);
                body_col = body_col.push(drop_zone(
                    empty_body,
                    self.drag_state.is_some(),
                    0.0,
                    move |_is_upper| Message::DragHoverGroup {
                        group_id: gid,
                        is_upper: false,
                    },
                ));
            }

            card_col = card_col.push(body_col);
        }

        let card = container(card_col)
            .width(Length::Fill)
            .style(if is_group_highlighted {
                theme::card_drop_into
            } else {
                theme::card
            });

        let gap_h = if matches!(
            self.drag_state,
            Some(DragState {
                payload: DragPayload::Group(_),
                ..
            })
        ) {
            38.0
        } else {
            34.0
        };

        if is_drop_before || is_drop_after {
            let mut outer = Column::new().spacing(8).width(Length::Fill);
            if is_drop_before {
                outer = outer.push(self.view_drop_gap(gap_h, false));
            }
            outer = outer.push(card);
            if is_drop_after {
                outer = outer.push(self.view_drop_gap(gap_h, false));
            }
            Some(outer.into())
        } else {
            Some(card.into())
        }
    }

    fn view_rule_row<'a>(
        &'a self,
        rule: &'a Rule,
        eval: &'a EvaluatedRule,
        group: Option<&'a Group>,
        is_active: bool,
    ) -> Element<'a, Message> {
        let rid = rule.id;
        let in_group = group.is_some();
        let show_eff = group.is_some_and(|g| g.volume < 0.999 || g.muted);

        let is_drop_before = in_group
            && matches!(
                self.drop_target,
                Some(ActiveDropTarget::Rule(RuleDropTarget::AroundRule(
                    id,
                    DropPosition::Before
                ))) if id == rid
            );
        let is_drop_after = in_group
            && matches!(
                self.drop_target,
                Some(ActiveDropTarget::Rule(RuleDropTarget::AroundRule(
                    id,
                    DropPosition::After
                ))) if id == rid
            );

        let handle = drag_handle(move |cursor, grab_offset| Message::DragStart {
            payload: DragPayload::Rule(rid),
            cursor,
            grab_offset,
        });

        let rule_mute_color = if rule.muted {
            theme::DANGER
        } else {
            theme::TEXT_MUTED
        };
        let mute_btn = button(icons::volume(rule.muted, 13.0, rule_mute_color))
            .width(24)
            .height(24)
            .padding(0)
            .style(theme::mute_icon_button(rule.muted))
            .on_press(Message::ToggleRuleMute(rid));

        let status_dot = container(Space::new().width(5).height(5)).style(theme::dot(is_active));

        let name_color = if is_active {
            theme::TEXT
        } else {
            theme::TEXT_INACTIVE
        };

        let name_width = if in_group { 165.0 } else { 194.0 };
        let midi_badge = midi_indicator_badge(
            rule.midi_volume,
            rule.midi_mute,
            None,
            self.controller.config().midi.enabled,
        );
        let name_text_block = tooltip(
            row![
                status_dot,
                text(format!("#{}", eval.priority))
                    .size(12)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_DIM),
                text(&rule.name).size(13).color(name_color),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .clip(true),
            container(text(rule.matcher_summary()).size(11).font(Font::MONOSPACE))
                .padding([4, 8])
                .style(theme::tooltip_box),
            tooltip::Position::Top,
        );
        let mut name_row = row![name_text_block]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fixed(name_width));
        if let Some(badge) = midi_badge {
            name_row = name_row.push(badge);
        }
        let name_with_tooltip: Element<'a, Message> = name_row.into();

        let effective_opt = if show_eff {
            Some(if eval.effective.muted {
                0.0
            } else {
                eval.effective_display
            })
        } else {
            None
        };

        let slider = dual_slider(rule.volume, effective_opt, rule.muted, move |v| {
            Message::RuleVolumeChanged(rid, v)
        });

        let vol_text = if rule.muted {
            "Muted".to_string()
        } else {
            format!("{}%", rule.volume_percent())
        };

        let readout: Element<'a, Message> = if show_eff {
            row![
                Space::new().width(Length::Fill),
                text(vol_text)
                    .size(13)
                    .font(Font::MONOSPACE)
                    .color(if rule.muted {
                        theme::TEXT_DIM
                    } else {
                        name_color
                    }),
                text(format!("({}%)", eval.effective_display_percent()))
                    .size(12)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .width(Length::Fixed(88.0))
            .into()
        } else {
            text(vol_text)
                .size(13)
                .font(Font::MONOSPACE)
                .color(if rule.muted {
                    theme::TEXT_DIM
                } else {
                    name_color
                })
                .width(Length::Fixed(88.0))
                .align_x(Horizontal::Right)
                .into()
        };

        let scale_btn = tooltip(
            button(icons::scale_centered(
                rule.scale == VolumeScale::Logarithmic,
                13.0,
                theme::TEXT_MUTED,
            ))
            .width(24)
            .height(24)
            .padding(0)
            .style(theme::subtle_icon_button)
            .on_press(Message::ToggleRuleScale(rid)),
            container(
                text(match rule.scale {
                    VolumeScale::Logarithmic => "Logarithmic scale (click for linear)",
                    VolumeScale::Linear => "Linear scale (click for logarithmic)",
                })
                .size(11),
            )
            .padding([4, 8])
            .style(theme::tooltip_box),
            tooltip::Position::Top,
        );

        let edit_btn = tooltip(
            button(icons::edit(12.0, theme::TEXT_MUTED))
                .width(24)
                .height(24)
                .padding(0)
                .style(theme::subtle_icon_button)
                .on_press(Message::OpenEditRuleModal(rid)),
            container(text("Edit rule").size(11))
                .padding([4, 8])
                .style(theme::tooltip_box),
            tooltip::Position::Top,
        );

        let mut row_items = Row::new()
            .spacing(7)
            .align_y(Alignment::Center)
            .push(handle);
        if in_group {
            row_items = row_items.push(Space::new().width(Length::Fixed(22.0)));
        }
        row_items = row_items
            .push(mute_btn)
            .push(name_with_tooltip)
            .push(slider)
            .push(readout)
            .push(scale_btn)
            .push(Space::new().width(Length::Fixed(24.0)))
            .push(edit_btn);

        let row_body = container(row_items)
            .padding([5, 10])
            .width(Length::Fill);

        let row_zone: Element<'a, Message> = drop_zone(
            row_body,
            self.drag_state.is_some(),
            0.5,
            move |is_upper| Message::DragHoverRule {
                rule_id: rid,
                in_group,
                is_upper,
            },
        )
        .into();

        if is_drop_before || is_drop_after {
            let mut wrapped = Column::new().width(Length::Fill);
            if is_drop_before {
                wrapped = wrapped.push(self.view_drop_gap(34.0, true));
            }
            wrapped = wrapped.push(row_zone);
            if is_drop_after {
                wrapped = wrapped.push(self.view_drop_gap(34.0, true));
            }
            wrapped.into()
        } else {
            row_zone
        }
    }

    fn view_drop_gap(&self, height: f32, indented: bool) -> Element<'_, Message> {
        let gap = container(Space::new().height(height - 6.0).width(Length::Fill))
            .width(Length::Fill)
            .style(theme::drop_gap);

        if indented {
            container(gap)
                .padding(iced::Padding {
                    top: 3.0,
                    right: 10.0,
                    bottom: 3.0,
                    left: 20.0,
                })
                .width(Length::Fill)
                .into()
        } else {
            container(gap).padding([3, 0]).width(Length::Fill).into()
        }
    }

    fn view_drag_ghost<'a>(&'a self, payload: DragPayload) -> Element<'a, Message> {
        match payload {
            DragPayload::Rule(rid) => {
                let Some((rule, group_id)) = self.controller.config().find_rule(rid) else {
                    return Space::new().into();
                };
                let group = group_id.and_then(|gid| self.controller.config().find_group(gid));
                let report = self.controller.report();
                let Some(eval) = report.evaluated_by_rule.get(&rid) else {
                    return Space::new().into();
                };
                let is_active = report
                    .sessions_by_rule
                    .get(&rid)
                    .is_some_and(|s| !s.is_empty());
                let show_eff = group.is_some_and(|g| g.volume < 0.999 || g.muted);
                let effective_opt = if show_eff {
                    Some(if eval.effective.muted {
                        0.0
                    } else {
                        eval.effective_display
                    })
                } else {
                    None
                };

                let vol_text = if rule.muted {
                    "Muted".to_string()
                } else {
                    format!("{}%", rule.volume_percent())
                };

                let readout: Element<'a, Message> = if show_eff {
                    row![
                        Space::new().width(Length::Fill),
                        text(vol_text)
                            .size(12)
                            .font(Font::MONOSPACE)
                            .color(theme::GHOST_TEXT),
                        text(format!("({}%)", eval.effective_display_percent()))
                            .size(11)
                            .font(Font::MONOSPACE)
                            .color(theme::GHOST_MUTED),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center)
                    .width(Length::Fixed(80.0))
                    .into()
                } else {
                    text(vol_text)
                        .size(12)
                        .font(Font::MONOSPACE)
                        .color(theme::GHOST_TEXT)
                        .width(Length::Fixed(80.0))
                        .align_x(Horizontal::Right)
                        .into()
                };

                container(
                    row![
                        drag_handle(|_, _| Message::DragCancel),
                        container(icons::volume(rule.muted, 13.0, theme::GHOST_MUTED))
                            .width(24)
                            .height(24)
                            .align_x(Horizontal::Center)
                            .align_y(Vertical::Center),
                        row![
                            container(Space::new().width(5).height(5)).style(theme::dot(is_active)),
                            text(format!("#{}", eval.priority))
                                .size(11)
                                .font(Font::MONOSPACE)
                                .color(theme::GHOST_MUTED),
                            text(&rule.name).size(12).color(theme::GHOST_TEXT),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center)
                        .width(Length::Fixed(165.0))
                        .clip(true),
                        dual_slider(rule.volume, effective_opt, rule.muted, |_| {
                            Message::DragCancel
                        })
                        .opacity(0.50),
                        readout,
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center),
                )
                .padding([6, 10])
                .width(Length::Fill)
                .style(theme::drag_ghost)
                .into()
            }
            DragPayload::Group(gid) => {
                let Some(group) = self.controller.config().find_group(gid) else {
                    return Space::new().into();
                };
                let report = self.controller.report();
                let active_count = group
                    .rules
                    .iter()
                    .filter(|r| {
                        report
                            .sessions_by_rule
                            .get(&r.id)
                            .is_some_and(|s| !s.is_empty())
                    })
                    .count();
                let vol_label = if group.muted {
                    "Muted".to_string()
                } else {
                    format!("{}%", group.volume_percent())
                };

                container(
                    row![
                        drag_handle(|_, _| Message::DragCancel),
                        container(icons::chevron(group.collapsed, 13.0, theme::GHOST_MUTED))
                            .width(22)
                            .height(22)
                            .align_x(Horizontal::Center)
                            .align_y(Vertical::Center),
                        container(icons::volume(group.muted, 13.0, theme::GHOST_MUTED))
                            .width(24)
                            .height(24)
                            .align_x(Horizontal::Center)
                            .align_y(Vertical::Center),
                        row![
                            text(&group.name)
                                .size(13)
                                .font(theme::FONT_SEMIBOLD)
                                .color(theme::GHOST_TEXT),
                            text(format!("{}/{}", active_count, group.rules.len()))
                                .size(11)
                                .color(theme::GHOST_MUTED),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center)
                        .width(Length::Fixed(165.0))
                        .clip(true),
                        dual_slider(group.volume, None, group.muted, |_| Message::DragCancel)
                            .opacity(0.50),
                        text(vol_label)
                            .size(12)
                            .font(Font::MONOSPACE)
                            .color(theme::GHOST_TEXT)
                            .width(Length::Fixed(80.0))
                            .align_x(Horizontal::Right),
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center),
                )
                .padding([7, 10])
                .width(Length::Fill)
                .style(theme::drag_ghost)
                .into()
            }
        }
    }

    fn view_sessions<'a>(&'a self, report: &'a MatchReport) -> Element<'a, Message> {
        let is_mock = self.controller.backend().is_mock() && self.screenshot_path.is_none();
        let mut rows_col = Column::new().width(Length::Fill);
        let sessions = self.controller.sessions();

        if is_mock {
            rows_col = rows_col.push(
                container(
                    row![
                        Space::new().width(Length::Fill),
                        button(text("+ Simulate Launch").size(12))
                            .padding([5, 10])
                            .style(theme::primary_button)
                            .on_press(Message::OpenSimulateLaunchModal),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding([8, 12])
                .width(Length::Fill),
            );
            rows_col = rows_col.push(
                container(Space::new().height(1).width(Length::Fill)).style(theme::divider),
            );
        }

        if sessions.is_empty() {
            rows_col = rows_col.push(
                container(
                    text("No active audio sessions.")
                        .size(12)
                        .color(theme::TEXT_MUTED),
                )
                .padding(20)
                .width(Length::Fill)
                .align_x(Horizontal::Center),
            );
        } else {
            for (idx, session) in sessions.iter().enumerate() {
                if idx > 0 {
                    rows_col = rows_col.push(
                        container(Space::new().height(1).width(Length::Fill)).style(theme::divider),
                    );
                }

                let hit = report.match_by_session.get(&session.id);
                let match_text = match hit {
                    Some(eval) => match &eval.group_name {
                        Some(g) => format!("#{} {} · {}", eval.priority, eval.rule_name, g),
                        None => format!("#{} {}", eval.priority, eval.rule_name),
                    },
                    None => "Unmatched".to_string(),
                };

                let (eff_text, eff_muted) = match hit {
                    Some(eval) if eval.effective.muted => ("Muted".to_string(), true),
                    Some(eval) => (format!("{}%", eval.effective.percent()), false),
                    None => ("100%".to_string(), false),
                };

                let mut right_side = Row::new().spacing(8).align_y(Alignment::Center);
                right_side = right_side.push(
                    container(text(match_text).size(12).color(theme::TEXT))
                        .padding([3, 8])
                        .style(theme::rule_match_chip),
                );

                right_side = right_side.push(tooltip(
                    button(icons::plus(13.0, theme::TEXT_MUTED))
                        .width(24)
                        .height(24)
                        .padding(0)
                        .style(theme::subtle_icon_button)
                        .on_press(Message::PromoteSession(session.id)),
                    container(text("Create rule from session").size(11))
                        .padding([4, 8])
                        .style(theme::tooltip_box),
                    tooltip::Position::Top,
                ));

                right_side = right_side.push(
                    text(eff_text)
                        .size(13)
                        .font(Font::MONOSPACE)
                        .color(if eff_muted {
                            theme::TEXT_DIM
                        } else {
                            theme::TEXT
                        })
                        .width(Length::Fixed(54.0))
                        .align_x(Horizontal::Right),
                );

                if is_mock {
                    right_side = right_side.push(
                        button(icons::close(12.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::danger_text_button)
                            .on_press(Message::CloseSession(session.id)),
                    );
                }

                let s_row = container(
                    row![
                        column![
                            text(session.display_name()).size(13).color(theme::TEXT),
                            text(&session.exe)
                                .size(12)
                                .font(Font::MONOSPACE)
                                .color(theme::TEXT_MUTED),
                        ]
                        .spacing(2)
                        .width(Length::Fill),
                        right_side,
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center),
                )
                .padding([9, 12])
                .width(Length::Fill);

                rows_col = rows_col.push(s_row);
            }
        }

        container(scrollable(rows_col).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::card)
            .into()
    }

    fn view_modal<'a>(&'a self, modal: &'a ModalState) -> Element<'a, Message> {
        let dialog: Element<'a, Message> = match modal {
            ModalState::RuleEditor {
                editing_id,
                name,
                exe_pattern,
                title_contains,
                group_id,
                scale,
                midi_volume,
                midi_mute,
            } => {
                let is_edit = editing_id.is_some();
                let heading = if is_edit { "Edit Rule" } else { "New Rule" };
                let save_label = if is_edit { "Save" } else { "Create" };

                let mut options = vec![GroupOption {
                    id: None,
                    label: "Standalone (No Group)".to_string(),
                }];
                for (gid, gname) in self.controller.config().groups() {
                    options.push(GroupOption {
                        id: Some(gid),
                        label: gname.to_string(),
                    });
                }
                let selected = options
                    .iter()
                    .find(|o| o.id == *group_id)
                    .cloned()
                    .unwrap_or_else(|| options[0].clone());

                let mut footer = Row::new().spacing(8).align_y(Alignment::Center);
                if editing_id.is_some() {
                    footer = footer.push(
                        button(text("Delete").size(12))
                            .padding([6, 10])
                            .style(theme::danger_text_button)
                            .on_press(Message::DeleteRule),
                    );
                }
                footer = footer
                    .push(Space::new().width(Length::Fill))
                    .push(
                        button(text("Cancel").size(12))
                            .padding([6, 12])
                            .style(theme::secondary_button)
                            .on_press(Message::CloseModal),
                    )
                    .push(
                        button(text(save_label).size(12).font(theme::FONT_SEMIBOLD))
                            .padding([6, 14])
                            .style(theme::primary_button)
                            .on_press(Message::SaveRule),
                    );

                let mut body = column![
                    row![
                        text(heading)
                            .size(16)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::TEXT),
                        Space::new().width(Length::Fill),
                        button(icons::close(13.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::subtle_icon_button)
                            .on_press(Message::CloseModal),
                    ]
                    .align_y(Alignment::Center),
                    column![
                        text("Rule Name").size(11).color(theme::TEXT_MUTED),
                        text_input("Rule name", name)
                            .size(12)
                            .padding([7, 10])
                            .style(theme::input_style)
                            .on_input(Message::RuleNameChanged)
                            .on_submit(Message::SaveRule),
                    ]
                    .spacing(4),
                    row![
                        column![
                            text("Executable (blank = any)").size(11).color(theme::TEXT_MUTED),
                            text_input(
                                if cfg!(target_os = "macos") {
                                    "Music or *Chrome*"
                                } else {
                                    "app.exe or *path*"
                                },
                                exe_pattern,
                            )
                                .size(12)
                                .font(Font::MONOSPACE)
                                .padding([7, 10])
                                .style(theme::input_style)
                                .on_input(Message::RuleExeChanged)
                                .on_submit(Message::SaveRule),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                        column![
                            text("Window Title (contains)").size(11).color(theme::TEXT_MUTED),
                            text_input("Optional title text", title_contains)
                                .size(12)
                                .padding([7, 10])
                                .style(theme::input_style)
                                .on_input(Message::RuleTitleChanged)
                                .on_submit(Message::SaveRule),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                    ]
                    .spacing(10),
                    column![
                        text("Group").size(11).color(theme::TEXT_MUTED),
                        pick_list(options, Some(selected), Message::RuleGroupSelected)
                            .text_size(12)
                            .padding([7, 10])
                            .style(theme::pick_list_style)
                            .width(Length::Fill),
                    ]
                    .spacing(4),
                    column![
                        text("Volume Scale").size(11).color(theme::TEXT_MUTED),
                        container(
                            row![
                                button(text("Logarithmic").size(12))
                                    .padding([5, 10])
                                    .style(theme::tab_button(*scale == VolumeScale::Logarithmic))
                                    .on_press(Message::RuleScaleSelected(VolumeScale::Logarithmic)),
                                button(text("Linear").size(12))
                                    .padding([5, 10])
                                    .style(theme::tab_button(*scale == VolumeScale::Linear))
                                    .on_press(Message::RuleScaleSelected(VolumeScale::Linear)),
                            ]
                            .spacing(2),
                        )
                        .padding(3)
                        .style(theme::segmented_bar),
                    ]
                    .spacing(4),
                ]
                .spacing(12);

                if self.controller.config().midi.enabled
                    || midi_volume.is_some()
                    || midi_mute.is_some()
                {
                    body = body
                        .push(
                            container(Space::new().height(1).width(Length::Fill))
                                .style(theme::divider),
                        )
                        .push(
                            column![
                                text("MIDI Control").size(11).color(theme::TEXT_MUTED),
                                self.view_midi_binding_rows(
                                    MidiLearnTarget::RuleVolume,
                                    *midi_volume,
                                    MidiLearnTarget::RuleMute,
                                    *midi_mute,
                                ),
                            ]
                            .spacing(6),
                        );
                }

                body = body
                    .push(
                        container(Space::new().height(1).width(Length::Fill)).style(theme::divider),
                    )
                    .push(footer);

                container(body)
                    .padding(16)
                    .width(Length::Fixed(430.0))
                    .style(theme::modal_card)
                    .into()
            }
            ModalState::GroupEditor {
                editing_id,
                name,
                scale,
                keep_rules_on_delete,
                midi_volume,
                midi_mute,
                midi_add_focused,
            } => {
                let is_edit = editing_id.is_some();
                let heading = if is_edit { "Edit Group" } else { "New Group" };
                let save_label = if is_edit { "Save" } else { "Create" };
                let rule_count = editing_id
                    .and_then(|gid| self.controller.config().find_group(gid))
                    .map(|g| g.rules.len())
                    .unwrap_or(0);

                let mut body = column![
                    row![
                        text(heading)
                            .size(16)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::TEXT),
                        Space::new().width(Length::Fill),
                        button(icons::close(13.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::subtle_icon_button)
                            .on_press(Message::CloseModal),
                    ]
                    .align_y(Alignment::Center),
                    column![
                        text("Group Name").size(11).color(theme::TEXT_MUTED),
                        text_input("Group name", name)
                            .size(12)
                            .padding([7, 10])
                            .style(theme::input_style)
                            .on_input(Message::GroupNameChanged)
                            .on_submit(Message::SaveGroup),
                    ]
                    .spacing(4),
                    column![
                        text("Volume Scale").size(11).color(theme::TEXT_MUTED),
                        container(
                            row![
                                button(text("Logarithmic").size(12))
                                    .padding([5, 10])
                                    .style(theme::tab_button(*scale == VolumeScale::Logarithmic))
                                    .on_press(Message::GroupScaleSelected(VolumeScale::Logarithmic)),
                                button(text("Linear").size(12))
                                    .padding([5, 10])
                                    .style(theme::tab_button(*scale == VolumeScale::Linear))
                                    .on_press(Message::GroupScaleSelected(VolumeScale::Linear)),
                            ]
                            .spacing(2),
                        )
                        .padding(3)
                        .style(theme::segmented_bar),
                    ]
                    .spacing(4),
                ]
                .spacing(12);

                if is_edit && rule_count > 0 {
                    body = body.push(
                        checkbox(*keep_rules_on_delete)
                            .label(if rule_count == 1 {
                                "Keep rule as standalone when deleting"
                            } else {
                                "Keep rules as standalone when deleting"
                            })
                            .size(15)
                            .text_size(12)
                            .on_toggle(Message::GroupKeepRulesToggled),
                    );
                }

                if self.controller.config().midi.enabled
                    || midi_volume.is_some()
                    || midi_mute.is_some()
                    || midi_add_focused.is_some()
                {
                    body = body
                        .push(
                            container(Space::new().height(1).width(Length::Fill))
                                .style(theme::divider),
                        )
                        .push(
                            column![
                                text("MIDI Control").size(11).color(theme::TEXT_MUTED),
                                self.view_midi_binding_rows(
                                    MidiLearnTarget::GroupVolume,
                                    *midi_volume,
                                    MidiLearnTarget::GroupMute,
                                    *midi_mute,
                                ),
                                self.view_midi_button_row(
                                    "Add App",
                                    52.0,
                                    MidiLearnTarget::GroupAddFocused,
                                    *midi_add_focused,
                                ),
                            ]
                            .spacing(6),
                        );
                }

                let mut footer = Row::new().spacing(8).align_y(Alignment::Center);
                if is_edit {
                    footer = footer.push(
                        button(text("Delete").size(12))
                            .padding([6, 10])
                            .style(theme::danger_text_button)
                            .on_press(Message::DeleteGroup),
                    );
                }
                footer = footer
                    .push(Space::new().width(Length::Fill))
                    .push(
                        button(text("Cancel").size(12))
                            .padding([6, 12])
                            .style(theme::secondary_button)
                            .on_press(Message::CloseModal),
                    )
                    .push(
                        button(text(save_label).size(12).font(theme::FONT_SEMIBOLD))
                            .padding([6, 14])
                            .style(theme::primary_button)
                            .on_press(Message::SaveGroup),
                    );

                body = body
                    .push(
                        container(Space::new().height(1).width(Length::Fill))
                            .style(theme::divider),
                    )
                    .push(footer);

                container(body)
                    .padding(16)
                    .width(Length::Fixed(390.0))
                    .style(theme::modal_card)
                    .into()
            }
            ModalState::SimulateLaunch { exe, title } => container(
                column![
                    row![
                        text("Simulate App Launch")
                            .size(15)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::TEXT),
                        Space::new().width(Length::Fill),
                        button(icons::close(13.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::subtle_icon_button)
                            .on_press(Message::CloseModal),
                    ]
                    .align_y(Alignment::Center),
                    column![
                        text("Executable").size(11).color(theme::TEXT_MUTED),
                        text_input("app.exe", exe)
                            .size(12)
                            .font(Font::MONOSPACE)
                            .padding([7, 10])
                            .style(theme::input_style)
                            .on_input(Message::SimExeChanged)
                            .on_submit(Message::LaunchSimulatedSession),
                    ]
                    .spacing(4),
                    column![
                        text("Window Title").size(11).color(theme::TEXT_MUTED),
                        text_input("Window title", title)
                            .size(12)
                            .padding([7, 10])
                            .style(theme::input_style)
                            .on_input(Message::SimTitleChanged)
                            .on_submit(Message::LaunchSimulatedSession),
                    ]
                    .spacing(4),
                    row![
                        Space::new().width(Length::Fill),
                        button(text("Cancel").size(12))
                            .padding([6, 12])
                            .style(theme::secondary_button)
                            .on_press(Message::CloseModal),
                        button(text("Launch").size(12))
                            .padding([6, 14])
                            .style(theme::primary_button)
                            .on_press(Message::LaunchSimulatedSession),
                    ]
                    .spacing(8),
                ]
                .spacing(12),
            )
            .padding(16)
            .width(Length::Fixed(360.0))
            .style(theme::modal_card)
            .into(),
            ModalState::UpdatePrompt {
                latest,
                dont_ask_again,
                ..
            } => container(
                column![
                    row![
                        text("Update Available")
                            .size(15)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::TEXT),
                        Space::new().width(Length::Fill),
                        button(icons::close(13.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::subtle_icon_button)
                            .on_press(Message::DismissUpdatePrompt),
                    ]
                    .align_y(Alignment::Center),
                    text(format!(
                        "New version available (v{latest}). Open releases page?"
                    ))
                    .size(12)
                    .color(theme::TEXT_MUTED),
                    checkbox(*dont_ask_again)
                        .label("Don't ask again")
                        .size(15)
                        .text_size(12)
                        .on_toggle(Message::UpdateDontAskToggled),
                    row![
                        Space::new().width(Length::Fill),
                        button(text("Later").size(12))
                            .padding([6, 12])
                            .style(theme::secondary_button)
                            .on_press(Message::DismissUpdatePrompt),
                        button(text("Open Releases").size(12))
                            .padding([6, 14])
                            .style(theme::primary_button)
                            .on_press(Message::OpenUpdateReleases),
                    ]
                    .spacing(8),
                ]
                .spacing(12),
            )
            .padding(16)
            .width(Length::Fixed(360.0))
            .style(theme::modal_card)
            .into(),
            ModalState::UpdateStatus { message } => container(
                column![
                    row![
                        text("Check for Updates")
                            .size(15)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::TEXT),
                        Space::new().width(Length::Fill),
                        button(icons::close(13.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::subtle_icon_button)
                            .on_press(Message::CloseModal),
                    ]
                    .align_y(Alignment::Center),
                    text(message).size(12).color(theme::TEXT_MUTED),
                    row![
                        Space::new().width(Length::Fill),
                        button(text("OK").size(12))
                            .padding([6, 14])
                            .style(theme::primary_button)
                            .on_press(Message::CloseModal),
                    ],
                ]
                .spacing(12),
            )
            .padding(16)
            .width(Length::Fixed(340.0))
            .style(theme::modal_card)
            .into(),
            ModalState::ClosePrompt { remember, .. } => container(
                column![
                    row![
                        text("Close GainMixer")
                            .size(15)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::TEXT),
                        Space::new().width(Length::Fill),
                        button(icons::close(13.0, theme::TEXT_MUTED))
                            .width(24)
                            .height(24)
                            .padding(0)
                            .style(theme::subtle_icon_button)
                            .on_press(Message::CloseModal),
                    ]
                    .align_y(Alignment::Center),
                    text("Minimize to the system tray or quit GainMixer?")
                        .size(12)
                        .color(theme::TEXT_MUTED),
                    checkbox(*remember)
                        .label("Remember my choice")
                        .size(15)
                        .text_size(12)
                        .on_toggle(Message::ClosePromptRememberToggled),
                    row![
                        button(text("Cancel").size(12))
                            .padding([6, 12])
                            .style(theme::secondary_button)
                            .on_press(Message::CloseModal),
                        Space::new().width(Length::Fill),
                        button(text("Quit").size(12))
                            .padding([6, 12])
                            .style(theme::secondary_button)
                            .on_press(Message::ClosePromptQuit),
                        button(text("Minimize to Tray").size(12))
                            .padding([6, 14])
                            .style(theme::primary_button)
                            .on_press(Message::ClosePromptMinimizeToTray),
                    ]
                    .spacing(8),
                ]
                .spacing(12),
            )
            .padding(16)
            .width(Length::Fixed(370.0))
            .style(theme::modal_card)
            .into(),
            ModalState::Settings => {
                let cfg = self.controller.config();
                let default_scale = cfg.default_volume_scale;
                let default_rule_vol = cfg.default_rule_volume;
                let default_group_vol = cfg.default_group_volume;
                let minimize_to_tray = cfg.minimize_to_tray;
                let close_behavior = cfg.close_behavior;
                let check_updates = cfg.check_updates_on_startup;
                let midi_cfg = cfg.midi.clone();

                let mut midi_section = column![
                    row![
                        checkbox(midi_cfg.enabled)
                            .label("Enable MIDI controller")
                            .size(15)
                            .text_size(12)
                            .on_toggle(Message::SettingsMidiEnabledToggled),
                        Space::new().width(Length::Fill),
                        button(text("Refresh").size(11))
                            .padding([4, 9])
                            .style(theme::secondary_button)
                            .on_press(Message::SettingsMidiRefreshDevices),
                    ]
                    .align_y(Alignment::Center),
                ]
                .spacing(8);

                if midi_cfg.enabled {
                    let device_options = self.midi_devices.clone();
                    let selected_device = midi_cfg.device_name.clone().filter(|d| {
                        device_options.iter().any(|opt| opt == d)
                    });
                    let placeholder = if device_options.is_empty() {
                        "No MIDI devices found"
                    } else {
                        "Select MIDI device..."
                    };

                    midi_section = midi_section
                        .push(
                            row![
                                text("Device")
                                    .size(12)
                                    .color(theme::TEXT_MUTED)
                                    .width(Length::Fixed(64.0)),
                                pick_list(
                                    device_options,
                                    selected_device,
                                    Message::SettingsMidiDeviceSelected,
                                )
                                .placeholder(placeholder)
                                .text_size(12)
                                .padding([5, 9])
                                .style(theme::pick_list_style)
                                .width(Length::Fill),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        )
                        .push(
                            checkbox(midi_cfg.mc_mode)
                                .label("Mackie Control (MC) mode & LED rings")
                                .size(15)
                                .text_size(12)
                                .on_toggle(Message::SettingsMidiMcModeToggled),
                        );

                    if midi_cfg.mc_mode {
                        let ring_mode = midi_cfg.muted_ring_mode;
                        midi_section = midi_section.push(
                            row![
                                text("Muted LED Ring")
                                    .size(12)
                                    .color(theme::TEXT_MUTED),
                                Space::new().width(Length::Fill),
                                container(
                                    row![
                                        button(text("Single Dot").size(12))
                                            .padding([5, 9])
                                            .style(theme::tab_button(
                                                ring_mode == MutedLedRingMode::SingleDot
                                            ))
                                            .on_press(Message::SettingsMidiMutedRingModeChanged(
                                                MutedLedRingMode::SingleDot
                                            )),
                                        button(text("Off").size(12))
                                            .padding([5, 9])
                                            .style(theme::tab_button(
                                                ring_mode == MutedLedRingMode::Off
                                            ))
                                            .on_press(Message::SettingsMidiMutedRingModeChanged(
                                                MutedLedRingMode::Off
                                            )),
                                        button(text("Keep Bar").size(12))
                                            .padding([5, 9])
                                            .style(theme::tab_button(
                                                ring_mode == MutedLedRingMode::KeepBar
                                            ))
                                            .on_press(Message::SettingsMidiMutedRingModeChanged(
                                                MutedLedRingMode::KeepBar
                                            )),
                                    ]
                                    .spacing(2),
                                )
                                .padding(3)
                                .style(theme::segmented_bar),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        );
                    }

                    if let Some(status) = &self.midi_status {
                        let status_color = if self.midi.connected_device().is_some() {
                            theme::SUCCESS
                        } else {
                            theme::TEXT_MUTED
                        };
                        midi_section =
                            midi_section.push(text(status).size(11).color(status_color));
                    }

                    midi_section = midi_section
                        .push(
                            column![
                                text("Master MIDI").size(11).color(theme::TEXT_MUTED),
                                self.view_midi_binding_rows(
                                    MidiLearnTarget::MasterVolume,
                                    midi_cfg.master_volume,
                                    MidiLearnTarget::MasterMute,
                                    midi_cfg.master_mute,
                                ),
                            ]
                            .spacing(6),
                        )
                        .push(
                            column![
                                text("MIDI Actions").size(11).color(theme::TEXT_MUTED),
                                self.view_midi_button_row(
                                    "Add App (Standalone)",
                                    132.0,
                                    MidiLearnTarget::ActionAddFocusedStandalone,
                                    midi_cfg.actions.add_focused_standalone,
                                ),
                                self.view_midi_button_row(
                                    "Mute Focused App",
                                    132.0,
                                    MidiLearnTarget::ActionToggleFocusedMute,
                                    midi_cfg.actions.toggle_focused_mute,
                                ),
                                self.view_midi_button_row(
                                    "Toggle Window",
                                    132.0,
                                    MidiLearnTarget::ActionToggleWindow,
                                    midi_cfg.actions.toggle_window,
                                ),
                                self.view_midi_button_row(
                                    "Media: Play / Pause",
                                    132.0,
                                    MidiLearnTarget::ActionMediaPlayPause,
                                    midi_cfg.actions.media_play_pause,
                                ),
                                self.view_midi_button_row(
                                    "Media: Prev Track",
                                    132.0,
                                    MidiLearnTarget::ActionMediaPrev,
                                    midi_cfg.actions.media_prev,
                                ),
                                self.view_midi_button_row(
                                    "Media: Next Track",
                                    132.0,
                                    MidiLearnTarget::ActionMediaNext,
                                    midi_cfg.actions.media_next,
                                ),
                                self.view_midi_button_row(
                                    "Media: Stop",
                                    132.0,
                                    MidiLearnTarget::ActionMediaStop,
                                    midi_cfg.actions.media_stop,
                                ),
                            ]
                            .spacing(6),
                        );
                }

                container(
                    column![
                        row![
                            text("Settings")
                                .size(16)
                                .font(theme::FONT_SEMIBOLD)
                                .color(theme::TEXT),
                            Space::new().width(Length::Fill),
                            button(icons::close(13.0, theme::TEXT_MUTED))
                                .width(24)
                                .height(24)
                                .padding(0)
                                .style(theme::subtle_icon_button)
                                .on_press(Message::CloseModal),
                        ]
                        .align_y(Alignment::Center),
                        row![
                            text("Default Volume Scale")
                                .size(12)
                                .color(theme::TEXT_MUTED),
                            Space::new().width(Length::Fill),
                            container(
                                row![
                                    button(text("Logarithmic").size(12))
                                        .padding([5, 10])
                                        .style(theme::tab_button(
                                            default_scale == VolumeScale::Logarithmic
                                        ))
                                        .on_press(Message::SettingsDefaultScaleChanged(
                                            VolumeScale::Logarithmic
                                        )),
                                    button(text("Linear").size(12))
                                        .padding([5, 10])
                                        .style(theme::tab_button(
                                            default_scale == VolumeScale::Linear
                                        ))
                                        .on_press(Message::SettingsDefaultScaleChanged(
                                            VolumeScale::Linear
                                        )),
                                ]
                                .spacing(2),
                            )
                            .padding(3)
                            .style(theme::segmented_bar),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        column![
                            row![
                                text("Default Rule Volume")
                                    .size(12)
                                    .color(theme::TEXT_MUTED)
                                    .width(Length::Fixed(135.0)),
                                dual_slider(
                                    default_rule_vol,
                                    None,
                                    false,
                                    Message::SettingsDefaultRuleVolumeChanged,
                                ),
                                text(format!("{}%", (default_rule_vol * 100.0).round() as u8))
                                    .size(12)
                                    .font(Font::MONOSPACE)
                                    .color(theme::TEXT)
                                    .width(Length::Fixed(40.0))
                                    .align_x(Horizontal::Right),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                            row![
                                text("Default Group Volume")
                                    .size(12)
                                    .color(theme::TEXT_MUTED)
                                    .width(Length::Fixed(135.0)),
                                dual_slider(
                                    default_group_vol,
                                    None,
                                    false,
                                    Message::SettingsDefaultGroupVolumeChanged,
                                ),
                                text(format!("{}%", (default_group_vol * 100.0).round() as u8))
                                    .size(12)
                                    .font(Font::MONOSPACE)
                                    .color(theme::TEXT)
                                    .width(Length::Fixed(40.0))
                                    .align_x(Horizontal::Right),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(8),
                        container(Space::new().height(1).width(Length::Fill))
                            .style(theme::divider),
                        column![
                            row![
                                text("Close Button")
                                    .size(12)
                                    .color(theme::TEXT_MUTED),
                                Space::new().width(Length::Fill),
                                container(
                                    row![
                                        button(text("Ask").size(12))
                                            .padding([5, 10])
                                            .style(theme::tab_button(
                                                close_behavior == CloseBehavior::Ask
                                            ))
                                            .on_press(Message::SettingsCloseBehaviorChanged(
                                                CloseBehavior::Ask
                                            )),
                                        button(text("Minimize to Tray").size(12))
                                            .padding([5, 10])
                                            .style(theme::tab_button(
                                                close_behavior == CloseBehavior::MinimizeToTray
                                            ))
                                            .on_press(Message::SettingsCloseBehaviorChanged(
                                                CloseBehavior::MinimizeToTray
                                            )),
                                        button(text("Close").size(12))
                                            .padding([5, 10])
                                            .style(theme::tab_button(
                                                close_behavior == CloseBehavior::Exit
                                            ))
                                            .on_press(Message::SettingsCloseBehaviorChanged(
                                                CloseBehavior::Exit
                                            )),
                                    ]
                                    .spacing(2),
                                )
                                .padding(3)
                                .style(theme::segmented_bar),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                            checkbox(minimize_to_tray)
                                .label("Minimize button hides to tray")
                                .size(15)
                                .text_size(12)
                                .on_toggle(Message::SettingsMinimizeToTrayToggled),
                            row![
                                checkbox(check_updates)
                                    .label("Check for updates on startup")
                                    .size(15)
                                    .text_size(12)
                                    .on_toggle(Message::SettingsCheckUpdatesToggled),
                                Space::new().width(Length::Fill),
                                button(text("Check Now").size(11))
                                    .padding([4, 9])
                                    .style(theme::secondary_button)
                                    .on_press(Message::TrayCheckUpdates),
                            ]
                            .align_y(Alignment::Center),
                            row![
                                text("Configuration")
                                    .size(12)
                                    .color(theme::TEXT_MUTED),
                                Space::new().width(Length::Fill),
                                button(text("Open Config Folder").size(11))
                                    .padding([4, 9])
                                    .style(theme::secondary_button)
                                    .on_press(Message::OpenConfigFolder),
                            ]
                            .align_y(Alignment::Center),
                        ]
                        .spacing(10),
                        container(Space::new().height(1).width(Length::Fill))
                            .style(theme::divider),
                        midi_section,
                        container(Space::new().height(1).width(Length::Fill))
                            .style(theme::divider),
                        row![
                            text(format!("GainMixer v{}", env!("CARGO_PKG_VERSION")))
                                .size(11)
                                .color(theme::TEXT_DIM),
                            Space::new().width(Length::Fill),
                            button(text("Done").size(12).font(theme::FONT_SEMIBOLD))
                                .padding([6, 14])
                                .style(theme::primary_button)
                                .on_press(Message::CloseModal),
                        ]
                        .align_y(Alignment::Center),
                    ]
                    .spacing(12),
                )
                .padding(16)
                .width(Length::Fixed(420.0))
                .style(theme::modal_card)
                .into()
            }
        };

        container(scrollable(
            container(dialog)
                .width(Length::Fill)
                .padding([16, 0])
                .align_x(Horizontal::Center),
        ))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Horizontal::Center)
        .align_y(Vertical::Center)
        .style(theme::modal_backdrop)
        .into()
    }

    fn view_midi_binding_rows(
        &self,
        vol_target: MidiLearnTarget,
        vol: Option<MidiVolumeBinding>,
        mute_target: MidiLearnTarget,
        mute: Option<MidiButtonBinding>,
    ) -> Element<'_, Message> {
        let learning_vol = self.midi_learn == Some(vol_target);

        let vol_label = if learning_vol {
            text("Move knob or fader...")
                .size(11)
                .color(theme::ACCENT)
        } else if let Some(b) = vol {
            text(b.to_string())
                .size(11)
                .font(Font::MONOSPACE)
                .color(theme::TEXT)
        } else {
            text("Not bound").size(11).color(theme::TEXT_DIM)
        };

        let mut vol_row = row![
            text("Volume")
                .size(12)
                .color(theme::TEXT_MUTED)
                .width(Length::Fixed(52.0)),
            vol_label,
            Space::new().width(Length::Fill),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if !learning_vol
            && let Some(b) = vol
            && b.is_cc()
        {
            vol_row = vol_row.push(
                button(text(if b.is_relative() { "Rel" } else { "Abs" }).size(11))
                    .padding([3, 7])
                    .style(theme::secondary_button)
                    .on_press(Message::ToggleMidiVolumeMode(vol_target)),
            );
        }

        if learning_vol {
            vol_row = vol_row.push(
                button(text("Cancel").size(11))
                    .padding([3, 8])
                    .style(theme::secondary_button)
                    .on_press(Message::CancelMidiLearn),
            );
        } else {
            vol_row = vol_row.push(
                button(text("Learn").size(11))
                    .padding([3, 8])
                    .style(theme::secondary_button)
                    .on_press(Message::StartMidiLearn(vol_target)),
            );
            if vol.is_some() {
                vol_row = vol_row.push(
                    button(icons::close(11.0, theme::TEXT_MUTED))
                        .width(22)
                        .height(22)
                        .padding(0)
                        .style(theme::subtle_icon_button)
                        .on_press(Message::ClearMidiBinding(vol_target)),
                );
            }
        }

        let mute_row = self.view_midi_button_row("Mute", 52.0, mute_target, mute);

        column![vol_row, mute_row].spacing(6).into()
    }

    fn view_midi_button_row<'a>(
        &self,
        label: &'a str,
        label_width: f32,
        target: MidiLearnTarget,
        binding: Option<MidiButtonBinding>,
    ) -> Element<'a, Message> {
        let learning = self.midi_learn == Some(target);
        let value_text = if learning {
            text("Press a button...").size(11).color(theme::ACCENT)
        } else if let Some(b) = binding {
            text(b.to_string())
                .size(11)
                .font(Font::MONOSPACE)
                .color(theme::TEXT)
        } else {
            text("Not bound").size(11).color(theme::TEXT_DIM)
        };

        let mut r = row![
            text(label)
                .size(12)
                .color(theme::TEXT_MUTED)
                .width(Length::Fixed(label_width)),
            value_text,
            Space::new().width(Length::Fill),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if learning {
            r = r.push(
                button(text("Cancel").size(11))
                    .padding([3, 8])
                    .style(theme::secondary_button)
                    .on_press(Message::CancelMidiLearn),
            );
        } else {
            r = r.push(
                button(text("Learn").size(11))
                    .padding([3, 8])
                    .style(theme::secondary_button)
                    .on_press(Message::StartMidiLearn(target)),
            );
            if binding.is_some() {
                r = r.push(
                    button(icons::close(11.0, theme::TEXT_MUTED))
                        .width(22)
                        .height(22)
                        .padding(0)
                        .style(theme::subtle_icon_button)
                        .on_press(Message::ClearMidiBinding(target)),
                );
            }
        }

        r.into()
    }
}

fn midi_indicator_badge<'a>(
    vol: Option<MidiVolumeBinding>,
    mute: Option<MidiButtonBinding>,
    add_focused: Option<MidiButtonBinding>,
    midi_enabled: bool,
) -> Option<Element<'a, Message>> {
    if vol.is_none() && mute.is_none() && add_focused.is_none() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(v) = vol {
        parts.push(format!("Vol: {v}"));
    }
    if let Some(m) = mute {
        parts.push(format!("Mute: {m}"));
    }
    if let Some(a) = add_focused {
        parts.push(format!("Add App: {a}"));
    }
    let tip = format!("MIDI · {}", parts.join(" · "));
    let color = if midi_enabled {
        theme::ACCENT
    } else {
        theme::TEXT_DIM
    };
    let badge = container(icons::midi_faders(14.0, color))
        .padding([0, 2])
        .align_y(Vertical::Center);

    Some(
        tooltip(
            badge,
            container(text(tip).size(11))
                .padding([4, 8])
                .style(theme::tooltip_box),
            tooltip::Position::Top,
        )
        .into(),
    )
}

fn learn_volume_binding(msg: MidiMessage, mc_mode: bool) -> Option<MidiVolumeBinding> {
    match msg {
        MidiMessage::PitchBend { channel, .. } => Some(MidiVolumeBinding {
            channel,
            kind: MidiVolumeKind::PitchBend,
        }),
        MidiMessage::ControlChange { channel, cc, value } => {
            let is_mcu_encoder = mc_mode && channel == 0 && (16..=23).contains(&cc);
            let looks_sign_bit = mc_mode && ((1..=10).contains(&value) || (65..=74).contains(&value));
            let kind = if is_mcu_encoder || looks_sign_bit {
                MidiVolumeKind::RelativeCc {
                    cc,
                    encoding: RelativeEncoding::SignBit,
                }
            } else {
                MidiVolumeKind::AbsoluteCc { cc }
            };
            Some(MidiVolumeBinding { channel, kind })
        }
        _ => None,
    }
}

fn learn_button_binding(msg: MidiMessage) -> Option<MidiButtonBinding> {
    match msg {
        MidiMessage::NoteOn {
            channel,
            note,
            velocity,
        } if velocity > 0 => Some(MidiButtonBinding {
            channel,
            kind: MidiButtonKind::Note { note },
        }),
        MidiMessage::ControlChange { channel, cc, value } if value > 0 => Some(MidiButtonBinding {
            channel,
            kind: MidiButtonKind::Cc { cc },
        }),
        _ => None,
    }
}

fn apply_midi_volume(
    binding: MidiVolumeBinding,
    msg: MidiMessage,
    current: f32,
    relative_step: f32,
) -> Option<f32> {
    match (binding.kind, msg) {
        (MidiVolumeKind::AbsoluteCc { cc }, MidiMessage::ControlChange { channel, cc: m_cc, value })
            if channel == binding.channel && m_cc == cc =>
        {
            Some((value as f32 / 127.0).clamp(0.0, 1.0))
        }
        (
            MidiVolumeKind::RelativeCc { cc, encoding },
            MidiMessage::ControlChange {
                channel,
                cc: m_cc,
                value,
            },
        ) if channel == binding.channel && m_cc == cc => {
            let delta = encoding.decode_delta(value);
            if delta == 0 {
                None
            } else {
                Some((current + delta as f32 * relative_step).clamp(0.0, 1.0))
            }
        }
        (MidiVolumeKind::PitchBend, MidiMessage::PitchBend { channel, value })
            if channel == binding.channel =>
        {
            // Many MIDI faders (including X-Touch Mini MC mode) send 7-bit MSB in 14-bit
            // Pitch Bend, topping out at `127 << 7 = 16256` rather than `16383`.
            Some((value as f32 / 16256.0).clamp(0.0, 1.0))
        }
        _ => None,
    }
}

fn matches_midi_button(binding: MidiButtonBinding, msg: MidiMessage) -> bool {
    match (binding.kind, msg) {
        (
            MidiButtonKind::Note { note },
            MidiMessage::NoteOn {
                channel,
                note: m_note,
                velocity,
            },
        ) => channel == binding.channel && m_note == note && velocity > 0,
        (
            MidiButtonKind::Cc { cc },
            MidiMessage::ControlChange {
                channel,
                cc: m_cc,
                value,
            },
        ) => channel == binding.channel && m_cc == cc && value > 0,
        _ => false,
    }
}

fn save_screenshot_png(shot: &window::Screenshot, path: &Path) -> Result<(), String> {
    let w = shot.size.width;
    let h = shot.size.height;
    let size = resvg::tiny_skia::IntSize::from_wh(w, h)
        .ok_or_else(|| format!("invalid screenshot dimensions: {:?}", shot.size))?;

    let radius = (12.0 * shot.scale_factor.max(1.0)).min(w.min(h) as f32 / 2.0);
    let wf = w as f32;
    let hf = h as f32;

    // `window::Screenshot` provides straight sRGB RGBA; apply antialiased rounded corners
    // and premultiply alpha for `tiny_skia::Pixmap`.
    let mut premul = shot.rgba.to_vec();
    for (idx, px) in premul.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (idx as u32 % w) as f32 + 0.5;
        let y = (idx as u32 / w) as f32 + 0.5;

        let dx = (radius - x).max(0.0).max(x - (wf - radius));
        let dy = (radius - y).max(0.0).max(y - (hf - radius));
        let alpha_f = if dx > 0.0 && dy > 0.0 {
            let dist = (dx * dx + dy * dy).sqrt();
            (radius + 0.5 - dist).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let a = ((px[3] as f32) * alpha_f).round() as u16;
        px[3] = a as u8;
        if a < 255 {
            px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
        }
    }

    let pixmap = resvg::tiny_skia::Pixmap::from_vec(premul, size)
        .ok_or_else(|| "screenshot buffer size mismatch".to_string())?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    pixmap.save_png(path).map_err(|e| e.to_string())
}
