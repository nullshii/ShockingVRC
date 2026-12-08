use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use shocking_vrc_app::app_state::{AppState, DeviceSlotInfo};
use shocking_vrc_app::graph_runtime::GraphStatus;
use shocking_vrc_app::remote_runtime::{self as remote_rt, RemoteRuntimeStatus, RemoteSettings};
use shocking_vrc_app::{device_config, graph_presets, graph_store, prefs, presets as preset_store, zone_presets};
use shocking_vrc_core::cli::{
    AggregationMode, AlarmChannels, AlarmConfig, AlarmStatus, ChannelConfig, CliConfig, CliStatus, ContactMode,
    EngineMode, MotionNorms, PowerLimits, UkfConfig, ZoneEntry, ZoneId,
};
use shocking_vrc_core::graph::{Graph, GraphPreset, GraphPresetEntry};
use shocking_vrc_core::modulation::config::ModulationConfig;
use shocking_vrc_core::osc::{AvatarSchema, OutputSource};
use shocking_vrc_core::presets::{ChannelPreset, PresetEntry, ZonePresetEntry};
use shocking_vrc_core::{DownloadProgress, ReleaseInfo, ZoneEvent};
use shocking_vrc_remote::link::OfferedRole;
use shocking_vrc_remote::service::{ConsentAnswer, InviteRequest};
use shocking_vrc_remote::store::Lifetime;

use crate::model::{Channel, ModKind};

#[derive(Clone)]
pub struct Snapshot {
    pub config: CliConfig,
    pub status: CliStatus,
    pub alarm: AlarmConfig,
    pub alarm_status: AlarmStatus,
    pub avatar_zones: Vec<ZoneEvent>,
    pub avatar_schema: Arc<AvatarSchema>,
    pub vrchat_found: bool,
    pub haptics_disabled: bool,
    pub osc_port: u16,
    pub oscquery_port: Option<u16>,
    pub devices: Vec<DeviceSlotInfo>,
    pub active_device: usize,
    pub revision: u64,
    pub mode: EngineMode,
    pub graph: GraphStatus,
    pub remote_enabled: bool,
    pub remote: RemoteRuntimeStatus,
    pub remote_graph: GraphStatus,
    pub remote_settings: RemoteSettings,
}

impl Snapshot {
    pub fn empty_for_test() -> Self {
        Self::empty()
    }

    fn empty() -> Self {
        Self {
            config: CliConfig::default(),
            status: empty_status(),
            alarm: AlarmConfig::default(),
            alarm_status: AlarmStatus::default(),
            avatar_zones: Vec::new(),
            avatar_schema: Arc::new(AvatarSchema::default()),
            vrchat_found: false,
            haptics_disabled: false,
            osc_port: 0,
            oscquery_port: None,
            devices: Vec::new(),
            active_device: 0,
            revision: 0,
            mode: EngineMode::Classic,
            graph: GraphStatus::default(),
            remote_enabled: false,
            remote: RemoteRuntimeStatus::default(),
            remote_graph: GraphStatus::default(),
            remote_settings: RemoteSettings::default(),
        }
    }

    pub fn channel(&self, ch: Channel) -> &ChannelConfig {
        match ch {
            Channel::A => &self.config.channel_a,
            Channel::B => &self.config.channel_b,
        }
    }

    pub fn channel_status(&self, ch: Channel) -> &shocking_vrc_core::cli::ChannelStatus {
        match ch {
            Channel::A => &self.status.channel_a,
            Channel::B => &self.status.channel_b,
        }
    }

    pub fn active(&self) -> Option<&DeviceSlotInfo> {
        self.devices.get(self.active_device)
    }

    pub fn has_device(&self) -> bool {
        !self.devices.is_empty()
    }

    pub fn mod_slot(&self, ch: Channel, kind: ModKind, seg: usize) -> &Option<ModulationConfig> {
        let c = self.channel(ch);
        match kind {
            ModKind::Freq => &c.freq_modulation[seg],
            ModKind::Intensity => &c.intensity_modulation[seg],
        }
    }
}

pub fn empty_status() -> CliStatus {
    let ch = || shocking_vrc_core::cli::ChannelStatus {
        raw_level: 0.0,
        strength: 0,
        frequency: [0; 4],
        active_zones: Vec::new(),
        kinematics: Default::default(),
    };
    CliStatus {
        channel_a: ch(),
        channel_b: ch(),
        device_connected: false,
    }
}

#[derive(Clone, Default)]
pub struct PresetState {
    pub entries: Vec<PresetEntry>,
    pub loading: bool,
    pub error: Option<String>,
    pub source: String,
}

#[derive(Clone, Default)]
pub struct ZonePresetState {
    pub entries: Vec<ZonePresetEntry>,
}

#[derive(Clone, Default)]
pub struct GraphDocShared {
    pub graph: Arc<Graph>,
    pub rev: u64,
    pub replaced: u64,
}

#[derive(Clone, Default)]
pub struct GraphPresetState {
    pub entries: Vec<GraphPresetEntry>,
}

#[derive(Clone, Default)]
pub struct RemoteUiShared {
    pub link: Option<String>,
    pub code: Option<String>,
    pub pending_link: Option<String>,
}

#[derive(Clone, Default)]
pub struct UpdateState {
    pub available: Option<ReleaseInfo>,
    pub checking: bool,
    pub downloading: bool,
    pub progress: Option<DownloadProgress>,
    pub error: Option<String>,
    pub pending: Option<(std::path::PathBuf, Vec<String>)>,
    pub dismissed: bool,
    last_progress_at: Option<Instant>,
}

pub struct Shared {
    pub snapshot: RwLock<Snapshot>,
    pub presets: RwLock<PresetState>,
    pub zone_presets: RwLock<ZonePresetState>,
    pub update: RwLock<UpdateState>,
    pub toast: RwLock<Option<Toast>>,
    pub graph_doc: RwLock<GraphDocShared>,
    pub graph_presets: RwLock<GraphPresetState>,
    pub known_devices: RwLock<Vec<String>>,
    pub remote_graph_doc: RwLock<GraphDocShared>,
    pub remote_ui: RwLock<RemoteUiShared>,
    aux_rev: AtomicU64,
    graphics_mode: AtomicU8,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

impl Shared {
    fn new() -> Self {
        Self {
            snapshot: RwLock::new(Snapshot::empty()),
            presets: RwLock::new(PresetState::default()),
            zone_presets: RwLock::new(ZonePresetState::default()),
            update: RwLock::new(UpdateState::default()),
            toast: RwLock::new(None),
            graph_doc: RwLock::new(GraphDocShared::default()),
            graph_presets: RwLock::new(GraphPresetState::default()),
            known_devices: RwLock::new(Vec::new()),
            remote_graph_doc: RwLock::new(GraphDocShared::default()),
            remote_ui: RwLock::new(RemoteUiShared::default()),
            aux_rev: AtomicU64::new(0),
            graphics_mode: AtomicU8::new(0),
        }
    }

    pub fn set_graphics_mode(&self, mode: crate::graphics::Mode) {
        let v = match mode {
            crate::graphics::Mode::Full => 0,
            crate::graphics::Mode::Lite => 1,
        };
        self.graphics_mode.store(v, Ordering::Relaxed);
    }

    pub fn graphics_mode(&self) -> crate::graphics::Mode {
        if self.graphics_mode.load(Ordering::Relaxed) == 1 {
            crate::graphics::Mode::Lite
        } else {
            crate::graphics::Mode::Full
        }
    }

    fn bump_aux(&self) {
        self.aux_rev.fetch_add(1, Ordering::Relaxed);
    }

    pub fn graph_doc(&self) -> GraphDocShared {
        self.graph_doc.read().map(|d| d.clone()).unwrap_or_default()
    }

    pub fn remote_graph_doc(&self) -> GraphDocShared {
        self.remote_graph_doc.read().map(|d| d.clone()).unwrap_or_default()
    }

    pub fn remote_ui(&self) -> RemoteUiShared {
        self.remote_ui.read().map(|d| d.clone()).unwrap_or_default()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
            .read()
            .map(|s| s.clone())
            .unwrap_or_else(|_| Snapshot::empty())
    }

    pub fn notify(&self, kind: ToastKind, text: impl Into<String>) {
        if let Ok(mut slot) = self.toast.write() {
            *slot = Some(Toast {
                text: text.into(),
                kind,
                at: Instant::now(),
            });
            self.bump_aux();
        }
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    SwitchDevice(usize),

    AddZone(Channel, ZoneId),
    AddAllAvatarZones(Channel),
    RemoveZone(Channel, usize),
    SetZoneMode(Channel, usize, ContactMode),
    SetZoneScale(Channel, usize, u8),
    SetZoneThresholdMin(Channel, usize, u8),
    SetZoneThresholdMax(Channel, usize, u8),

    SetFrequency(Channel, usize, u8),
    SetIntensity(Channel, usize, u8),
    SetLimitMin(Channel, u8),
    SetLimitMax(Channel, u8),
    SetAggregation(Channel, AggregationMode),
    SaveConfig,
    LoadConfig,

    SetUkf(UkfConfig),
    ResetUkf,
    SetNorms(MotionNorms),
    ResetNorms,

    ApplyModulation(Channel, ModKind, usize, Box<ModulationConfig>),
    ClearModulation(Channel, ModKind, usize),
    ClearChannelModulation(Channel),

    RefreshPresets,
    ApplyPreset(Channel, usize),
    SaveUserPreset {
        channel: Channel,
        name: String,
        author: String,
    },
    DeleteUserPreset(usize),

    ReloadZonePresets,
    ApplyZonePreset(usize),
    SaveZonePreset(String),
    DeleteZonePreset(usize),

    SetAlarmConfig(Box<AlarmConfig>),
    SetAlarmChannels(AlarmChannels),
    AlarmTest,
    AlarmStop,
    AlarmSnooze,

    SetAutoSave(bool),
    SetAlarmTabVisible(bool),
    SetSpoofGuard(bool),

    SetMode(EngineMode),
    SetGraph(Box<Graph>),
    GraphPanic(bool),
    SetGraphCaps([u8; 2]),
    SaveGraph,
    ReloadGraph,
    ExportGraph(String),
    ImportGraph(std::path::PathBuf),
    RefreshGraphPresets,
    SaveGraphPreset(Box<GraphPreset>),
    DeleteGraphPreset(String),
    RenameGraphPreset(String, String),
    ImportGraphPreset(std::path::PathBuf),
    ExportGraphPreset(String),
    RefreshAvatarSchema,

    CheckUpdate,
    StartUpdateDownload,
    SkipUpdateVersion,
    DismissUpdate,

    SetRemoteEnabled(bool),
    SetRemoteSettings(Box<RemoteSettings>),
    SetRemoteGraph(Box<Graph>),
    SaveRemoteGraph,
    ReloadRemoteGraph,
    RemoteCreateInvite {
        role: OfferedRole,
        lifetime: Lifetime,
        passphrase: String,
        label: String,
        trusted: bool,
    },
    RemoteCreateWebCode {
        lifetime: Lifetime,
        trusted: bool,
    },
    RemoteRevokeInvite(String),
    RemoteRevokePartner(String),
    RemoteAutoAccept(String, bool),
    RemoteConnectLink {
        link: String,
        passphrase: String,
    },
    RemoteConnectPartner(String),
    RemoteConsent(ConsentAnswer),
    RemoteStop,
    RemoteStopSession(u64),
    RemoteFeedback(shocking_vrc_remote::protocol::FeedbackKind),
    RemoteExportLog,
    RemoteRegisterScheme,
    RemoteDismissResult,
}

impl Command {
    fn persists(&self) -> bool {
        matches!(
            self,
            Command::AddZone(..)
                | Command::AddAllAvatarZones(..)
                | Command::RemoveZone(..)
                | Command::SetZoneMode(..)
                | Command::SetZoneScale(..)
                | Command::SetZoneThresholdMin(..)
                | Command::SetZoneThresholdMax(..)
                | Command::SetFrequency(..)
                | Command::SetIntensity(..)
                | Command::SetLimitMin(..)
                | Command::SetLimitMax(..)
                | Command::SetAggregation(..)
                | Command::SetUkf(..)
                | Command::ResetUkf
                | Command::SetNorms(..)
                | Command::ResetNorms
                | Command::ApplyModulation(..)
                | Command::ClearModulation(..)
                | Command::ClearChannelModulation(..)
                | Command::ApplyPreset(..)
                | Command::ApplyZonePreset(..)
        )
    }
}

#[derive(Clone)]
pub struct Bridge {
    tx: UnboundedSender<Command>,
    pub shared: Arc<Shared>,
}

impl Bridge {
    pub fn detached() -> (Self, UnboundedReceiver<Command>) {
        let (tx, rx) = unbounded_channel();
        (
            Self {
                tx,
                shared: Arc::new(Shared::new()),
            },
            rx,
        )
    }

    pub fn set_snapshot(&self, snap: Snapshot) {
        if let Ok(mut slot) = self.shared.snapshot.write() {
            *slot = snap;
        }
    }

    pub fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_err() {
            log::error!("[gui] command channel closed");
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.snapshot()
    }
}

pub fn spawn(state: Arc<AppState>, repaint: impl Fn() + Send + Sync + 'static) -> Bridge {
    let (tx, rx) = unbounded_channel();
    let shared = Arc::new(Shared::new());
    shocking_vrc_core::cli::set_spoof_guard(prefs::load_ui_prefs().spoof_guard);
    let bridge = Bridge {
        tx,
        shared: Arc::clone(&shared),
    };

    let worker = Worker {
        state,
        shared: Arc::clone(&shared),
        active_device: 0,
        auto_save: prefs::load_ui_prefs().auto_save,
        dirty: false,
        repaint: Box::new(repaint),
        last_sig: None,
        last_aux_rev: 0,
        last_telemetry_repaint: Instant::now(),
    };
    tokio::spawn(worker.run(rx));

    bridge
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SnapshotSig {
    structural: u64,
    telemetry: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublishChange {
    None,
    Telemetry,
    Immediate,
}

fn snapshot_sig(snap: &Snapshot) -> SnapshotSig {
    let mut sh = DefaultHasher::new();
    snap.vrchat_found.hash(&mut sh);
    snap.haptics_disabled.hash(&mut sh);
    snap.osc_port.hash(&mut sh);
    snap.oscquery_port.hash(&mut sh);
    snap.active_device.hash(&mut sh);
    std::mem::discriminant(&snap.mode).hash(&mut sh);
    snap.remote_enabled.hash(&mut sh);
    snap.devices.len().hash(&mut sh);
    for d in &snap.devices {
        d.mac.hash(&mut sh);
        d.name.hash(&mut sh);
        d.battery.hash(&mut sh);
        d.connected.hash(&mut sh);
        d.reconnecting.hash(&mut sh);
    }
    snap.avatar_zones.len().hash(&mut sh);
    for z in &snap.avatar_zones {
        z.zone_type.hash(&mut sh);
        z.id.hash(&mut sh);
    }
    snap.avatar_schema.generation.hash(&mut sh);
    std::mem::discriminant(&snap.alarm_status.phase).hash(&mut sh);
    snap.alarm_status.attempt.hash(&mut sh);
    snap.alarm_status.test.hash(&mut sh);
    snap.alarm.enabled.hash(&mut sh);
    snap.alarm.hour.hash(&mut sh);
    snap.alarm.minute.hash(&mut sh);
    snap.graph.valid.hash(&mut sh);
    snap.graph.panic.hash(&mut sh);
    snap.graph.ui_panic.hash(&mut sh);
    snap.graph.doc_rev.hash(&mut sh);
    snap.graph.caps.hash(&mut sh);
    snap.graph.issues.len().hash(&mut sh);
    snap.remote.service.sessions.len().hash(&mut sh);
    snap.remote.service.consent.is_some().hash(&mut sh);
    snap.remote.service.connecting.hash(&mut sh);
    snap.remote.service.last_error.hash(&mut sh);
    snap.remote.service.invites.len().hash(&mut sh);
    snap.remote.service.partners.len().hash(&mut sh);
    snap.remote.service.listening.hash(&mut sh);
    std::mem::discriminant(&snap.remote.service.vds).hash(&mut sh);

    let mut th = DefaultHasher::new();
    for ch in [&snap.status.channel_a, &snap.status.channel_b] {
        ch.raw_level.to_bits().hash(&mut th);
        ch.strength.hash(&mut th);
        ch.frequency.hash(&mut th);
        ch.active_zones.len().hash(&mut th);
        for (id, lv) in &ch.active_zones {
            id.hash(&mut th);
            lv.to_bits().hash(&mut th);
        }
        ch.kinematics.depth.to_bits().hash(&mut th);
        ch.kinematics.speed.to_bits().hash(&mut th);
        ch.kinematics.acc.to_bits().hash(&mut th);
        ch.kinematics.recoil.to_bits().hash(&mut th);
    }
    snap.status.device_connected.hash(&mut th);
    snap.alarm_status.strength.hash(&mut th);
    snap.alarm_status.elapsed_secs.hash(&mut th);
    snap.alarm_status.snooze_left_secs.hash(&mut th);
    snap.alarm_status.auto_stop_in_secs.hash(&mut th);
    snap.alarm_status.next_fire_in_mins.hash(&mut th);
    for z in &snap.avatar_zones {
        z.level.to_bits().hash(&mut th);
        z.velocity.to_bits().hash(&mut th);
    }
    if snap.mode == EngineMode::Graph {
        snap.graph.outputs.len().hash(&mut th);
        for o in &snap.graph.outputs {
            o.mac.hash(&mut th);
            for ch in &o.channels {
                ch.safe.strength.hash(&mut th);
                ch.safe.limit_max.hash(&mut th);
            }
        }
        snap.graph.probe.nodes.len().hash(&mut th);
        for (id, p) in &snap.graph.probe.nodes {
            id.hash(&mut th);
            for v in &p.outputs {
                v.to_bits().hash(&mut th);
            }
        }
        snap.graph.osc_statuses.len().hash(&mut th);
        for (id, st) in &snap.graph.osc_statuses {
            id.hash(&mut th);
            st.hash_into(&mut th);
        }
    }
    if snap.remote_enabled {
        snap.remote.my_remote_output.hash(&mut th);
        snap.remote.osc_statuses.len().hash(&mut th);
        for (id, st) in &snap.remote.osc_statuses {
            id.hash(&mut th);
            st.hash_into(&mut th);
        }
        for s in &snap.remote.service.sessions {
            s.id.hash(&mut th);
            s.secs.hash(&mut th);
            s.latency_ms.hash(&mut th);
            s.live.hash(&mut th);
            s.partner_output.slots.hash(&mut th);
        }
    }

    SnapshotSig {
        structural: sh.finish(),
        telemetry: th.finish(),
    }
}

struct Worker {
    state: Arc<AppState>,
    shared: Arc<Shared>,
    active_device: usize,
    auto_save: bool,
    dirty: bool,
    repaint: Box<dyn Fn() + Send + Sync>,
    last_sig: Option<SnapshotSig>,
    last_aux_rev: u64,
    last_telemetry_repaint: Instant,
}

impl Worker {
    async fn run(mut self, mut rx: UnboundedReceiver<Command>) {
        self.reload_zone_presets();
        self.start_preset_refresh();
        self.reload_graph_presets();
        if let Ok(mut r) = self.shared.remote_ui.write() {
            r.pending_link = self.state.remote.take_pending_link();
        }
        if let Ok(mut k) = self.shared.known_devices.write() {
            *k = shocking_vrc_core::ble::known_devices::KnownDeviceList::load()
                .addresses()
                .to_vec();
        }
        self.publish().await;
        self.last_aux_rev = self.shared.aux_rev.load(Ordering::Relaxed);

        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    self.apply(cmd).await;
                    while let Ok(next) = rx.try_recv() {
                        self.apply(next).await;
                    }
                    self.flush_persist().await;
                    self.publish().await;
                    self.last_aux_rev = self.shared.aux_rev.load(Ordering::Relaxed);
                    self.last_telemetry_repaint = Instant::now();
                    (self.repaint)();
                }
                _ = ticker.tick() => {
                    let change = self.publish().await;
                    let toast_expired = self.expire_toast();
                    let download_stalled = self.check_download_stall();
                    let aux_rev = self.shared.aux_rev.load(Ordering::Relaxed);
                    let aux_changed = aux_rev != self.last_aux_rev || toast_expired || download_stalled;
                    self.last_aux_rev = aux_rev;

                    let should_repaint = if aux_changed || change == PublishChange::Immediate {
                        true
                    } else if change == PublishChange::Telemetry {
                        match self.shared.graphics_mode() {
                            crate::graphics::Mode::Full => true,
                            crate::graphics::Mode::Lite => {
                                self.last_telemetry_repaint.elapsed() >= crate::graphics::TELEMETRY_INTERVAL_LITE
                            }
                        }
                    } else {
                        false
                    };

                    if should_repaint {
                        self.last_telemetry_repaint = Instant::now();
                        (self.repaint)();
                    }
                }
            }
        }
    }

    fn engine(&self) -> Option<shocking_vrc_core::CliEngine> {
        self.state.engine_at(self.active_device)
    }

    fn active_mac(&self) -> Option<String> {
        self.state.slot_infos().get(self.active_device).map(|d| d.mac.clone())
    }

    async fn publish(&mut self) -> PublishChange {
        let devices = self.state.slot_infos();
        if !devices.is_empty() && self.active_device >= devices.len() {
            self.active_device = devices.len() - 1;
        }

        let (config, status) = match self.engine() {
            Some(engine) => (engine.config().await, engine.current_status().await),
            None => (self.state.default_config.clone(), empty_status()),
        };

        let snap = Snapshot {
            config,
            status,
            alarm: self.state.alarm.config(),
            alarm_status: self.state.alarm.status(),
            avatar_zones: self.state.scanner.zones().await,
            avatar_schema: self.state.scanner.avatar_schema(),
            vrchat_found: self.state.scanner.vrchat_connected().await,
            haptics_disabled: self.state.scanner.haptics_disabled(),
            osc_port: self.state.scanner.port().await,
            oscquery_port: self.state.scanner.oscquery_port().await,
            devices,
            active_device: self.active_device,
            mode: self.state.graph.mode(),
            graph: self.state.graph.status(),
            remote_enabled: self.state.remote.is_enabled(),
            remote_graph: GraphStatus::default(),
            remote: self.state.remote.status(),
            remote_settings: self.state.remote.settings(),
            revision: self
                .shared
                .snapshot
                .read()
                .map(|s| s.revision.wrapping_add(1))
                .unwrap_or(0),
        };
        let mut snap = snap;
        if snap.remote_enabled {
            snap.remote_graph = remote_graph_status(&snap);
        }
        let sig = snapshot_sig(&snap);
        let change = match self.last_sig {
            None => PublishChange::Immediate,
            Some(prev) if prev.structural != sig.structural => PublishChange::Immediate,
            Some(prev) if prev.telemetry != sig.telemetry => PublishChange::Telemetry,
            Some(_) => PublishChange::None,
        };
        self.last_sig = Some(sig);

        if let Ok(mut slot) = self.shared.snapshot.write() {
            *slot = snap;
        }
        self.publish_graph_doc(false);
        self.publish_remote_graph_doc(false);
        change
    }

    fn publish_remote_graph_doc(&self, replaced: bool) {
        if !self.state.remote.is_enabled() {
            return;
        }
        let rev = self.state.remote.doc_rev();
        let current = self.shared.remote_graph_doc.read().map(|d| d.rev).unwrap_or(0);
        if rev == current && !replaced {
            return;
        }
        let (graph, rev) = self.state.remote.graph();
        if let Ok(mut d) = self.shared.remote_graph_doc.write() {
            d.graph = Arc::new(graph);
            d.rev = rev;
            if replaced {
                d.replaced = d.replaced.wrapping_add(1);
            }
        }
    }

    fn remote_service(&self) -> Option<shocking_vrc_remote::service::RemoteService> {
        let svc = self.state.remote.service();
        if svc.is_none() {
            self.notify(ToastKind::Error, "Turn on partner remote first");
        }
        svc
    }

    fn remote_ui(&self, f: impl FnOnce(&mut RemoteUiShared)) {
        if let Ok(mut r) = self.shared.remote_ui.write() {
            f(&mut r);
        }
    }

    fn publish_graph_doc(&self, replaced: bool) {
        let rev = self.state.graph.doc_rev();
        let current = self.shared.graph_doc.read().map(|d| d.rev).unwrap_or(0);
        if rev == current && !replaced {
            return;
        }
        let (graph, rev) = self.state.graph.graph();
        if let Ok(mut d) = self.shared.graph_doc.write() {
            d.graph = Arc::new(graph);
            d.rev = rev;
            if replaced {
                d.replaced = d.replaced.wrapping_add(1);
            }
        }
    }

    fn reload_graph_presets(&self) {
        let entries = graph_presets::load_graph_presets();
        if let Ok(mut p) = self.shared.graph_presets.write() {
            p.entries = entries;
        }
    }

    fn graph_preset(&self, id: &str) -> Option<GraphPresetEntry> {
        self.shared
            .graph_presets
            .read()
            .ok()
            .and_then(|p| p.entries.iter().find(|e| e.id == id).cloned())
    }

    fn expire_toast(&self) -> bool {
        let stale = self
            .shared
            .toast
            .read()
            .ok()
            .and_then(|t| t.clone())
            .is_some_and(|t| t.at.elapsed() > Duration::from_secs(4));
        if stale && let Ok(mut slot) = self.shared.toast.write() {
            *slot = None;
            self.shared.bump_aux();
            return true;
        }
        false
    }

    fn notify(&self, kind: ToastKind, text: impl Into<String>) {
        self.shared.notify(kind, text);
    }

    async fn mutate<F: FnOnce(&mut CliConfig)>(&mut self, f: F) -> bool {
        let Some(engine) = self.engine() else {
            self.notify(ToastKind::Error, "No device — connect a Coyote first");
            return false;
        };
        let mut cfg = engine.config().await;
        f(&mut cfg);
        engine.set_config(cfg).await;
        true
    }

    async fn mutate_channel<F: FnOnce(&mut ChannelConfig)>(&mut self, ch: Channel, f: F) -> bool {
        self.mutate(|cfg| {
            f(match ch {
                Channel::A => &mut cfg.channel_a,
                Channel::B => &mut cfg.channel_b,
            })
        })
        .await
    }

    async fn apply(&mut self, cmd: Command) {
        let persists = cmd.persists();
        match cmd {
            Command::SwitchDevice(i) => {
                if i < self.state.slot_infos().len() {
                    self.active_device = i;
                }
            }

            Command::AddZone(ch, id) => {
                let entry = ZoneEntry::with_default_mode(id.clone());
                let added = self
                    .mutate_channel(ch, |c| {
                        if let Some(existing) = c.zones.iter_mut().find(|e| e.id == entry.id) {
                            existing.mode = entry.mode;
                        } else {
                            c.zones.push(entry);
                        }
                    })
                    .await;
                if added {
                    log::info!("[ch-{}] Zone added: {id} [depth]", ch.label());
                }
            }
            Command::AddAllAvatarZones(ch) => {
                let zones = self.state.scanner.zones().await;
                let mut added = 0usize;
                let ok = self
                    .mutate_channel(ch, |c| {
                        for z in &zones {
                            let id = ZoneId::new(z.zone_type, &z.id);
                            if !c.zones.iter().any(|e| e.id.matches(&id)) {
                                c.zones.push(ZoneEntry::with_default_mode(id));
                                added += 1;
                            }
                        }
                    })
                    .await;
                if ok {
                    log::info!("[ch-{}] Added {added} zone(s) from avatar", ch.label());
                    self.notify(ToastKind::Success, format!("Added {added} zone(s) to channel {}", ch.label()));
                }
            }
            Command::RemoveZone(ch, i) => {
                let mut removed = None;
                let ok = self
                    .mutate_channel(ch, |c| {
                        if i < c.zones.len() {
                            removed = Some(c.zones.remove(i).id);
                        }
                    })
                    .await;
                if let (true, Some(id)) = (ok, removed) {
                    log::info!("[ch-{}] Zone removed: {id}", ch.label());
                }
            }
            Command::SetZoneMode(ch, i, mode) => {
                let mut name = None;
                let ok = self
                    .mutate_channel(ch, |c| {
                        if let Some(e) = c.zones.get_mut(i) {
                            e.mode = mode;
                            name = Some(e.id.clone());
                        }
                    })
                    .await;
                if let (true, Some(id)) = (ok, name) {
                    log::info!("[ch-{}] Mode for {id} set to {mode}", ch.label());
                }
            }
            Command::SetZoneScale(ch, i, v) => {
                self.mutate_channel(ch, |c| {
                    if let Some(e) = c.zones.get_mut(i) {
                        e.scale = v.min(100);
                    }
                })
                .await;
            }
            Command::SetZoneThresholdMin(ch, i, v) => {
                self.mutate_channel(ch, |c| {
                    if let Some(e) = c.zones.get_mut(i) {
                        e.min_threshold = v
                            .clamp(ZoneEntry::THRESHOLD_MIN, ZoneEntry::THRESHOLD_MAX)
                            .min(e.max_threshold);
                    }
                })
                .await;
            }
            Command::SetZoneThresholdMax(ch, i, v) => {
                self.mutate_channel(ch, |c| {
                    if let Some(e) = c.zones.get_mut(i) {
                        e.max_threshold = v
                            .clamp(ZoneEntry::THRESHOLD_MIN, ZoneEntry::THRESHOLD_MAX)
                            .max(e.min_threshold);
                    }
                })
                .await;
            }

            Command::SetFrequency(ch, seg, v) => {
                self.mutate_channel(ch, |c| c.frequency[seg.min(3)] = v.clamp(10, 255))
                    .await;
            }
            Command::SetIntensity(ch, seg, v) => {
                self.mutate_channel(ch, |c| c.intensity[seg.min(3)] = v.min(100)).await;
            }
            Command::SetLimitMin(ch, v) => {
                self.mutate_channel(ch, |c| c.limits = PowerLimits::new(v, c.limits.max))
                    .await;
            }
            Command::SetLimitMax(ch, v) => {
                self.mutate_channel(ch, |c| c.limits = PowerLimits::new(c.limits.min, v))
                    .await;
            }
            Command::SetAggregation(ch, mode) => {
                if self.mutate_channel(ch, |c| c.aggregation = mode).await {
                    log::info!("[ch-{}] Aggregation set to {mode:?}", ch.label());
                }
            }
            Command::SaveConfig => {
                let Some(mac) = self.active_mac() else {
                    self.notify(ToastKind::Error, "No device to save for");
                    return;
                };
                let Some(engine) = self.engine() else { return };
                let cfg = engine.config().await;
                let mut ok = true;
                match device_config::save_device_config(&mac, &cfg) {
                    Ok(_) => log::info!("[config] Saved device config for {mac}"),
                    Err(e) => {
                        ok = false;
                        log::error!("[config] Save failed: {e}");
                    }
                }
                match prefs::save_config(prefs::CONFIG_FILE, &cfg) {
                    Ok(_) => log::info!("[config] Saved default to {}", prefs::CONFIG_FILE),
                    Err(e) => {
                        ok = false;
                        log::error!("[config] Default save failed: {e}");
                    }
                }
                if ok {
                    self.notify(ToastKind::Success, "Settings saved");
                } else {
                    self.notify(ToastKind::Error, "Save failed — see the log");
                }
            }
            Command::LoadConfig => {
                let Some(mac) = self.active_mac() else { return };
                let Some(engine) = self.engine() else { return };
                let cfg = device_config::load_device_config(&mac, &self.state.default_config);
                engine.set_config(cfg).await;
                engine.sync_hardware_limits().await;
                log::info!("[config] Loaded device config for {mac}");
                self.notify(ToastKind::Success, "Settings reloaded from disk");
            }

            Command::SetUkf(p) => {
                if let Some(e) = self.engine() {
                    e.set_ukf_params(p).await;
                }
            }
            Command::ResetUkf => {
                if let Some(e) = self.engine() {
                    e.set_ukf_params(UkfConfig::default()).await;
                    log::info!("[ukf] Reset to defaults");
                    self.notify(ToastKind::Info, "UKF reset to defaults");
                }
            }
            Command::SetNorms(n) => {
                if let Some(e) = self.engine() {
                    e.set_norms(n).await;
                }
            }
            Command::ResetNorms => {
                if let Some(e) = self.engine() {
                    e.set_norms(MotionNorms::default()).await;
                    log::info!("[norms] Reset to defaults");
                    self.notify(ToastKind::Info, "Normalisation reset to defaults");
                }
            }

            Command::ApplyModulation(ch, kind, seg, cfg) => {
                let mut cfg = *cfg;
                cfg.sanitise(kind == ModKind::Intensity);
                let summary = cfg.to_string();
                let ok = self
                    .mutate_channel(ch, |c| {
                        let slot = match kind {
                            ModKind::Freq => &mut c.freq_modulation,
                            ModKind::Intensity => &mut c.intensity_modulation,
                        };
                        slot[seg.min(3)] = Some(cfg);
                    })
                    .await;
                if ok {
                    log::info!("[ch-{}] {}[{seg}] modulation set: {summary}", ch.label(), kind.short());
                    self.notify(
                        ToastKind::Success,
                        format!("Modulation applied to {} {}[{seg}]", ch.label(), kind.short()),
                    );
                }
            }
            Command::ClearModulation(ch, kind, seg) => {
                let ok = self
                    .mutate_channel(ch, |c| {
                        let slot = match kind {
                            ModKind::Freq => &mut c.freq_modulation,
                            ModKind::Intensity => &mut c.intensity_modulation,
                        };
                        slot[seg.min(3)] = None;
                    })
                    .await;
                if ok {
                    log::info!("[ch-{}] Modulation seg[{seg}] disabled ({})", ch.label(), kind.short());
                }
            }
            Command::ClearChannelModulation(ch) => {
                let ok = self
                    .mutate_channel(ch, |c| {
                        for i in 0..4 {
                            c.freq_modulation[i] = None;
                            c.intensity_modulation[i] = None;
                        }
                    })
                    .await;
                if ok {
                    log::info!("[ch-{}] All modulation disabled (both)", ch.label());
                    self.notify(ToastKind::Info, format!("Cleared all modulation on channel {}", ch.label()));
                }
            }

            Command::RefreshPresets => self.start_preset_refresh(),
            Command::ApplyPreset(ch, i) => {
                let entry = self.shared.presets.read().ok().and_then(|p| p.entries.get(i).cloned());
                let Some(entry) = entry else {
                    self.notify(ToastKind::Error, "No preset selected");
                    return;
                };
                let preset = entry.preset.clone();
                if self.mutate_channel(ch, |c| preset.apply_to(c)).await {
                    log::info!("[ch-{}] Preset applied: {} (limits unchanged)", ch.label(), entry.name);
                    self.notify(
                        ToastKind::Success,
                        format!("“{}” applied to channel {}", entry.name, ch.label()),
                    );
                }
            }
            Command::SaveUserPreset { channel, name, author } => {
                let Some(engine) = self.engine() else {
                    self.notify(ToastKind::Error, "No device — nothing to save");
                    return;
                };
                let cfg = engine.config().await;
                let ch_cfg = match channel {
                    Channel::A => &cfg.channel_a,
                    Channel::B => &cfg.channel_b,
                };
                match preset_store::save_user_preset(ch_cfg, &name, &author) {
                    Ok(entry) => {
                        log::info!(
                            "[presets] Saved \"{}\" by \"{}\" from ch {} → presets/user/",
                            entry.name,
                            author,
                            channel.label()
                        );
                        self.notify(ToastKind::Success, format!("Saved preset “{}”", entry.name));
                        self.insert_preset(entry);
                    }
                    Err(e) => {
                        log::error!("[presets] Save failed: {e}");
                        self.notify(ToastKind::Error, format!("Save failed: {e}"));
                    }
                }
            }
            Command::DeleteUserPreset(i) => {
                let entry = self.shared.presets.read().ok().and_then(|p| p.entries.get(i).cloned());
                let Some(entry) = entry.filter(|e| e.user) else {
                    return;
                };
                match preset_store::delete_user_preset(&entry.id) {
                    Ok(()) => {
                        log::info!("[presets] Deleted \"{}\" from presets/user/", entry.name);
                        self.notify(ToastKind::Info, format!("Deleted “{}”", entry.name));
                        if let Ok(mut p) = self.shared.presets.write() {
                            p.entries.retain(|e| e.id != entry.id);
                        }
                    }
                    Err(e) => {
                        log::error!("[presets] Delete failed: {e}");
                        self.notify(ToastKind::Error, format!("Delete failed: {e}"));
                    }
                }
            }

            Command::ReloadZonePresets => self.reload_zone_presets(),
            Command::ApplyZonePreset(i) => {
                let entry = self
                    .shared
                    .zone_presets
                    .read()
                    .ok()
                    .and_then(|z| z.entries.get(i).cloned());
                let Some(entry) = entry else { return };
                let preset = entry.preset.clone();
                if self.mutate(|cfg| preset.apply_to(cfg)).await {
                    let (a, b) = entry.preset.counts();
                    log::info!("[zone-sets] Loaded \"{}\" — A: {a} zone(s), B: {b} zone(s)", entry.name());
                    self.notify(ToastKind::Success, format!("Loaded “{}” — A:{a}, B:{b}", entry.name()));
                }
            }
            Command::SaveZonePreset(name) => {
                let cfg = match self.engine() {
                    Some(e) => e.config().await,
                    None => {
                        self.notify(ToastKind::Error, "No device — nothing to save");
                        return;
                    }
                };
                match zone_presets::save_zone_preset(&name, &cfg) {
                    Ok(entry) => {
                        let (a, b) = entry.preset.counts();
                        log::info!("[zone-sets] Saved \"{}\" (A:{a}, B:{b}) → presets/zones/", entry.name());
                        self.notify(ToastKind::Success, format!("Saved zone set “{}”", entry.name()));
                        self.reload_zone_presets();
                    }
                    Err(e) => {
                        log::error!("[zone-sets] Save failed: {e}");
                        self.notify(ToastKind::Error, format!("Save failed: {e}"));
                    }
                }
            }
            Command::DeleteZonePreset(i) => {
                let entry = self
                    .shared
                    .zone_presets
                    .read()
                    .ok()
                    .and_then(|z| z.entries.get(i).cloned());
                let Some(entry) = entry else { return };
                match zone_presets::delete_zone_preset(&entry.id) {
                    Ok(()) => {
                        log::info!("[zone-sets] Deleted \"{}\" from presets/zones/", entry.name());
                        self.notify(ToastKind::Info, format!("Deleted “{}”", entry.name()));
                        self.reload_zone_presets();
                    }
                    Err(e) => {
                        log::error!("[zone-sets] Delete failed: {e}");
                        self.notify(ToastKind::Error, format!("Delete failed: {e}"));
                    }
                }
            }

            Command::SetAlarmConfig(cfg) => self.write_alarm(*cfg),
            Command::SetAlarmChannels(ch) => {
                let mut cfg = self.state.alarm.config();
                cfg.channels = ch;
                self.write_alarm(cfg);
                log::info!("[alarm] Channel: {}", ch.label());
            }
            Command::AlarmTest => self.state.alarm.test(),
            Command::AlarmStop => self.state.alarm.stop(),
            Command::AlarmSnooze => self.state.alarm.snooze(),

            Command::SetAutoSave(on) => {
                self.auto_save = on;
                self.state.graph.set_auto_save(on);
                match prefs::save_ui_prefs(on) {
                    Ok(()) => log::info!("[prefs] Auto-save {}", if on { "enabled" } else { "disabled" }),
                    Err(e) => log::error!("[prefs] Failed to save: {e}"),
                }
                if on {
                    self.persist_config().await;
                }
            }
            Command::SetSpoofGuard(on) => {
                shocking_vrc_core::cli::set_spoof_guard(on);
                if let Err(e) = prefs::update_ui_prefs(|p| p.spoof_guard = on) {
                    log::error!("[prefs] Failed to save: {e}");
                }
                log::info!("[prefs] Spoofed-contact guard {}", if on { "enabled" } else { "disabled" });
            }
            Command::SetAlarmTabVisible(on) => {
                if let Err(e) = prefs::save_alarm_tab_pref(on) {
                    log::error!("[prefs] Failed to save: {e}");
                }
                if on {
                    log::info!("[prefs] Alarm section shown");
                } else {
                    self.state.alarm.stop();
                    let mut cfg = self.state.alarm.config();
                    if cfg.enabled {
                        cfg.enabled = false;
                        self.write_alarm(cfg);
                    }
                    log::info!("[prefs] Alarm section hidden — alarm disarmed");
                }
            }

            Command::SetMode(mode) => {
                if mode != EngineMode::Graph {
                    self.state.scanner.release_outputs(OutputSource::Local);
                }
                let engines = self.state.engines();
                self.state.graph.set_mode(mode, &engines).await;
                if let Err(e) = prefs::update_ui_prefs(|p| p.mode = mode) {
                    log::error!("[prefs] Failed to save: {e}");
                }
                log::info!("[mode] Switched to {} mode — outputs zeroed, ramping in", mode.label());
                self.notify(ToastKind::Success, format!("{} mode — outputs ramp back in", mode.label()));
            }
            Command::SetGraph(graph) => {
                self.state.graph.set_graph(*graph);
            }
            Command::SetRemoteEnabled(on) => {
                if on {
                    self.state.remote.enable(&self.state);
                    let link = self.state.remote.take_pending_link();
                    self.remote_ui(|r| r.pending_link = r.pending_link.take().or(link));
                    self.publish_remote_graph_doc(true);
                } else {
                    self.state.remote.disable(&self.state);
                }
                self.publish_graph_doc(true);
                self.reload_graph_presets();
                if let Err(e) = prefs::update_ui_prefs(|p| p.remote_enabled = on) {
                    log::error!("[prefs] Failed to save: {e}");
                }
            }
            Command::SetRemoteSettings(s) => self.state.remote.set_settings(*s),
            Command::SetRemoteGraph(graph) => {
                self.state.remote.set_graph(*graph);
            }
            Command::SaveRemoteGraph => match self.state.remote.save_now() {
                Ok(()) => self.notify(ToastKind::Success, format!("Saved {}", remote_rt::REMOTE_GRAPH_FILE)),
                Err(e) => self.notify(ToastKind::Error, format!("Save failed: {e}")),
            },
            Command::ReloadRemoteGraph => {
                self.state.remote.load_graph_from_disk();
                self.publish_remote_graph_doc(true);
                self.notify(ToastKind::Success, "Remote graph reloaded from disk");
            }
            Command::RemoteCreateInvite {
                role,
                lifetime,
                passphrase,
                label,
                trusted,
            } => {
                if let Some(svc) = self.remote_service() {
                    let req = InviteRequest {
                        role,
                        lifetime,
                        passphrase: Some(passphrase).filter(|p| !p.trim().is_empty()),
                        label,
                        trusted,
                    };
                    match svc.create_invite(req) {
                        Ok(created) => {
                            self.remote_ui(|r| r.link = Some(created.link));
                            self.notify(ToastKind::Success, "Invite link created");
                        }
                        Err(e) => self.notify(ToastKind::Error, e),
                    }
                }
            }
            Command::RemoteCreateWebCode { lifetime, trusted } => {
                if let Some(svc) = self.remote_service() {
                    match svc.create_web_code(lifetime, trusted).await {
                        Ok(code) => self.remote_ui(|r| r.code = Some(code)),
                        Err(e) => self.notify(ToastKind::Error, e),
                    }
                }
            }
            Command::RemoteRevokeInvite(id) => {
                if let Some(svc) = self.remote_service() {
                    svc.revoke_invite(&id);
                }
            }
            Command::RemoteRevokePartner(pk) => {
                if let Some(svc) = self.remote_service() {
                    svc.revoke_partner(&pk);
                }
            }
            Command::RemoteAutoAccept(pk, on) => {
                if let Some(svc) = self.remote_service() {
                    svc.set_auto_accept(&pk, on);
                }
            }
            Command::RemoteConnectLink { link, passphrase } => {
                if let Some(svc) = self.remote_service() {
                    let pass = Some(passphrase.trim().to_string()).filter(|p| !p.is_empty());
                    match svc.connect_link(&link, pass) {
                        Ok(()) => self.remote_ui(|r| r.pending_link = None),
                        Err(e) => self.notify(ToastKind::Error, e),
                    }
                }
            }
            Command::RemoteConnectPartner(pk) => {
                if let Some(svc) = self.remote_service()
                    && let Err(e) = svc.connect_partner(&pk)
                {
                    self.notify(ToastKind::Error, e);
                }
            }
            Command::RemoteConsent(answer) => {
                if let Some(svc) = self.state.remote.service() {
                    svc.answer_consent(answer);
                }
            }
            Command::RemoteStop => self.state.remote.stop_all(&self.state, "Stop remote button"),
            Command::RemoteStopSession(id) => {
                if let Some(svc) = self.state.remote.service() {
                    svc.stop_session(id, "stopped");
                }
            }
            Command::RemoteFeedback(kind) => {
                if let Some(svc) = self.state.remote.service() {
                    svc.send_feedback(kind);
                }
            }
            Command::RemoteExportLog => {
                if let Some(svc) = self.remote_service() {
                    match std::fs::write(remote_rt::REMOTE_LOG_FILE, svc.export_log()) {
                        Ok(()) => self.notify(ToastKind::Success, format!("Saved {}", remote_rt::REMOTE_LOG_FILE)),
                        Err(e) => self.notify(ToastKind::Error, format!("Export failed: {e}")),
                    }
                }
            }
            Command::RemoteRegisterScheme => {
                let mut s = self.state.remote.settings();
                s.scheme_asked = true;
                self.state.remote.set_settings(s);
                match remote_rt::register_url_scheme() {
                    Ok(()) => self.notify(ToastKind::Success, "shockingvrc:// links now open this app"),
                    Err(e) => self.notify(ToastKind::Error, e),
                }
            }
            Command::RemoteDismissResult => self.remote_ui(|r| {
                r.link = None;
                r.code = None;
            }),
            Command::GraphPanic(on) => {
                self.state.graph.set_ui_panic(on);
                if on {
                    self.state.scanner.release_outputs(OutputSource::Local);
                    self.state.scanner.release_outputs(OutputSource::Remote);
                }
            }
            Command::SetGraphCaps(caps) => {
                let caps = caps.map(|c| c.min(200));
                self.state.graph.set_caps(caps, &self.state.engines());
                if let Err(e) = prefs::update_ui_prefs(|p| p.graph_power_cap = caps) {
                    log::error!("[prefs] Failed to save: {e}");
                }
            }
            Command::SaveGraph => match self.state.graph.save_now() {
                Ok(()) => {
                    log::info!("[graph] Saved {}", graph_store::GRAPH_FILE);
                    self.notify(ToastKind::Success, format!("Saved {}", graph_store::GRAPH_FILE));
                }
                Err(e) => {
                    log::error!("[graph] Save failed: {e}");
                    self.notify(ToastKind::Error, format!("Save failed: {e}"));
                }
            },
            Command::ReloadGraph => {
                let path = std::path::Path::new(graph_store::GRAPH_FILE);
                match graph_store::load_graph_from(path) {
                    Ok(g) => {
                        self.state.graph.set_graph(g);
                        self.publish_graph_doc(true);
                        log::info!("[graph] Reloaded {}", graph_store::GRAPH_FILE);
                        self.notify(ToastKind::Success, "Graph reloaded from disk");
                    }
                    Err(e) => self.notify(ToastKind::Error, format!("Reload failed: {e}")),
                }
            }
            Command::ExportGraph(name) => {
                let (graph, _) = self.state.graph.graph();
                match graph_store::export_graph(&name, &graph) {
                    Ok(path) => {
                        log::info!("[graph] Exported to {}", path.display());
                        self.notify(ToastKind::Success, format!("Exported to {}", path.display()));
                    }
                    Err(e) => self.notify(ToastKind::Error, format!("Export failed: {e}")),
                }
            }
            Command::ImportGraph(path) => match graph_store::load_graph_from(&path) {
                Ok(mut g) => {
                    g.mute_chatboxes();
                    self.state.graph.set_graph(g);
                    self.publish_graph_doc(true);
                    log::info!("[graph] Imported {}", path.display());
                    self.notify(ToastKind::Success, format!("Imported {}", path.display()));
                }
                Err(e) => self.notify(ToastKind::Error, format!("Import failed: {e}")),
            },
            Command::RefreshGraphPresets => self.reload_graph_presets(),
            Command::SaveGraphPreset(preset) => match graph_presets::save_user_graph_preset(&preset) {
                Ok(entry) => {
                    log::info!(
                        "[graph-presets] Saved \"{}\" ({} node(s)) → graph-presets/user/",
                        entry.name(),
                        entry.preset.node_count()
                    );
                    self.notify(ToastKind::Success, format!("Saved preset “{}”", entry.name()));
                    self.reload_graph_presets();
                }
                Err(e) => self.notify(ToastKind::Error, format!("Save failed: {e}")),
            },
            Command::DeleteGraphPreset(id) => match graph_presets::delete_user_graph_preset(&id) {
                Ok(()) => {
                    log::info!("[graph-presets] Deleted {id}");
                    self.notify(ToastKind::Info, "Preset deleted");
                    self.reload_graph_presets();
                }
                Err(e) => self.notify(ToastKind::Error, format!("Delete failed: {e}")),
            },
            Command::RenameGraphPreset(id, name) => match graph_presets::rename_user_graph_preset(&id, &name) {
                Ok(entry) => {
                    self.notify(ToastKind::Success, format!("Renamed to “{}”", entry.name()));
                    self.reload_graph_presets();
                }
                Err(e) => self.notify(ToastKind::Error, format!("Rename failed: {e}")),
            },
            Command::ImportGraphPreset(path) => match graph_presets::import_graph_preset(&path) {
                Ok(entry) => {
                    self.notify(ToastKind::Success, format!("Imported “{}”", entry.name()));
                    self.reload_graph_presets();
                }
                Err(e) => self.notify(ToastKind::Error, format!("Import failed: {e}")),
            },
            Command::ExportGraphPreset(id) => {
                let Some(entry) = self.graph_preset(&id) else { return };
                match graph_presets::export_graph_preset(&entry) {
                    Ok(path) => self.notify(ToastKind::Success, format!("Exported to {}", path.display())),
                    Err(e) => self.notify(ToastKind::Error, format!("Export failed: {e}")),
                }
            }
            Command::RefreshAvatarSchema => {
                self.state.scanner.refresh_schema();
            }

            Command::CheckUpdate => self.start_update_check(),
            Command::StartUpdateDownload => self.start_update_download(),
            Command::SkipUpdateVersion => {
                let tag = self
                    .shared
                    .update
                    .read()
                    .ok()
                    .and_then(|u| u.available.as_ref().map(|r| r.tag.clone()));
                if let Some(tag) = tag {
                    if let Err(e) = prefs::update_ui_prefs(|p| p.skipped_update_version = Some(tag.clone())) {
                        log::warn!("[update] failed to save skip preference: {e}");
                    }
                    log::info!("[update] Skipped version {tag}");
                }
                self.dismiss_update();
            }
            Command::DismissUpdate => self.dismiss_update(),
        }

        self.dirty |= persists;
    }

    async fn flush_persist(&mut self) {
        if std::mem::take(&mut self.dirty) {
            self.persist_config().await;
        }
    }

    fn write_alarm(&self, mut cfg: AlarmConfig) {
        cfg.sanitise();
        self.state.alarm.set_config(cfg.clone());
        if let Err(e) = shocking_vrc_app::alarm_store::save_alarm(&cfg) {
            log::error!("[alarm] Failed to save {}: {e}", shocking_vrc_app::alarm_store::ALARM_FILE);
        }
    }

    async fn persist_config(&mut self) {
        if !self.auto_save {
            return;
        }
        let Some(mac) = self.active_mac() else { return };
        let Some(engine) = self.engine() else { return };
        let cfg = engine.config().await;
        match device_config::save_device_config(&mac, &cfg) {
            Ok(()) => log::debug!("[config] Auto-saved device config for {mac}"),
            Err(e) => log::error!("[config] Auto-save failed: {e}"),
        }
    }

    fn insert_preset(&self, entry: PresetEntry) {
        if let Ok(mut p) = self.shared.presets.write() {
            match p.entries.iter().position(|e| e.id == entry.id) {
                Some(i) => p.entries[i] = entry,
                None => p.entries.push(entry),
            }
            preset_store::sort_preset_entries(&mut p.entries);
        }
    }

    fn reload_zone_presets(&self) {
        let entries = zone_presets::load_zone_presets();
        if let Ok(mut z) = self.shared.zone_presets.write() {
            z.entries = entries;
        }
    }

    fn start_preset_refresh(&self) {
        {
            let Ok(mut p) = self.shared.presets.write() else {
                return;
            };
            if p.loading {
                return;
            }
            p.loading = true;
            p.error = None;
        }
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            let result = preset_store::load_catalog().await;
            if let Ok(mut p) = shared.presets.write() {
                p.loading = false;
                match result {
                    Ok(r) => {
                        log::info!("[presets] Loaded {} preset(s)", r.entries.len());
                        p.entries = r.entries;
                        p.source = r.source;
                        p.error = None;
                    }
                    Err(e) => {
                        log::warn!("[presets] {e}");
                        p.error = Some(e);
                    }
                }
                shared.bump_aux();
            }
        });
    }

    fn start_update_check(&self) {
        {
            let Ok(mut u) = self.shared.update.write() else {
                return;
            };
            if u.checking || u.available.is_some() {
                return;
            }
            u.checking = true;
        }
        let shared = Arc::clone(&self.shared);
        let skipped = prefs::load_ui_prefs().skipped_update_version;
        tokio::spawn(async move {
            let result = shocking_vrc_core::update::check_for_update().await;
            if let Ok(mut u) = shared.update.write() {
                u.checking = false;
                match result {
                    Ok(Some(release)) => {
                        if skipped.as_deref() == Some(release.tag.as_str()) {
                            log::debug!("[update] {} was skipped by the user", release.tag);
                        } else {
                            log::info!("[update] New version available");
                            u.available = Some(release);
                            u.dismissed = false;
                        }
                    }
                    Ok(None) => log::debug!("[update] up to date"),
                    Err(e) => log::debug!("[update] check failed: {e}"),
                }
                shared.bump_aux();
            }
        });
    }

    fn start_update_download(&self) {
        let release = {
            let Ok(mut u) = self.shared.update.write() else {
                return;
            };
            if u.downloading {
                return;
            }
            let Some(release) = u.available.clone() else {
                return;
            };
            u.downloading = true;
            u.error = None;
            u.last_progress_at = Some(Instant::now());
            u.progress = Some(DownloadProgress {
                downloaded: 0,
                total: (release.asset_size > 0).then_some(release.asset_size),
            });
            release
        };
        log::info!("[update] Downloading {}…", release.tag);

        let shared = Arc::clone(&self.shared);
        let progress_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let result = shocking_vrc_core::update::download_release(&release, move |p| {
                if let Ok(mut u) = progress_shared.update.write() {
                    u.progress = Some(p);
                    u.last_progress_at = Some(Instant::now());
                    progress_shared.bump_aux();
                }
            })
            .await;

            if let Ok(mut u) = shared.update.write() {
                u.downloading = false;
                match result {
                    Ok(path) => {
                        log::info!("[update] Download complete — shutting down to install");
                        let args: Vec<String> = std::env::args().skip(1).collect();
                        stage_update(path.clone(), args.clone());
                        u.pending = Some((path, args));
                    }
                    Err(e) => {
                        log::warn!("[update] {e}");
                        u.error = Some(e);
                        u.progress = None;
                    }
                }
                shared.bump_aux();
            }
        });
    }

    fn check_download_stall(&self) -> bool {
        let Ok(mut u) = self.shared.update.write() else {
            return false;
        };
        if !u.downloading || u.error.is_some() {
            return false;
        }
        let Some(last) = u.last_progress_at else {
            return false;
        };
        if last.elapsed() < Duration::from_secs(20) {
            return false;
        }
        let at_start = u.progress.as_ref().is_none_or(|p| p.downloaded == 0);
        u.error = Some(
            if at_start {
                "Download did not start — check your internet connection"
            } else {
                "Download stalled — connection may have been lost"
            }
            .to_string(),
        );
        u.downloading = false;
        u.progress = None;
        log::warn!("[update] {}", u.error.as_deref().unwrap_or_default());
        self.shared.bump_aux();
        true
    }

    fn dismiss_update(&self) {
        if let Ok(mut u) = self.shared.update.write() {
            u.dismissed = true;
            u.error = None;
            u.progress = None;
        }
    }
}

fn remote_graph_status(snap: &Snapshot) -> GraphStatus {
    let r = &snap.remote;
    let caps = r
        .service
        .controlling()
        .and_then(|s| s.partner_policy.as_ref())
        .map(|p| {
            p.slots
                .first()
                .map(|slot| p.slot_channels(slot.slot))
                .unwrap_or(p.channels)
                .map(|c| if c.allowed { c.cap } else { 0 })
        })
        .unwrap_or([0; 2]);
    GraphStatus {
        mode: EngineMode::Graph,
        tick: r.probe.tick,
        probe: Arc::clone(&r.probe),
        issues: r.issues.clone(),
        valid: r.valid,
        outputs: Vec::new(),
        osc_statuses: r.osc_statuses.clone(),
        panic: false,
        ui_panic: false,
        caps,
        seen_params: Arc::clone(&snap.graph.seen_params),
        doc_rev: r.doc_rev,
        notes: Vec::new(),
    }
}

pub fn preview_preset(name: &str, author: &str, ch: &ChannelConfig) -> ChannelPreset {
    ChannelPreset::from_channel(name, author, ch)
}

static PENDING_UPDATE: RwLock<Option<(std::path::PathBuf, Vec<String>)>> = RwLock::new(None);

fn stage_update(path: std::path::PathBuf, args: Vec<String>) {
    if let Ok(mut slot) = PENDING_UPDATE.write() {
        *slot = Some((path, args));
    }
}

pub fn pending_update() -> Option<(std::path::PathBuf, Vec<String>)> {
    PENDING_UPDATE.write().ok().and_then(|mut s| s.take())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shocking_vrc_app::app_state::DeviceSlot;
    use shocking_vrc_core::modulation::config::ModulationFunction;
    use shocking_vrc_core::{AlarmController, AvatarScanner, CliEngine, OldZoneType};
    use std::sync::atomic::AtomicBool;

    async fn worker() -> Worker {
        let scanner = AvatarScanner::new(Some(0));
        let alarm = AlarmController::new(AlarmConfig::default());
        let engine = CliEngine::new(CliConfig::default(), alarm.clone());
        let stop_handle = engine.start(&scanner).await;

        let state = Arc::new(AppState {
            scanner: scanner.clone(),
            monitor_enabled: Arc::new(AtomicBool::new(true)),
            default_config: CliConfig::default(),
            device_slots: Arc::new(RwLock::new(vec![DeviceSlot {
                mac: "AA:BB:CC:DD:EE:FF".into(),
                name: "Test Coyote".into(),
                engine,
                stop_handle,
                battery: Some(80),
                connected: true,
                reconnecting: false,
            }])),
            alarm,
            graph: Default::default(),
            remote: Default::default(),
        });

        Worker {
            state,
            shared: Arc::new(Shared::new()),
            active_device: 0,
            auto_save: false,
            dirty: false,
            repaint: Box::new(|| {}),
            last_sig: None,
            last_aux_rev: 0,
            last_telemetry_repaint: Instant::now(),
        }
    }

    async fn config_of(w: &Worker) -> CliConfig {
        w.engine().expect("engine").config().await
    }

    fn pen(name: &str) -> ZoneId {
        ZoneId::new(OldZoneType::Pen, name)
    }

    #[tokio::test]
    async fn zone_commands_map_and_calibrate() {
        let mut w = worker().await;

        w.apply(Command::AddZone(Channel::A, pen("Cock"))).await;
        assert_eq!(config_of(&w).await.channel_a.zones.len(), 1);

        w.apply(Command::AddZone(Channel::A, pen("Cock"))).await;
        assert_eq!(config_of(&w).await.channel_a.zones.len(), 1);

        w.apply(Command::SetZoneMode(Channel::A, 0, ContactMode::Recoil)).await;
        w.apply(Command::SetZoneScale(Channel::A, 0, 60)).await;
        w.apply(Command::SetZoneThresholdMin(Channel::A, 0, 30)).await;
        w.apply(Command::SetZoneThresholdMax(Channel::A, 0, 80)).await;

        let e = config_of(&w).await.channel_a.zones[0].clone();
        assert_eq!(e.mode, ContactMode::Recoil);
        assert_eq!(e.scale, 60);
        assert_eq!((e.min_threshold, e.max_threshold), (30, 80));

        w.apply(Command::RemoveZone(Channel::A, 0)).await;
        assert!(config_of(&w).await.channel_a.zones.is_empty());
    }

    #[tokio::test]
    async fn thresholds_cannot_cross_each_other() {
        let mut w = worker().await;
        w.apply(Command::AddZone(Channel::B, pen("Z"))).await;

        w.apply(Command::SetZoneThresholdMax(Channel::B, 0, 40)).await;
        w.apply(Command::SetZoneThresholdMin(Channel::B, 0, 90)).await;
        let e = config_of(&w).await.channel_b.zones[0].clone();
        assert!(
            e.min_threshold <= e.max_threshold,
            "min {} rose past max {}",
            e.min_threshold,
            e.max_threshold
        );
    }

    #[tokio::test]
    async fn waveform_and_limits_clamp_to_hardware_range() {
        let mut w = worker().await;

        w.apply(Command::SetFrequency(Channel::A, 0, 5)).await;
        w.apply(Command::SetFrequency(Channel::A, 1, 250)).await;
        w.apply(Command::SetIntensity(Channel::A, 0, 200)).await;
        let a = config_of(&w).await.channel_a;
        assert_eq!(a.frequency[0], 10, "frequency floors at the hardware minimum");
        assert_eq!(a.frequency[1], 250);
        assert_eq!(a.intensity[0], 100, "intensity is a percentage");

        w.apply(Command::SetLimitMax(Channel::A, 45)).await;
        w.apply(Command::SetLimitMin(Channel::A, 10)).await;
        let lim = config_of(&w).await.channel_a.limits;
        assert_eq!((lim.min, lim.max), (10, 45));
    }

    #[tokio::test]
    async fn aggregation_round_trips() {
        let mut w = worker().await;
        for mode in [AggregationMode::Sum, AggregationMode::Average, AggregationMode::Max] {
            w.apply(Command::SetAggregation(Channel::B, mode)).await;
            assert_eq!(config_of(&w).await.channel_b.aggregation, mode);
        }
    }

    #[tokio::test]
    async fn modulation_slots_apply_and_clear_independently() {
        let mut w = worker().await;
        let mut cfg = ModulationConfig {
            function: ModulationFunction::Triangle,
            ..ModulationConfig::default()
        };
        cfg.sanitise(false);

        w.apply(Command::ApplyModulation(Channel::A, ModKind::Freq, 2, Box::new(cfg.clone())))
            .await;
        let a = config_of(&w).await.channel_a;
        assert!(a.freq_modulation[2].is_some(), "the chosen slot is filled");
        assert!(a.freq_modulation[0].is_none(), "its neighbours are not");
        assert!(a.intensity_modulation[2].is_none(), "nor is the other kind");

        w.apply(Command::ApplyModulation(Channel::A, ModKind::Intensity, 2, Box::new(cfg)))
            .await;
        assert!(config_of(&w).await.channel_a.intensity_modulation[2].is_some());

        w.apply(Command::ClearModulation(Channel::A, ModKind::Freq, 2)).await;
        let a = config_of(&w).await.channel_a;
        assert!(a.freq_modulation[2].is_none(), "cleared");
        assert!(a.intensity_modulation[2].is_some(), "clearing one kind leaves the other alone");

        w.apply(Command::ClearChannelModulation(Channel::A)).await;
        let a = config_of(&w).await.channel_a;
        assert!(a.freq_modulation.iter().all(|s| s.is_none()));
        assert!(a.intensity_modulation.iter().all(|s| s.is_none()));
    }

    #[tokio::test]
    async fn intensity_modulation_is_sanitised_into_percentage_bounds() {
        let mut w = worker().await;
        let cfg = ModulationConfig {
            clamp_min: -50.0,
            clamp_max: 900.0,
            ..ModulationConfig::default()
        };
        w.apply(Command::ApplyModulation(Channel::A, ModKind::Intensity, 0, Box::new(cfg)))
            .await;
        let slot = config_of(&w).await.channel_a.intensity_modulation[0]
            .clone()
            .expect("slot");
        assert_eq!((slot.clamp_min, slot.clamp_max), (0.0, 100.0));
    }

    #[tokio::test]
    async fn tuning_commands_reach_the_engine_and_reset() {
        let mut w = worker().await;

        let ukf = UkfConfig {
            q: 0.05,
            r: 0.2,
            alpha: 0.5,
            beta: 1.0,
            kappa: -1.0,
        };
        w.apply(Command::SetUkf(ukf)).await;
        assert_eq!(config_of(&w).await.ukf, ukf);
        w.apply(Command::ResetUkf).await;
        assert_eq!(config_of(&w).await.ukf, UkfConfig::default());

        let norms = MotionNorms {
            speed: 9.0,
            acc: 44.0,
            recoil: 150.0,
        };
        w.apply(Command::SetNorms(norms)).await;
        assert_eq!(config_of(&w).await.norms, norms);
        w.apply(Command::ResetNorms).await;
        assert_eq!(config_of(&w).await.norms, MotionNorms::default());
    }

    #[tokio::test]
    async fn a_preset_rewrites_the_waveform_but_never_the_limits_or_zones() {
        let mut w = worker().await;
        w.apply(Command::AddZone(Channel::A, pen("Keep"))).await;
        w.apply(Command::SetLimitMax(Channel::A, 25)).await;
        w.apply(Command::SetAggregation(Channel::A, AggregationMode::Sum)).await;

        if let Ok(mut p) = w.shared.presets.write() {
            p.entries = vec![PresetEntry {
                id: "t".into(),
                name: "Test".into(),
                description: String::new(),
                preset: ChannelPreset {
                    name: "Test".into(),
                    description: String::new(),
                    author: String::new(),
                    frequency: [180, 50, 160, 70],
                    intensity: [75, 85, 80, 70],
                    freq_modulation: Default::default(),
                    intensity_modulation: Default::default(),
                },
                user: false,
            }];
        }

        w.apply(Command::ApplyPreset(Channel::A, 0)).await;
        let a = config_of(&w).await.channel_a;
        assert_eq!(a.frequency, [180, 50, 160, 70], "the waveform is replaced");
        assert_eq!(a.intensity, [75, 85, 80, 70]);
        assert_eq!(a.limits.max, 25, "the power ceiling is untouched");
        assert_eq!(a.aggregation, AggregationMode::Sum, "so is the zone mix");
        assert_eq!(a.zones.len(), 1, "and so are the mapped zones");
    }

    #[tokio::test]
    async fn a_zone_set_replaces_zones_but_keeps_the_waveform() {
        let mut w = worker().await;
        w.apply(Command::SetFrequency(Channel::A, 0, 123)).await;
        w.apply(Command::SetLimitMax(Channel::A, 33)).await;
        w.apply(Command::AddZone(Channel::A, pen("Old"))).await;

        let mut source = CliConfig::default();
        source.channel_a.zones = vec![ZoneEntry::with_default_mode(pen("New"))];
        source.channel_b.zones = vec![ZoneEntry::with_default_mode(pen("BSide"))];
        if let Ok(mut z) = w.shared.zone_presets.write() {
            z.entries = vec![ZonePresetEntry {
                id: "s".into(),
                preset: shocking_vrc_core::presets::ZonePreset::from_config("S", &source),
            }];
        }

        w.apply(Command::ApplyZonePreset(0)).await;
        let cfg = config_of(&w).await;
        assert_eq!(cfg.channel_a.zones[0].id.name, "New");
        assert_eq!(cfg.channel_b.zones[0].id.name, "BSide");
        assert_eq!(cfg.channel_a.frequency[0], 123, "the waveform survives");
        assert_eq!(cfg.channel_a.limits.max, 33, "so does the ceiling");
    }

    #[tokio::test]
    async fn add_all_avatar_zones_is_a_no_op_with_no_avatar() {
        let mut w = worker().await;
        w.apply(Command::AddAllAvatarZones(Channel::A)).await;
        assert!(config_of(&w).await.channel_a.zones.is_empty());
    }

    #[tokio::test]
    async fn alarm_config_is_sanitised_on_the_way_in() {
        let mut w = worker().await;
        let cfg = AlarmConfig {
            enabled: true,
            hour: 99,
            minute: 99,
            start_strength: 90,
            peak_strength: 10,
            repeats: 0,
            ..AlarmConfig::default()
        };
        w.apply(Command::SetAlarmConfig(Box::new(cfg))).await;

        let stored = w.state.alarm.config();
        assert_eq!(stored.hour, 23, "the hour is clamped to a real time");
        assert_eq!(stored.minute, 59);
        assert!(
            stored.peak_strength >= stored.start_strength,
            "peak must not sit below the start"
        );
        assert!(stored.repeats >= 1, "an alarm rings at least once");
    }

    #[tokio::test]
    async fn switching_to_a_device_that_does_not_exist_is_ignored() {
        let mut w = worker().await;
        w.apply(Command::SwitchDevice(7)).await;
        assert_eq!(w.active_device, 0, "the selection stays on a real device");
    }

    #[tokio::test]
    async fn commands_that_change_the_config_are_the_ones_that_persist() {
        assert!(Command::SetFrequency(Channel::A, 0, 100).persists());
        assert!(Command::ApplyPreset(Channel::A, 0).persists());
        assert!(Command::ApplyZonePreset(0).persists());
        assert!(Command::ResetUkf.persists());

        assert!(!Command::SwitchDevice(1).persists());
        assert!(!Command::RefreshPresets.persists());
        assert!(!Command::AlarmTest.persists());
        assert!(!Command::SaveConfig.persists(), "an explicit save is not an auto-save");
    }

    #[tokio::test]
    async fn a_detached_bridge_accepts_commands_without_a_worker() {
        let (bridge, mut rx) = Bridge::detached();
        bridge.send(Command::AlarmTest);
        assert!(matches!(rx.try_recv(), Ok(Command::AlarmTest)));
    }
}
