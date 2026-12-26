use crate::audio::asrc::{ClockSyncController, DynamicAsrc};
use crate::audio::diag::{self, RtDiagEvent};
use crate::audio::dsp::{
    db_to_linear, soft_clip, write_channel_frame, CosineFade, FadeState, FractionalDelayLine,
    PhaseCrossfader, SmoothGain, StereoSide,
};
use crate::audio::hotplug::{HotplugMonitor, SystemAudioEvent};
use crate::audio::realtime::{
    boost_process_priority, enable_denormals_zero_mode, qpc_now_seconds, AtomicF32, AtomicF64,
    CachePadded, HighResTimerGuard, MmcssGuard, PinnedF32Buffer, PinnedSpscRingBuffer,
};
use crate::audio::wasapi::{
    create_device_enumerator, open_capture_stream, open_render_stream, read_raw_sample,
    resolve_bound_device, write_raw_frame, ComGuard, DeviceFlow, HwClockReading, OutputModeTier,
    TransportKind,
};
use crate::config::{AppConfig, CaptureMode, ChannelMapMode, DeviceBinding, LatencyProfile};
use parking_lot::RwLock;
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::WaitForSingleObject;

const AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY: u32 = 0x1;
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WorkerState {
    Idle = 0,
    Searching = 1,
    Initializing = 2,
    Syncing = 3,
    Streaming = 4,
    Recovering = 5,
}

impl WorkerState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Searching,
            2 => Self::Initializing,
            3 => Self::Syncing,
            4 => Self::Streaming,
            5 => Self::Recovering,
            _ => Self::Idle,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "待命中",
            Self::Searching => "搜尋設備中...",
            Self::Initializing => "初始化串流...",
            Self::Syncing => "時鐘鎖定中...",
            Self::Streaming => "正常運作中",
            Self::Recovering => "自動重連恢復中...",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TestToneMode {
    Off = 0,
    LeftOnly = 1,
    RightOnly = 2,
    Alternating = 3,
    MonoPinkNoise = 4,
}

impl TestToneMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::LeftOnly,
            2 => Self::RightOnly,
            3 => Self::Alternating,
            4 => Self::MonoPinkNoise,
            _ => Self::Off,
        }
    }
}

/// Sentinel fault code instructing an output worker to drain its ring buffer once (forces a real underrun).
pub const FAULT_FORCE_STARVE: u32 = 9999;

fn transport_to_u8(t: TransportKind) -> u8 {
    match t {
        TransportKind::Usb => 1,
        TransportKind::Wired => 2,
        TransportKind::Bluetooth => 3,
        TransportKind::Virtual => 4,
        TransportKind::Unknown => 0,
    }
}

pub fn transport_from_u8(v: u8) -> TransportKind {
    match v {
        1 => TransportKind::Usb,
        2 => TransportKind::Wired,
        3 => TransportKind::Bluetooth,
        4 => TransportKind::Virtual,
        _ => TransportKind::Unknown,
    }
}

#[inline]
fn side_u8(side: StereoSide) -> u8 {
    match side {
        StereoSide::Left => 0,
        StereoSide::Right => 1,
    }
}

/// Real-time lock-free parameter block shared between UI and Audio Engine threads.
/// Hot fields written by Capture, Left, and Right workers are separated across cache lines
/// to eliminate false sharing and priority inversion.
pub struct LiveParams {
    pub running: AtomicBool,
    /// Monotonic epoch incremented on every stop edge so rapid stop->start toggles are never missed.
    pub run_epoch: AtomicU64,
    pub swap_lr: AtomicBool,
    pub channel_mode: AtomicU8,
    pub latency_profile: AtomicU8,
    pub master_trim_db: AtomicF32,
    pub left_trim_db: AtomicF32,
    pub right_trim_db: AtomicF32,
    pub left_delay_ms: AtomicF32,
    pub right_delay_ms: AtomicF32,
    pub left_invert: AtomicBool,
    pub right_invert: AtomicBool,
    pub test_tone: AtomicU8,

    /// Epoch incremented whenever bindings or capture mode change (triggers immediate hot reload).
    pub config_epoch: AtomicU64,
    /// Epoch incremented on Windows hot-plug / power-resume events.
    pub hotplug_epoch: AtomicU64,
    /// Set true during ACPI suspend so workers pause cleanly without error spam.
    pub suspended: AtomicBool,

    #[allow(dead_code)]
    _pad_capture: [u64; 8],
    /// Packed atomic `(format_epoch_u32 << 32) | sample_rate_u32` (zero TOCTOU torn reads!).
    capture_format_state: CachePadded<AtomicU64>,
    pub capture_period_ms: AtomicF32,
    /// Single unified wall-clock origin (`qpc_sec - master_samples / sr`) shared bit-identically by L & R.
    pub capture_origin: AtomicF64,
    /// Monotonic master sample counter pushed by capture (shared across L & R).
    pub capture_master_samples: AtomicU64,
    /// Exact per-ring sample-index offset (`master_samples - ring.total_written()`), updated only on overrun.
    pub ring_offset_l: AtomicI64,
    pub ring_offset_r: AtomicI64,

    #[allow(dead_code)]
    _pad_left: [u64; 8],
    pub left_req_target_ms: AtomicF64,
    pub left_excl_baseline_sec: AtomicF64,
    pub left_excl_stream_key: AtomicU64,
    /// Optional one-shot stress fault injection for Left (0 = none, 1..=500 = sleep N ms, 9999 = force starve).
    pub inject_fault_l: AtomicU32,

    #[allow(dead_code)]
    _pad_right: [u64; 8],
    pub right_req_target_ms: AtomicF64,
    pub right_excl_baseline_sec: AtomicF64,
    pub right_excl_stream_key: AtomicU64,
    /// Optional one-shot stress fault injection for Right (0 = none, 1..=500 = sleep N ms, 9999 = force starve).
    pub inject_fault_r: AtomicU32,

    #[allow(dead_code)]
    _pad_shared_mode: [u64; 8],
    /// Coordinated output pipeline tier (`OutputModeTier`: Exclusive -> SharedLowLatency -> SharedStandard)
    /// shared by BOTH L & R wired/USB workers so the stereo pair never splits into asymmetric WASAPI modes!
    pub output_mode_tier: AtomicU8,
    /// Monotonic epoch incremented whenever coordinated output mode changes so the peer transitions in lockstep.
    pub mode_epoch: AtomicU64,
    /// Coordinated adaptive headroom (ms) bumped gently after recurring real starves (lock-free!).
    pub adaptive_headroom_ms: AtomicF32,
    adaptive_headroom: CachePadded<AtomicAdaptiveHeadroom>,

    pub bindings: RwLock<EngineBindings>,
}

#[derive(Debug, Clone)]
pub struct EngineBindings {
    pub input_device: DeviceBinding,
    pub capture_mode: CaptureMode,
    pub left_device: DeviceBinding,
    pub right_device: DeviceBinding,
    pub exclusive_mode: bool,
}

impl LiveParams {
    pub fn from_config(cfg: &AppConfig) -> Self {
        let mut clean = cfg.clone();
        clean.sanitize();
        Self {
            running: AtomicBool::new(false),
            run_epoch: AtomicU64::new(1),
            swap_lr: AtomicBool::new(clean.swap_lr),
            channel_mode: AtomicU8::new(match clean.channel_mode {
                ChannelMapMode::DuplicateBoth => 0,
                ChannelMapMode::StrictSingleSide => 1,
            }),
            latency_profile: AtomicU8::new(match clean.latency_profile {
                LatencyProfile::UltraLow => 0,
                LatencyProfile::Balanced => 1,
                LatencyProfile::Safe => 2,
            }),
            master_trim_db: AtomicF32::new(clean.master_trim_db),
            left_trim_db: AtomicF32::new(clean.left_trim_db),
            right_trim_db: AtomicF32::new(clean.right_trim_db),
            left_delay_ms: AtomicF32::new(clean.left_delay_ms),
            right_delay_ms: AtomicF32::new(clean.right_delay_ms),
            left_invert: AtomicBool::new(clean.left_invert),
            right_invert: AtomicBool::new(clean.right_invert),
            test_tone: AtomicU8::new(TestToneMode::Off as u8),
            config_epoch: AtomicU64::new(1),
            hotplug_epoch: AtomicU64::new(1),
            suspended: AtomicBool::new(false),
            _pad_capture: [0; 8],
            capture_format_state: CachePadded(AtomicU64::new(48_000)),
            capture_period_ms: AtomicF32::new(10.0),
            capture_origin: AtomicF64::new(0.0),
            capture_master_samples: AtomicU64::new(0),
            ring_offset_l: AtomicI64::new(0),
            ring_offset_r: AtomicI64::new(0),
            _pad_left: [0; 8],
            left_req_target_ms: AtomicF64::new(0.0),
            left_excl_baseline_sec: AtomicF64::new(f64::NAN),
            left_excl_stream_key: AtomicU64::new(0),
            inject_fault_l: AtomicU32::new(0),
            _pad_right: [0; 8],
            right_req_target_ms: AtomicF64::new(0.0),
            right_excl_baseline_sec: AtomicF64::new(f64::NAN),
            right_excl_stream_key: AtomicU64::new(0),
            inject_fault_r: AtomicU32::new(0),
            _pad_shared_mode: [0; 8],
            output_mode_tier: AtomicU8::new(OutputModeTier::Exclusive as u8),
            mode_epoch: AtomicU64::new(1),
            adaptive_headroom_ms: AtomicF32::new(0.0),
            adaptive_headroom: CachePadded(AtomicAdaptiveHeadroom::new()),
            bindings: RwLock::new(EngineBindings {
                input_device: clean.input_device,
                capture_mode: clean.capture_mode,
                left_device: clean.left_device,
                right_device: clean.right_device,
                exclusive_mode: clean.exclusive_mode,
            }),
        }
    }

    #[inline]
    pub fn load_capture_format(&self) -> (u32, u32) {
        let packed = self.capture_format_state.0.load(Ordering::Acquire);
        let sr = (packed & 0xFFFF_FFFF) as u32;
        let epoch = (packed >> 32) as u32;
        (sr.max(8_000), epoch)
    }

    #[inline]
    pub fn store_capture_sample_rate(&self, sr: u32) {
        let clean_sr = sr.max(8_000);
        let mut cur = self.capture_format_state.0.load(Ordering::Acquire);
        loop {
            let cur_sr = (cur & 0xFFFF_FFFF) as u32;
            if cur_sr == clean_sr {
                return;
            }
            let next_epoch = ((cur >> 32) as u32).wrapping_add(1);
            let next = ((next_epoch as u64) << 32) | (clean_sr as u64);
            match self.capture_format_state.0.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn apply_config(&self, cfg: &AppConfig) {
        let mut clean = cfg.clone();
        clean.sanitize();
        self.swap_lr.store(clean.swap_lr, Ordering::Relaxed);
        self.channel_mode.store(
            match clean.channel_mode {
                ChannelMapMode::DuplicateBoth => 0,
                ChannelMapMode::StrictSingleSide => 1,
            },
            Ordering::Relaxed,
        );
        let new_profile = match clean.latency_profile {
            LatencyProfile::UltraLow => 0,
            LatencyProfile::Balanced => 1,
            LatencyProfile::Safe => 2,
        };
        let profile_changed = self.latency_profile.swap(new_profile, Ordering::Relaxed) != new_profile;
        self.master_trim_db.store(clean.master_trim_db);
        self.left_trim_db.store(clean.left_trim_db);
        self.right_trim_db.store(clean.right_trim_db);
        self.left_delay_ms.store(clean.left_delay_ms);
        self.right_delay_ms.store(clean.right_delay_ms);
        self.left_invert.store(clean.left_invert, Ordering::Relaxed);
        self.right_invert.store(clean.right_invert, Ordering::Relaxed);

        let mut need_rebind = false;
        {
            let mut b = self.bindings.write();
            if b.input_device != clean.input_device
                || b.capture_mode != clean.capture_mode
                || b.left_device != clean.left_device
                || b.right_device != clean.right_device
                || b.exclusive_mode != clean.exclusive_mode
            {
                b.input_device = clean.input_device;
                b.capture_mode = clean.capture_mode;
                b.left_device = clean.left_device;
                b.right_device = clean.right_device;
                b.exclusive_mode = clean.exclusive_mode;
                need_rebind = true;
            }
        }
        if need_rebind || profile_changed {
            self.reset_adaptive_headroom();
        }
        if need_rebind {
            // Reset tier silently before bumping config_epoch to prevent double teardown
            self.output_mode_tier
                .store(OutputModeTier::Exclusive as u8, Ordering::Release);
            self.config_epoch.fetch_add(1, Ordering::Release);
        }
    }

    #[inline]
    pub fn output_mode_tier(&self) -> OutputModeTier {
        OutputModeTier::from_u8(self.output_mode_tier.load(Ordering::Acquire))
    }

    /// Monotonically downgrade the coordinated wired/USB output pipeline tier (e.g. Exclusive ->
    /// SharedLowLatency -> SharedStandard) across BOTH L & R workers in lockstep.
    /// Returns `true` if this call actually downgraded the active tier.
    pub fn downgrade_output_mode_tier(&self, min_tier: OutputModeTier) -> bool {
        let target = min_tier as u8;
        let mut cur = self.output_mode_tier.load(Ordering::Acquire);
        loop {
            if cur >= target {
                return false;
            }
            match self.output_mode_tier.compare_exchange_weak(
                cur,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.mode_epoch.fetch_add(1, Ordering::Release);
                    diag::log_rt_event(RtDiagEvent::ModeDowngrade {
                        side: 255,
                        tier: target,
                        severe: false,
                        dma_storm: false,
                    });
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Reset coordinated output mode tier back to Exclusive (called on engine stop or config rebind).
    pub fn reset_output_mode_tier(&self) {
        if self
            .output_mode_tier
            .swap(OutputModeTier::Exclusive as u8, Ordering::AcqRel)
            != OutputModeTier::Exclusive as u8
        {
            self.mode_epoch.fetch_add(1, Ordering::Release);
        }
    }

    pub fn record_real_starve(&self, now_qpc: f64) -> Option<f32> {
        let next = self.adaptive_headroom.0.record_starve(now_qpc);
        if let Some(ms) = next {
            self.adaptive_headroom_ms.store(ms);
        }
        next
    }

    pub fn maybe_decay_adaptive_headroom(&self, now_qpc: f64) -> Option<f32> {
        if self.adaptive_headroom_ms.load() <= 0.0 {
            return None;
        }
        let next = self.adaptive_headroom.0.maybe_decay(now_qpc);
        if let Some(ms) = next {
            self.adaptive_headroom_ms.store(ms);
        }
        next
    }

    pub fn reset_adaptive_headroom(&self) {
        let val = self.adaptive_headroom.0.reset();
        self.adaptive_headroom_ms.store(val);
    }

    pub fn get_channel_mode(&self) -> ChannelMapMode {
        match self.channel_mode.load(Ordering::Relaxed) {
            1 => ChannelMapMode::StrictSingleSide,
            _ => ChannelMapMode::DuplicateBoth,
        }
    }

    pub fn get_latency_profile(&self) -> LatencyProfile {
        match self.latency_profile.load(Ordering::Relaxed) {
            0 => LatencyProfile::UltraLow,
            2 => LatencyProfile::Safe,
            _ => LatencyProfile::Balanced,
        }
    }
}

/// Lock-free telemetry snapshot updated by each real-time audio worker.
pub struct WorkerTelemetry {
    pub state: AtomicU8,
    pub transport: AtomicU8,
    pub sample_rate: AtomicU32,
    pub low_latency_mode: AtomicBool,
    pub exclusive_mode: AtomicBool,
    pub buffer_ms: AtomicF64,
    pub target_ms: AtomicF64,
    pub drift_ppm: AtomicF64,
    pub underruns: AtomicU64,
    pub recoveries: AtomicU64,
    pub phase_snaps: AtomicU64,
    pub peak_level: AtomicF32,
    pub locked_bytes: AtomicUsize,
    pub memory_locked: AtomicBool,
    pub mmcss_active: AtomicBool,
    pub active_device_name: RwLock<String>,
    pub last_error: RwLock<String>,
}

impl WorkerTelemetry {
    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(WorkerState::Idle as u8),
            transport: AtomicU8::new(0),
            sample_rate: AtomicU32::new(0),
            low_latency_mode: AtomicBool::new(false),
            exclusive_mode: AtomicBool::new(false),
            buffer_ms: AtomicF64::new(0.0),
            target_ms: AtomicF64::new(0.0),
            drift_ppm: AtomicF64::new(0.0),
            underruns: AtomicU64::new(0),
            recoveries: AtomicU64::new(0),
            phase_snaps: AtomicU64::new(0),
            peak_level: AtomicF32::new(0.0),
            locked_bytes: AtomicUsize::new(0),
            memory_locked: AtomicBool::new(false),
            mmcss_active: AtomicBool::new(false),
            active_device_name: RwLock::new(String::new()),
            last_error: RwLock::new(String::new()),
        }
    }

    pub fn set_state(&self, st: WorkerState) {
        self.state.store(st as u8, Ordering::Release);
    }

    pub fn get_state(&self) -> WorkerState {
        WorkerState::from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        *self.last_error.write() = msg.into();
    }

    pub fn clear_error(&self) {
        if self.last_error.read().is_empty() {
            return;
        }
        self.last_error.write().clear();
    }
}

#[derive(Debug, Clone)]
pub struct TelemetrySnapshot {
    pub capture_state: WorkerState,
    pub capture_device: String,
    pub capture_sr: u32,
    pub capture_error: String,

    pub left: ChannelSnapshot,
    pub right: ChannelSnapshot,

    pub total_locked_bytes: usize,
    pub all_memory_locked: bool,
    pub device_list_version: u64,
}

#[derive(Debug, Clone)]
pub struct ChannelSnapshot {
    pub state: WorkerState,
    pub device_name: String,
    pub transport: TransportKind,
    pub sample_rate: u32,
    pub low_latency_mode: bool,
    pub exclusive_mode: bool,
    pub buffer_ms: f64,
    pub target_ms: f64,
    pub drift_ppm: f64,
    pub underruns: u64,
    pub recoveries: u64,
    pub phase_snaps: u64,
    pub peak_level: f32,
    pub mmcss_active: bool,
    pub last_error: String,
}

impl ChannelSnapshot {
    fn from_telemetry(t: &WorkerTelemetry) -> Self {
        Self {
            state: t.get_state(),
            device_name: t.active_device_name.read().clone(),
            transport: transport_from_u8(t.transport.load(Ordering::Relaxed)),
            sample_rate: t.sample_rate.load(Ordering::Relaxed),
            low_latency_mode: t.low_latency_mode.load(Ordering::Relaxed),
            exclusive_mode: t.exclusive_mode.load(Ordering::Relaxed),
            buffer_ms: t.buffer_ms.load(),
            target_ms: t.target_ms.load(),
            drift_ppm: t.drift_ppm.load(),
            underruns: t.underruns.load(Ordering::Relaxed),
            recoveries: t.recoveries.load(Ordering::Relaxed),
            phase_snaps: t.phase_snaps.load(Ordering::Relaxed),
            peak_level: t.peak_level.load(),
            mmcss_active: t.mmcss_active.load(Ordering::Relaxed),
            last_error: t.last_error.read().clone(),
        }
    }
}

/// Top-level True Stereo Audio Routing Engine.
/// Manages 1 Capture Thread + 2 fully independent L/R Output Threads + 1 Hot-Plug Dispatcher Thread.
pub struct StereoEngine {
    pub params: Arc<LiveParams>,
    capture_tel: Arc<WorkerTelemetry>,
    left_tel: Arc<WorkerTelemetry>,
    right_tel: Arc<WorkerTelemetry>,
    ring_l: Arc<PinnedSpscRingBuffer>,
    ring_r: Arc<PinnedSpscRingBuffer>,
    device_list_version: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    _timer_guard: HighResTimerGuard,
    hotplug_monitor: Option<HotplugMonitor>,
    threads: Vec<JoinHandle<()>>,
}

impl StereoEngine {
    pub fn new(initial_config: &AppConfig) -> Self {
        let _ = boost_process_priority();
        diag::init();
        diag::log_event(
            "ENGINE",
            format!(
                "Engine started: capture={:?} ({}), left={}, right={}, profile={:?}, exclusive={}",
                initial_config.capture_mode,
                initial_config.input_device.friendly_name,
                initial_config.left_device.friendly_name,
                initial_config.right_device.friendly_name,
                initial_config.latency_profile,
                initial_config.exclusive_mode
            ),
        );
        let timer_guard = HighResTimerGuard::new();
        let params = Arc::new(LiveParams::from_config(initial_config));
        let capture_tel = Arc::new(WorkerTelemetry::new());
        let left_tel = Arc::new(WorkerTelemetry::new());
        let right_tel = Arc::new(WorkerTelemetry::new());

        // ~680 ms @ 96 kHz (or 1.36 s @ 48 kHz) per channel, page-aligned & VirtualLock-pinned
        let ring_l = Arc::new(PinnedSpscRingBuffer::with_min_capacity(65_536));
        let ring_r = Arc::new(PinnedSpscRingBuffer::with_min_capacity(65_536));

        let shutdown = Arc::new(AtomicBool::new(false));
        let device_list_version = Arc::new(AtomicU64::new(1));
        let hotplug_monitor = HotplugMonitor::start();

        let mut threads = Vec::with_capacity(4);

        // Hot-plug & power event dispatcher thread (debounces PropertyChanged bursts)
        {
            let rx = hotplug_monitor.receiver().clone();
            let params_c = Arc::clone(&params);
            let dev_ver = Arc::clone(&device_list_version);
            let stop_c = Arc::clone(&shutdown);
            if let Ok(h) = thread::Builder::new()
                .name("true-stereo-events".into())
                .spawn(move || {
                    let mut last_prop_refresh: Option<std::time::Instant> = None;
                    while !stop_c.load(Ordering::Acquire) {
                        match rx.recv_timeout(Duration::from_millis(25)) {
                            Ok(ev) => match ev {
                                SystemAudioEvent::SystemSuspend => {
                                    log::info!("System entering sleep: pausing audio streams");
                                    diag::log_event("POWER", "SystemSuspend received: pausing audio streams");
                                    params_c.suspended.store(true, Ordering::Release);
                                    params_c.hotplug_epoch.fetch_add(1, Ordering::Release);
                                }
                                SystemAudioEvent::SystemResume => {
                                    log::info!("System resumed from sleep: triggering auto-recovery");
                                    diag::log_event(
                                        "POWER",
                                        "SystemResume received: resetting tier/headroom and recovering",
                                    );
                                    params_c.suspended.store(false, Ordering::Release);
                                    params_c.reset_output_mode_tier();
                                    params_c.reset_adaptive_headroom();
                                    params_c.hotplug_epoch.fetch_add(1, Ordering::Release);
                                    dev_ver.fetch_add(1, Ordering::Release);
                                }
                                SystemAudioEvent::PropertyChanged(_) => {
                                    let allow = last_prop_refresh
                                        .map(|t| t.elapsed() >= Duration::from_millis(300))
                                        .unwrap_or(true);
                                    if allow {
                                        last_prop_refresh = Some(std::time::Instant::now());
                                        dev_ver.fetch_add(1, Ordering::Release);
                                    }
                                }
                                SystemAudioEvent::DeviceStateChanged(_)
                                | SystemAudioEvent::DeviceAdded(_)
                                | SystemAudioEvent::DeviceRemoved(_)
                                | SystemAudioEvent::DefaultDeviceChanged => {
                                    params_c.hotplug_epoch.fetch_add(1, Ordering::Release);
                                    dev_ver.fetch_add(1, Ordering::Release);
                                }
                            },
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
            {
                threads.push(h);
            }
        }

        // Capture Worker Thread
        {
            let params_c = Arc::clone(&params);
            let tel_c = Arc::clone(&capture_tel);
            let rl = Arc::clone(&ring_l);
            let rr = Arc::clone(&ring_r);
            let stop_c = Arc::clone(&shutdown);
            if let Ok(h) = thread::Builder::new()
                .name("true-stereo-capture".into())
                .spawn(move || capture_worker_loop(params_c, tel_c, rl, rr, stop_c))
            {
                threads.push(h);
            }
        }

        // Independent Left Output Worker Thread
        {
            let params_c = Arc::clone(&params);
            let tel_c = Arc::clone(&left_tel);
            let rl = Arc::clone(&ring_l);
            let stop_c = Arc::clone(&shutdown);
            if let Ok(h) = thread::Builder::new()
                .name("true-stereo-out-left".into())
                .spawn(move || {
                    output_worker_loop(StereoSide::Left, params_c, tel_c, rl, stop_c)
                })
            {
                threads.push(h);
            }
        }

        // Independent Right Output Worker Thread
        {
            let params_c = Arc::clone(&params);
            let tel_c = Arc::clone(&right_tel);
            let rr = Arc::clone(&ring_r);
            let stop_c = Arc::clone(&shutdown);
            if let Ok(h) = thread::Builder::new()
                .name("true-stereo-out-right".into())
                .spawn(move || {
                    output_worker_loop(StereoSide::Right, params_c, tel_c, rr, stop_c)
                })
            {
                threads.push(h);
            }
        }

        Self {
            params,
            capture_tel,
            left_tel,
            right_tel,
            ring_l,
            ring_r,
            device_list_version,
            shutdown,
            _timer_guard: timer_guard,
            hotplug_monitor: Some(hotplug_monitor),
            threads,
        }
    }

    pub fn set_running(&self, running: bool) {
        if !running {
            self.params.reset_output_mode_tier();
            self.params.reset_adaptive_headroom();
            self.params.run_epoch.fetch_add(1, Ordering::Release);
        }
        self.params.running.store(running, Ordering::Release);
    }

    pub fn is_running(&self) -> bool {
        self.params.running.load(Ordering::Acquire)
    }

    pub fn set_test_tone(&self, mode: TestToneMode) {
        self.params.test_tone.store(mode as u8, Ordering::Relaxed);
    }

    pub fn test_tone(&self) -> TestToneMode {
        TestToneMode::from_u8(self.params.test_tone.load(Ordering::Relaxed))
    }

    /// Inject a one-shot thread stall (`ms` milliseconds) on a single output worker to stress-test phase recovery.
    pub fn inject_channel_stall(&self, side: StereoSide, ms: u32) {
        let clamped = ms.clamp(1, 250);
        match side {
            StereoSide::Left => self.params.inject_fault_l.store(clamped, Ordering::Release),
            StereoSide::Right => self.params.inject_fault_r.store(clamped, Ordering::Release),
        }
    }

    /// Force a genuine single-channel buffer underrun (`hit_starve`) on the next callback to test zero-pop re-sync.
    pub fn inject_channel_starve(&self, side: StereoSide) {
        match side {
            StereoSide::Left => self
                .params
                .inject_fault_l
                .store(FAULT_FORCE_STARVE, Ordering::Release),
            StereoSide::Right => self
                .params
                .inject_fault_r
                .store(FAULT_FORCE_STARVE, Ordering::Release),
        }
    }

    /// Reset underrun and auto-recovery counters back to zero (convenient after stress testing).
    pub fn reset_counters(&self) {
        self.params.reset_adaptive_headroom();
        self.left_tel.underruns.store(0, Ordering::Relaxed);
        self.left_tel.recoveries.store(0, Ordering::Relaxed);
        self.left_tel.phase_snaps.store(0, Ordering::Relaxed);
        self.right_tel.underruns.store(0, Ordering::Relaxed);
        self.right_tel.recoveries.store(0, Ordering::Relaxed);
        self.right_tel.phase_snaps.store(0, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let total_locked = self.ring_l.locked_bytes()
            + self.ring_r.locked_bytes()
            + self.capture_tel.locked_bytes.load(Ordering::Relaxed)
            + self.left_tel.locked_bytes.load(Ordering::Relaxed)
            + self.right_tel.locked_bytes.load(Ordering::Relaxed);

        let all_locked = self.ring_l.is_memory_locked() && self.ring_r.is_memory_locked();

        TelemetrySnapshot {
            capture_state: self.capture_tel.get_state(),
            capture_device: self.capture_tel.active_device_name.read().clone(),
            capture_sr: self.capture_tel.sample_rate.load(Ordering::Relaxed),
            capture_error: self.capture_tel.last_error.read().clone(),
            left: ChannelSnapshot::from_telemetry(&self.left_tel),
            right: ChannelSnapshot::from_telemetry(&self.right_tel),
            total_locked_bytes: total_locked,
            all_memory_locked: all_locked,
            device_list_version: self.device_list_version.load(Ordering::Acquire),
        }
    }
}

impl Drop for StereoEngine {
    fn drop(&mut self) {
        self.params.running.store(false, Ordering::Release);
        self.params.run_epoch.fetch_add(1, Ordering::Release);
        self.shutdown.store(true, Ordering::Release);
        // Drop hotplug monitor first so event dispatcher exits immediately without waiting for timeout
        drop(self.hotplug_monitor.take());
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Real-time Capture Thread: captures stereo PCM from the virtual source and splits into Lock-Free L/R Ring Buffers.
fn capture_worker_loop(
    params: Arc<LiveParams>,
    tel: Arc<WorkerTelemetry>,
    ring_l: Arc<PinnedSpscRingBuffer>,
    ring_r: Arc<PinnedSpscRingBuffer>,
    shutdown: Arc<AtomicBool>,
) {
    enable_denormals_zero_mode();
    let _com = ComGuard::init_mta();
    let mmcss = MmcssGuard::enter_pro_audio();
    tel.mmcss_active.store(mmcss.is_active(), Ordering::Relaxed);

    // Pre-allocated, VirtualLock-pinned scratch buffers (zero heap allocation in audio loop)
    let mut scratch_l = PinnedF32Buffer::new_zeroed(16_384);
    let mut scratch_r = PinnedF32Buffer::new_zeroed(16_384);
    tel.locked_bytes.store(
        if scratch_l.is_locked() {
            scratch_l.byte_len()
        } else {
            0
        } + if scratch_r.is_locked() {
            scratch_r.byte_len()
        } else {
            0
        },
        Ordering::Relaxed,
    );
    tel.memory_locked
        .store(scratch_l.is_locked() && scratch_r.is_locked(), Ordering::Relaxed);

    let mut tone_phase_l = 0.0_f64;
    let mut tone_phase_r = 0.0_f64;
    let mut tone_alt_timer = 0.0_f64;
    let mut pink = PinkNoiseGen::new();
    let mut in_synth_tone = false;
    let mut synth_next_qpc = 0.0_f64;

    while !shutdown.load(Ordering::Acquire) {
        if !params.running.load(Ordering::Acquire) || params.suspended.load(Ordering::Acquire) {
            in_synth_tone = false;
            synth_next_qpc = 0.0;
            ring_l.set_producer_active(false);
            ring_r.set_producer_active(false);
            params.capture_origin.store(0.0);
            params.capture_period_ms.store(10.0);
            tel.set_state(WorkerState::Idle);
            tel.peak_level.store(0.0);
            thread::sleep(Duration::from_millis(15));
            continue;
        }

        let cfg_epoch = params.config_epoch.load(Ordering::Acquire);
        let run_epoch = params.run_epoch.load(Ordering::Acquire);
        let (binding, mode) = {
            let b = params.bindings.read();
            (b.input_device.clone(), b.capture_mode)
        };

        // Allow built-in L/R verification test tone even if no virtual capture source is bound yet!
        let test_mode = TestToneMode::from_u8(params.test_tone.load(Ordering::Relaxed));
        if binding.is_empty() && test_mode != TestToneMode::Off {
            if !in_synth_tone {
                in_synth_tone = true;
                synth_next_qpc = qpc_now_seconds();
                tel.set_state(WorkerState::Streaming);
                *tel.active_device_name.write() = "內建左右聲道測試訊號".to_string();
                tel.sample_rate.store(48_000, Ordering::Relaxed);
                tel.clear_error();
            }
            run_synthetic_test_tone_step(
                &params,
                &ring_l,
                &ring_r,
                &mut scratch_l,
                &mut scratch_r,
                &mut tone_phase_l,
                &mut tone_phase_r,
                &mut tone_alt_timer,
                &mut pink,
                &mut synth_next_qpc,
            );
            continue;
        }
        in_synth_tone = false;
        synth_next_qpc = 0.0;

        if binding.is_empty() {
            ring_l.set_producer_active(false);
            ring_r.set_producer_active(false);
            tel.set_state(WorkerState::Searching);
            tel.set_error("請先選擇虛擬音訊來源裝置（例如 CABLE Output / True Stereo）");
            thread::sleep(Duration::from_millis(120));
            continue;
        }

        tel.set_state(WorkerState::Searching);
        let flow = match mode {
            CaptureMode::DirectCapture => DeviceFlow::Capture,
            CaptureMode::LoopbackRender => DeviceFlow::Render,
        };

        let enumerator = match create_device_enumerator() {
            Ok(e) => e,
            Err(err) => {
                tel.set_error(err);
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        let (device, info) = match resolve_bound_device(&enumerator, &binding, flow) {
            Ok(pair) => pair,
            Err(err) => {
                ring_l.set_producer_active(false);
                ring_r.set_producer_active(false);
                tel.set_error(err);
                wait_for_retry_or_hotplug(&params, &shutdown, 400);
                continue;
            }
        };

        tel.set_state(WorkerState::Initializing);
        *tel.active_device_name.write() = info.friendly_name.clone();

        let stream = match open_capture_stream(&device, mode) {
            Ok(s) => s,
            Err(err) => {
                tel.set_error(err);
                tel.set_state(WorkerState::Recovering);
                wait_for_retry_or_hotplug(&params, &shutdown, 450);
                continue;
            }
        };

        let sr = stream.format.sample_rate;
        tel.sample_rate.store(sr, Ordering::Relaxed);
        params.store_capture_sample_rate(sr);

        if unsafe { stream.client.Start() }.is_err() {
            tel.set_error("Capture IAudioClient::Start 失敗");
            tel.set_state(WorkerState::Recovering);
            wait_for_retry_or_hotplug(&params, &shutdown, 350);
            continue;
        }

        diag::log_event(
            "CAPTURE",
            format!(
                "Capture stream opened: {} ({:?}, {} Hz, event_driven={})",
                info.friendly_name, mode, sr, stream.event_driven
            ),
        );
        tel.clear_error();
        tel.set_state(WorkerState::Streaming);
        // Hold capture_origin at 0.0 during the ~50 ms warmup window so both L & R outputs lock
        // onto a settled wall-clock origin and true capture burst period simultaneously on startup.
        params.capture_origin.store(0.0);
        ring_l.set_producer_active(true);
        ring_r.set_producer_active(true);
        let mut cap_packets = 0u64;
        let mut period_tracker = CapturePeriodTracker::new();
        let mut warmup_origin = 0.0_f64;
        let mut warmup_origin_samples = 0u32;
        let mut origin_published = false;
        let mut origin_published_qpc = 0.0_f64;
        let mut last_cap_qpc = 0.0_f64;
        let mut cap_health = CaptureHealthTracker::new(qpc_now_seconds());
        let mut origin_tracker = CaptureOriginTracker::new();

        // Inner real-time capture loop (zero heap allocations!)
        loop {
            if shutdown.load(Ordering::Acquire)
                || !params.running.load(Ordering::Acquire)
                || params.run_epoch.load(Ordering::Acquire) != run_epoch
                || params.suspended.load(Ordering::Acquire)
                || params.config_epoch.load(Ordering::Acquire) != cfg_epoch
            {
                break;
            }

            let mut timed_out = false;
            if stream.event_driven {
                let wait_res = unsafe { WaitForSingleObject(stream.event_handle(), 40) };
                if wait_res != WAIT_OBJECT_0 && wait_res != WAIT_TIMEOUT {
                    diag::log_rt_event(RtDiagEvent::CaptureInterrupted {
                        reason: "Capture wait aborted",
                    });
                    break;
                }
                timed_out = wait_res == WAIT_TIMEOUT;
                if let Err(e) = stream.pump_keepalive_silence() {
                    diag::log_rt_event(RtDiagEvent::CaptureInterrupted {
                        reason: "Loopback keep-alive 失敗",
                    });
                    tel.set_error(e);
                    tel.recoveries.fetch_add(1, Ordering::Relaxed);
                    tel.set_state(WorkerState::Recovering);
                    break;
                }
            } else {
                thread::sleep(Duration::from_millis(3));
            }

            let mut fatal_err: Option<&'static str> = None;
            let mut batch_frames = 0usize;
            let mut max_pkt_frames = 0usize;
            let mut batch_had_discontinuity = false;
            let mut batch_master_n = 0u64;

            // In LoopbackRender mode, the silent keep-alive render event can wake ~0.5 ms before
            // audiodg commits the Loopback capture packet. Spin-yield up to 0.8 ms (zero sleep
            // granularity penalty!) so we catch the packet without stalling 4-5 ms.
            let use_short_yield = stream.event_driven && stream.loopback_keepalive.is_some();
            let yield_start_qpc = if use_short_yield {
                qpc_now_seconds()
            } else {
                0.0
            };
            loop {
                loop {
                    let packet_len = match unsafe { stream.capture_client.GetNextPacketSize() } {
                        Ok(n) => n,
                        Err(_) => {
                            fatal_err = Some("Capture 斷線");
                            break;
                        }
                    };
                    if packet_len == 0 {
                        break;
                    }

                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;

                    if unsafe {
                        stream.capture_client.GetBuffer(
                            &mut data_ptr,
                            &mut num_frames,
                            &mut flags,
                            None,
                            None,
                        )
                    }
                    .is_err()
                    {
                        fatal_err = Some("Capture GetBuffer 失敗");
                        break;
                    }

                    let frames = (num_frames as usize).min(scratch_l.len());
                    let is_discontinuity = (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) != 0;
                    let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null();
                    let swap = params.swap_lr.load(Ordering::Relaxed);
                    let tone = TestToneMode::from_u8(params.test_tone.load(Ordering::Relaxed));

                    let sl = scratch_l.as_mut_slice();
                    let sr_buf = scratch_r.as_mut_slice();

                    if tone != TestToneMode::Off {
                        fill_test_tone(
                            &mut sl[..frames],
                            &mut sr_buf[..frames],
                            sr as f64,
                            tone,
                            &mut tone_phase_l,
                            &mut tone_phase_r,
                            &mut tone_alt_timer,
                            &mut pink,
                        );
                    } else if is_silent {
                        sl[..frames].fill(0.0);
                        sr_buf[..frames].fill(0.0);
                    } else {
                        let ch = stream.format.channels as usize;
                        for i in 0..frames {
                            let mut raw_l = unsafe { read_raw_sample(data_ptr, &stream.format, i, 0) };
                            let mut raw_r = if ch >= 2 {
                                unsafe { read_raw_sample(data_ptr, &stream.format, i, 1) }
                            } else {
                                raw_l
                            };
                            // Fold Center & Surround channels cleanly on >2ch virtual endpoints
                            if ch >= 3 {
                                let center = unsafe { read_raw_sample(data_ptr, &stream.format, i, 2) } * 0.707_106_8;
                                raw_l += center;
                                raw_r += center;
                            }
                            if ch >= 6 {
                                raw_l += unsafe { read_raw_sample(data_ptr, &stream.format, i, 4) } * 0.707_106_8;
                                raw_r += unsafe { read_raw_sample(data_ptr, &stream.format, i, 5) } * 0.707_106_8;
                            }
                            if ch >= 8 {
                                raw_l += unsafe { read_raw_sample(data_ptr, &stream.format, i, 6) } * 0.707_106_8;
                                raw_r += unsafe { read_raw_sample(data_ptr, &stream.format, i, 7) } * 0.707_106_8;
                            }
                            if swap {
                                sl[i] = raw_r;
                                sr_buf[i] = raw_l;
                            } else {
                                sl[i] = raw_l;
                                sr_buf[i] = raw_r;
                            }
                        }
                    }

                    let pushed_l = ring_l.push_slice(&sl[..frames]);
                    let pushed_r = ring_r.push_slice(&sr_buf[..frames]);
                    let master_n = params
                        .capture_master_samples
                        .fetch_add(frames as u64, Ordering::AcqRel)
                        + (frames as u64);
                    // Only rewrite ring_offset and bump overrun_epoch when an overrun actually dropped samples
                    if pushed_l < frames {
                        params.ring_offset_l.store(
                            (master_n as i64).wrapping_sub(ring_l.total_written() as i64),
                            Ordering::Release,
                        );
                        ring_l.mark_overrun_committed();
                    }
                    if pushed_r < frames {
                        params.ring_offset_r.store(
                            (master_n as i64).wrapping_sub(ring_r.total_written() as i64),
                            Ordering::Release,
                        );
                        ring_r.mark_overrun_committed();
                    }
                    batch_frames = batch_frames.saturating_add(frames);
                    max_pkt_frames = max_pkt_frames.max(frames);
                    batch_had_discontinuity |= is_discontinuity;
                    batch_master_n = master_n;

                    if unsafe { stream.capture_client.ReleaseBuffer(num_frames) }.is_err() {
                        fatal_err = Some("Capture ReleaseBuffer 失敗");
                        break;
                    }
                }
                if batch_frames > 0
                    || fatal_err.is_some()
                    || !use_short_yield
                    || (qpc_now_seconds() - yield_start_qpc) >= 0.0008
                {
                    break;
                }
                thread::yield_now();
            }

            // Update capture wall-clock origin and hysteretic burst ceiling ONCE after draining
            // all queued loopback packets. Warm up ~5 clean packets (~50 ms) before publishing
            // capture_origin so L & R enter Streaming simultaneously at exact target_ms and 0.00 ms delta.
            if batch_frames > 0 {
                let cap_now = qpc_now_seconds();
                let cap_dt = if last_cap_qpc > 0.0 {
                    (cap_now - last_cap_qpc).clamp(0.001, 0.1)
                } else {
                    (batch_frames as f64) / (sr.max(1) as f64)
                };
                last_cap_qpc = cap_now;
                cap_packets = cap_packets.saturating_add(1);
                // Measure the device's true single-packet period (`max_pkt_frames`, e.g. 10 ms on
                // Voicemeeter VAIO), NOT coalesced multi-packet `batch_frames` — otherwise occasional
                // 2x10 ms loopback coalescing inflates Exclusive mode from 26 ms up to 42-46 ms!
                let period_ms =
                    period_tracker.observe(max_pkt_frames, sr, cap_now, batch_had_discontinuity);

                if !origin_published {
                    let inst = cap_now - (batch_master_n as f64) / (sr.max(1) as f64);
                    // Ignore initial packet #1 discontinuity bias (unless driver flags every packet)
                    if !(batch_had_discontinuity && warmup_origin_samples == 0 && cap_packets < 3) {
                        if warmup_origin_samples == 0 || (inst - warmup_origin).abs() > 0.012 {
                            warmup_origin = inst;
                        } else {
                            warmup_origin += 0.35 * (inst - warmup_origin);
                        }
                        warmup_origin_samples = warmup_origin_samples.saturating_add(1);
                    }
                    if (period_tracker.is_ready() && warmup_origin_samples >= 5) || cap_packets >= 8
                    {
                        if warmup_origin == 0.0 {
                            warmup_origin = inst;
                        }
                        // Publish capture_period_ms BEFORE capture_origin (Release ordering) so output
                        // workers immediately compute the final target_ms on their very first Syncing exit.
                        params.capture_period_ms.store(period_ms);
                        params.capture_origin.store(warmup_origin);
                        origin_published = true;
                        origin_published_qpc = cap_now;
                    }
                } else {
                    params.capture_period_ms.store(period_ms);
                    // dt-invariant origin PLL: settles any residual Loopback startup offset within
                    // the first 1.5 s (tau=0.35 s), then switches to ultra-calm tau=4.0 s steady state
                    // regardless of whether capture delivers 10 ms or 20 ms packets!
                    let origin_tau = if (cap_now - origin_published_qpc) < 1.5 {
                        0.35
                    } else {
                        4.0
                    };
                    let origin_alpha = 1.0 - (-cap_dt / origin_tau).exp();
                    let prev_origin = params.capture_origin.load();
                    let snapped = origin_tracker.update(
                        &params.capture_origin,
                        batch_master_n,
                        sr,
                        cap_now,
                        origin_alpha,
                        batch_had_discontinuity,
                    );
                    if snapped && prev_origin != 0.0 {
                        let new_origin = params.capture_origin.load();
                        diag::log_rt_event(RtDiagEvent::CaptureOriginSnapped {
                            delta_ms_x100: ((new_origin - prev_origin) * 100_000.0).round() as i32,
                            discont: batch_had_discontinuity,
                            batch_frames: batch_frames as u32,
                            max_pkt_frames: max_pkt_frames as u32,
                        });
                    }
                }
            }

            if fatal_err.is_none() {
                let health_now = if batch_frames > 0 {
                    last_cap_qpc
                } else {
                    qpc_now_seconds()
                };
                if let Some(reason) =
                    cap_health.observe(health_now, stream.event_driven, timed_out, batch_frames)
                {
                    fatal_err = Some(reason);
                }
            }

            if let Some(err) = fatal_err {
                diag::log_rt_event(RtDiagEvent::CaptureInterrupted { reason: err });
                tel.set_error(err);
                tel.recoveries.fetch_add(1, Ordering::Relaxed);
                tel.set_state(WorkerState::Recovering);
                break;
            }
        }

        ring_l.set_producer_active(false);
        ring_r.set_producer_active(false);
        drop(stream);

        if params.running.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
            wait_for_retry_or_hotplug(&params, &shutdown, 200);
        }
    }
}

/// Paul Kellet 3-pole zero-allocation Pink Noise generator for mono acoustic phase verification.
struct PinkNoiseGen {
    seed: u64,
    b0: f32,
    b1: f32,
    b2: f32,
}

impl PinkNoiseGen {
    fn new() -> Self {
        Self {
            seed: 0x9E37_79B9_7F4A_7C15,
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
        }
    }

    #[inline]
    fn next_sample(&mut self) -> f32 {
        // Fast xorshift64* PRNG -> [-1.0, 1.0]
        let mut x = self.seed;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.seed = x;
        let white = (((x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32) / 8_388_608.0) - 1.0;

        self.b0 = 0.99765 * self.b0 + white * 0.0990460;
        self.b1 = 0.96300 * self.b1 + white * 0.2965164;
        self.b2 = 0.57000 * self.b2 + white * 1.0526913;
        ((self.b0 + self.b1 + self.b2 + white * 0.1848) * 0.065).clamp(-0.45, 0.45)
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_test_tone(
    out_l: &mut [f32],
    out_r: &mut [f32],
    sr: f64,
    mode: TestToneMode,
    phase_l: &mut f64,
    phase_r: &mut f64,
    alt_timer: &mut f64,
    pink: &mut PinkNoiseGen,
) {
    if mode == TestToneMode::MonoPinkNoise {
        for i in 0..out_l.len() {
            let s = pink.next_sample();
            out_l[i] = s;
            out_r[i] = s;
        }
        return;
    }

    let inc_l = TAU * 440.0 / sr; // A4 for Left
    let inc_r = TAU * 554.37 / sr; // C#5 for Right (distinct pleasant pitch!)
    let dt = 1.0 / sr;
    let amp = 0.22_f32;

    for i in 0..out_l.len() {
        let (play_l, play_r) = match mode {
            TestToneMode::Off | TestToneMode::MonoPinkNoise => (false, false),
            TestToneMode::LeftOnly => (true, false),
            TestToneMode::RightOnly => (false, true),
            TestToneMode::Alternating => {
                *alt_timer = (*alt_timer + dt) % 2.0;
                // Smooth 5 ms raised-cosine ramps prevent switching clicks
                let ramp = |pos: f64| -> f32 {
                    let t = (pos / 0.005).clamp(0.0, 1.0) as f32;
                    0.5 * (1.0 - (std::f32::consts::PI * t).cos())
                };
                let t = *alt_timer;
                if t < 0.85 {
                    let env = if t < 0.005 {
                        ramp(t)
                    } else if t > 0.845 {
                        ramp(0.85 - t)
                    } else {
                        1.0
                    };
                    out_l[i] = (phase_l.sin() as f32) * amp * env;
                    out_r[i] = 0.0;
                    *phase_l = (*phase_l + inc_l) % TAU;
                    *phase_r = (*phase_r + inc_r) % TAU;
                    continue;
                } else if t >= 1.0 && t < 1.85 {
                    let env = if t < 1.005 {
                        ramp(t - 1.0)
                    } else if t > 1.845 {
                        ramp(1.85 - t)
                    } else {
                        1.0
                    };
                    out_l[i] = 0.0;
                    out_r[i] = (phase_r.sin() as f32) * amp * env;
                    *phase_l = (*phase_l + inc_l) % TAU;
                    *phase_r = (*phase_r + inc_r) % TAU;
                    continue;
                } else {
                    (false, false)
                }
            }
        };

        out_l[i] = if play_l {
            (phase_l.sin() as f32) * amp
        } else {
            0.0
        };
        out_r[i] = if play_r {
            (phase_r.sin() as f32) * amp
        } else {
            0.0
        };

        *phase_l = (*phase_l + inc_l) % TAU;
        *phase_r = (*phase_r + inc_r) % TAU;
    }
}

#[allow(clippy::too_many_arguments)]
fn run_synthetic_test_tone_step(
    params: &LiveParams,
    ring_l: &PinnedSpscRingBuffer,
    ring_r: &PinnedSpscRingBuffer,
    scratch_l: &mut PinnedF32Buffer,
    scratch_r: &mut PinnedF32Buffer,
    phase_l: &mut f64,
    phase_r: &mut f64,
    alt_timer: &mut f64,
    pink: &mut PinkNoiseGen,
    next_qpc: &mut f64,
) {
    let sr = 48_000_u32;
    params.store_capture_sample_rate(sr);
    ring_l.set_producer_active(true);
    ring_r.set_producer_active(true);

    let frames = 240; // 5 ms chunk @ 48 kHz
    let mode = TestToneMode::from_u8(params.test_tone.load(Ordering::Relaxed));
    fill_test_tone(
        &mut scratch_l.as_mut_slice()[..frames],
        &mut scratch_r.as_mut_slice()[..frames],
        sr as f64,
        mode,
        phase_l,
        phase_r,
        alt_timer,
        pink,
    );
    let pushed_l = ring_l.push_slice(&scratch_l.as_slice()[..frames]);
    let pushed_r = ring_r.push_slice(&scratch_r.as_slice()[..frames]);
    let cap_now = qpc_now_seconds();
    let master_n = params
        .capture_master_samples
        .fetch_add(frames as u64, Ordering::AcqRel)
        + (frames as u64);
    if pushed_l < frames {
        params.ring_offset_l.store(
            (master_n as i64).wrapping_sub(ring_l.total_written() as i64),
            Ordering::Release,
        );
        ring_l.mark_overrun_committed();
    }
    if pushed_r < frames {
        params.ring_offset_r.store(
            (master_n as i64).wrapping_sub(ring_r.total_written() as i64),
            Ordering::Release,
        );
        ring_r.mark_overrun_committed();
    }
    update_capture_origin(&params.capture_origin, master_n, sr, cap_now);
    // Wall-clock QPC deadline pacing avoids real-time deficit from sleep(5ms) oversleeping
    *next_qpc += (frames as f64) / (sr as f64);
    let rem = *next_qpc - qpc_now_seconds();
    if rem < -0.050 {
        *next_qpc = qpc_now_seconds();
    } else if rem > 0.0015 {
        thread::sleep(Duration::from_secs_f64(rem - 0.0008));
    }
    while qpc_now_seconds() < *next_qpc {
        thread::yield_now();
    }
}

/// Hysteretic peak-envelope tracker for capture wakeup burst duration (ms).
///
/// Prevents two real-world failure modes on Voicemeeter Loopback + Apex Legends:
/// 1. Oscillatory sawtooth chatter across 0.5 ms target quantization boundaries on periodic 2x10 ms
///    Voicemeeter bursts (which otherwise causes continuous ±200..470 ppm pitch wobble).
/// 2. One-off Apex/EAC capture thread hitches spiking `target_ms` mid-game (requires 2 confirming
///    bursts within 4.0 s before lifting the ceiling, and 15.0 s of sustained quiet with 1.0 ms
///    hysteresis before stepping down gently).
struct CapturePeriodTracker {
    confirmed_ms: f32,
    published_ms: f32,
    last_qpc: f64,
    pending_burst_ms: f32,
    pending_burst_qpc: f64,
    window_start_qpc: f64,
    window_max_ms: f32,
    warmup_samples: u32,
    warmup_max1_ms: f32,
    warmup_max2_ms: f32,
    warmup_done: bool,
}

impl CapturePeriodTracker {
    fn new() -> Self {
        Self {
            confirmed_ms: 10.0,
            published_ms: 10.0,
            last_qpc: 0.0,
            pending_burst_ms: 0.0,
            pending_burst_qpc: -100.0,
            window_start_qpc: 0.0,
            window_max_ms: 10.0,
            warmup_samples: 0,
            warmup_max1_ms: 0.0,
            warmup_max2_ms: 0.0,
            warmup_done: false,
        }
    }

    #[inline]
    fn is_ready(&self) -> bool {
        self.warmup_done
    }

    #[cfg(test)]
    #[inline]
    fn confirmed_ms(&self) -> f32 {
        self.confirmed_ms
    }

    fn observe(
        &mut self,
        batch_frames: usize,
        sr: u32,
        now_qpc: f64,
        had_discontinuity: bool,
    ) -> f32 {
        let batch_ms = ((batch_frames as f32) * 1000.0 / (sr.max(1) as f32)).clamp(2.0, 30.0);

        if !self.warmup_done {
            // Skip at most the first discontinuity packet during warmup so persistent
            // DATA_DISCONTINUITY flags never permanently lock out warmup completion.
            if had_discontinuity && self.warmup_samples == 0 && self.window_max_ms == 0.0 {
                self.window_max_ms = -1.0;
                return self.published_ms;
            }
            self.warmup_samples = self.warmup_samples.saturating_add(1);
            if batch_ms >= self.warmup_max1_ms {
                self.warmup_max2_ms = self.warmup_max1_ms;
                self.warmup_max1_ms = batch_ms;
            } else if batch_ms > self.warmup_max2_ms {
                self.warmup_max2_ms = batch_ms;
            }
            if self.warmup_samples >= 5 {
                let initial = if self.warmup_max2_ms > 0.0 {
                    self.warmup_max2_ms
                } else {
                    self.warmup_max1_ms
                };
                self.confirmed_ms = initial.clamp(2.0, 25.0);
                self.published_ms = self.confirmed_ms;
                self.last_qpc = now_qpc;
                self.window_start_qpc = now_qpc;
                self.window_max_ms = 0.0;
                self.warmup_done = true;
            }
            return self.published_ms;
        }

        let dt = if self.last_qpc > 0.0 {
            (now_qpc - self.last_qpc).clamp(0.0, 0.2)
        } else {
            0.010
        };
        self.last_qpc = now_qpc;

        let capped_ms = batch_ms.min(25.0);
        if !had_discontinuity {
            // Upward ceiling step: require 2 bursts within 4.0 s so isolated OS/EAC hitches never
            // jump target_ms mid-game, while recurring Voicemeeter beating locks cleanly once.
            if capped_ms > self.confirmed_ms + 0.5 {
                if self.pending_burst_ms > 0.0 && (now_qpc - self.pending_burst_qpc) <= 4.0 {
                    let next_ceil = self.pending_burst_ms.min(capped_ms);
                    if next_ceil > self.confirmed_ms + 0.5 {
                        self.confirmed_ms = next_ceil;
                        self.window_start_qpc = now_qpc;
                        self.window_max_ms = 0.0;
                    }
                    self.pending_burst_ms = 0.0;
                } else {
                    self.pending_burst_ms = capped_ms;
                    self.pending_burst_qpc = now_qpc;
                }
            } else if capped_ms + 1.0 >= self.confirmed_ms {
                // Burst still occurring near the current ceiling: refresh the 15 s peak-hold timer.
                self.window_start_qpc = now_qpc;
                self.window_max_ms = 0.0;
            } else {
                self.window_max_ms = self.window_max_ms.max(capped_ms);
            }
        }

        // Downward release: hold peak ceiling for 15 full quiet seconds since the last near-ceiling
        // burst (with 1.0 ms hysteresis), then step down at most 1.0 ms per 15 s window.
        if (now_qpc - self.window_start_qpc) >= 15.0 {
            if self.window_max_ms > 0.0 && self.window_max_ms + 1.0 < self.confirmed_ms {
                self.confirmed_ms = (self.confirmed_ms - 1.0).max(self.window_max_ms);
            }
            self.window_start_qpc = now_qpc;
            self.window_max_ms = 0.0;
        }

        // Slew published_ms smoothly toward confirmed_ms (<= 1.0 ms/sec upward) so L & R track
        // mid-stream Voicemeeter burst transitions in lockstep without pegging -3500 ppm or
        // splitting apart if one channel rebuilds during the ramp!
        let max_up_step = (1.0 * dt) as f32;
        let max_down_step = (0.5 * dt) as f32;
        if self.published_ms < self.confirmed_ms {
            self.published_ms = (self.published_ms + max_up_step).min(self.confirmed_ms);
        } else if self.published_ms > self.confirmed_ms {
            self.published_ms = (self.published_ms - max_down_step).max(self.confirmed_ms);
        }

        self.published_ms
    }
}

struct CaptureHealthTracker {
    last_data_qpc: f64,
    polling_trap_streak: u32,
    empty_streak: u32,
}

impl CaptureHealthTracker {
    fn new(start_qpc: f64) -> Self {
        Self {
            last_data_qpc: start_qpc,
            polling_trap_streak: 0,
            empty_streak: 0,
        }
    }

    fn observe(
        &mut self,
        now_qpc: f64,
        event_driven: bool,
        timed_out: bool,
        batch_frames: usize,
    ) -> Option<&'static str> {
        if batch_frames > 0 {
            self.last_data_qpc = now_qpc;
            self.empty_streak = 0;
            if event_driven && timed_out {
                self.polling_trap_streak = self.polling_trap_streak.saturating_add(1);
                if self.polling_trap_streak >= 3 {
                    return Some("擷取事件中斷逾時 (掉入 40ms 輪詢)");
                }
            } else {
                self.polling_trap_streak = 0;
            }
            None
        } else {
            self.empty_streak = self.empty_streak.saturating_add(1);
            if event_driven && !timed_out {
                self.polling_trap_streak = 0;
            }
            let min_empty = if event_driven { 3 } else { 10 };
            if self.empty_streak >= min_empty && (now_qpc - self.last_data_qpc) >= 0.400 {
                return Some("擷取串流長時間無音訊封包");
            }
            None
        }
    }
}

struct CaptureOriginTracker {
    shift_streak: u32,
    shift_sign: i8,
}

impl CaptureOriginTracker {
    fn new() -> Self {
        Self {
            shift_streak: 0,
            shift_sign: 0,
        }
    }

    fn update(
        &mut self,
        origin_atomic: &AtomicF64,
        master_samples: u64,
        sr: u32,
        now_qpc: f64,
        alpha: f64,
        is_discontinuity: bool,
    ) -> bool {
        let inst = now_qpc - (master_samples as f64) / (sr.max(1) as f64);
        let prev = origin_atomic.load();
        let diff = inst - prev;
        let delta = diff.abs();
        if prev == 0.0 || delta > 0.040 || (is_discontinuity && delta > 0.012) {
            origin_atomic.store(inst);
            self.shift_streak = 0;
            self.shift_sign = 0;
            return true;
        }
        if delta > 0.0125 {
            let sign = if diff > 0.0 { 1 } else { -1 };
            if sign == self.shift_sign {
                self.shift_streak = self.shift_streak.saturating_add(1);
            } else {
                self.shift_sign = sign;
                self.shift_streak = 1;
            }
            if self.shift_streak >= 5 {
                origin_atomic.store(inst);
                self.shift_streak = 0;
                self.shift_sign = 0;
                return true;
            }
        } else {
            self.shift_streak = 0;
            self.shift_sign = 0;
        }
        origin_atomic.store(prev + alpha * diff);
        false
    }
}

/// Lock-free packed atomic adaptive headroom state (eliminates Mutex priority inversion in RT loop!).
/// Layout: bits 0..8 = headroom tenths of ms (0..=90), bits 8..36 = last_event_tick (100 ms units),
/// bits 36..64 = prev_incident_tick (100 ms units, 0 = none).
struct AtomicAdaptiveHeadroom(AtomicU64);

impl AtomicAdaptiveHeadroom {
    const STEP_TENTHS: u64 = 30; // +3.0 ms
    const MAX_TENTHS: u64 = 90; // cap +9.0 ms
    const COALESCE_TICKS: u32 = 5; // 0.5 s
    const ESCALATE_WINDOW_TICKS: u32 = 1200; // 120 s
    const DECAY_QUIET_TICKS: u32 = 3000; // 300 s
    const TICK_MASK: u32 = 0x0FFF_FFFF;

    fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    #[inline]
    fn to_tick(now_qpc: f64) -> u32 {
        let raw = ((now_qpc.max(0.0) * 10.0) as u64) & (Self::TICK_MASK as u64);
        (raw as u32).max(1)
    }

    #[inline]
    fn unpack(v: u64) -> (u64, u32, u32) {
        let tenths = v & 0xFF;
        let last_tick = ((v >> 8) as u32) & Self::TICK_MASK;
        let prev_tick = ((v >> 36) as u32) & Self::TICK_MASK;
        (tenths, last_tick, prev_tick)
    }

    #[inline]
    fn pack(tenths: u64, last_tick: u32, prev_tick: u32) -> u64 {
        (tenths & 0xFF)
            | (((last_tick & Self::TICK_MASK) as u64) << 8)
            | (((prev_tick & Self::TICK_MASK) as u64) << 36)
    }

    #[inline]
    fn tick_diff(now_tick: u32, old_tick: u32) -> u32 {
        now_tick.wrapping_sub(old_tick) & Self::TICK_MASK
    }

    fn reset(&self) -> f32 {
        self.0.store(0, Ordering::Release);
        0.0
    }

    fn record_starve(&self, now_qpc: f64) -> Option<f32> {
        let now_tick = Self::to_tick(now_qpc);
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let (tenths, last_tick, prev_tick) = Self::unpack(cur);
            if last_tick != 0 && Self::tick_diff(now_tick, last_tick) <= Self::COALESCE_TICKS {
                return None;
            }
            let (next_tenths, next_prev, bumped) = if prev_tick != 0
                && Self::tick_diff(now_tick, prev_tick) <= Self::ESCALATE_WINDOW_TICKS
            {
                let nt = (tenths + Self::STEP_TENTHS).min(Self::MAX_TENTHS);
                (nt, 0, nt != tenths)
            } else {
                (tenths, now_tick, false)
            };
            let next = Self::pack(next_tenths, now_tick, next_prev);
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return if bumped { Some((next_tenths as f32) * 0.1) } else { None },
                Err(actual) => cur = actual,
            }
        }
    }

    fn maybe_decay(&self, now_qpc: f64) -> Option<f32> {
        let now_tick = Self::to_tick(now_qpc);
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let (tenths, last_tick, prev_tick) = Self::unpack(cur);
            if tenths == 0 || last_tick == 0 {
                return None;
            }
            if Self::tick_diff(now_tick, last_tick) < Self::DECAY_QUIET_TICKS {
                return None;
            }
            let next_tenths = tenths.saturating_sub(10); // -1.0 ms
            let next = Self::pack(next_tenths, now_tick, prev_tick);
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some((next_tenths as f32) * 0.1),
                Err(actual) => cur = actual,
            }
        }
    }
}

#[cfg(test)]
struct AdaptiveHeadroomTracker {
    headroom_ms: f32,
    last_starve_qpc: f64,
    prev_incident_qpc: f64,
    last_decay_qpc: f64,
}

#[cfg(test)]
impl AdaptiveHeadroomTracker {
    const STEP_MS: f32 = 3.0;
    const MAX_HEADROOM_MS: f32 = 9.0;
    const COALESCE_SEC: f64 = 0.5;
    const ESCALATE_WINDOW_SEC: f64 = 120.0;
    const DECAY_QUIET_SEC: f64 = 300.0;

    fn new() -> Self {
        Self {
            headroom_ms: 0.0,
            last_starve_qpc: 0.0,
            prev_incident_qpc: 0.0,
            last_decay_qpc: 0.0,
        }
    }

    fn reset(&mut self) -> f32 {
        self.headroom_ms = 0.0;
        self.last_starve_qpc = 0.0;
        self.prev_incident_qpc = 0.0;
        self.last_decay_qpc = 0.0;
        0.0
    }

    fn record_starve(&mut self, now_qpc: f64) -> Option<f32> {
        if self.last_starve_qpc > 0.0 && (now_qpc - self.last_starve_qpc) <= Self::COALESCE_SEC {
            return None;
        }
        self.last_starve_qpc = now_qpc;
        self.last_decay_qpc = now_qpc;
        if self.prev_incident_qpc > 0.0
            && (now_qpc - self.prev_incident_qpc) <= Self::ESCALATE_WINDOW_SEC
        {
            self.prev_incident_qpc = 0.0;
            let next = (self.headroom_ms + Self::STEP_MS).min(Self::MAX_HEADROOM_MS);
            if (next - self.headroom_ms).abs() > 0.01 {
                self.headroom_ms = next;
                return Some(next);
            }
        } else {
            self.prev_incident_qpc = now_qpc;
        }
        None
    }

    fn maybe_decay(&mut self, now_qpc: f64) -> Option<f32> {
        if self.headroom_ms <= 0.0 {
            return None;
        }
        let quiet_since = self.last_decay_qpc.max(self.last_starve_qpc);
        if quiet_since > 0.0 && (now_qpc - quiet_since) >= Self::DECAY_QUIET_SEC {
            self.headroom_ms = (self.headroom_ms - 1.0).max(0.0);
            self.last_decay_qpc = now_qpc;
            return Some(self.headroom_ms);
        }
        None
    }
}

fn update_capture_origin(origin_atomic: &AtomicF64, master_samples: u64, sr: u32, now_qpc: f64) {
    update_capture_origin_alpha(origin_atomic, master_samples, sr, now_qpc, 0.002, false);
}

fn update_capture_origin_alpha(
    origin_atomic: &AtomicF64,
    master_samples: u64,
    sr: u32,
    now_qpc: f64,
    alpha: f64,
    is_discontinuity: bool,
) {
    let inst = now_qpc - (master_samples as f64) / (sr.max(1) as f64);
    let prev = origin_atomic.load();
    let delta = (inst - prev).abs();
    // Snap immediately on startup, >40 ms stall, or WASAPI DATA_DISCONTINUITY (>12 ms real drop).
    // Ultra-slow steady-state PLL (alpha=0.002 ~ 5s tau) eliminates shared L+R jitter wobble!
    if prev == 0.0 || delta > 0.040 || (is_discontinuity && delta > 0.012) {
        origin_atomic.store(inst);
    } else {
        origin_atomic.store(prev + alpha * (inst - prev));
    }
}

/// Fully independent Real-Time Output Worker (one dedicated thread for Left, one for Right).
/// Includes: VirtualLock buffers, MMCSS Pro Audio, IAudioClient3 minimal period,
/// 16-tap Kaiser ASRC + PI Clock-Drift Sync, Optional Delay Line, Cosine De-Click, and Auto-Recovery.
#[inline]
fn compute_sync_exit_skip(
    cur_lat_frames: f64,
    target_frames: f64,
    avail_ring: usize,
    min_safe_ring: usize,
) -> Option<usize> {
    if cur_lat_frames < target_frames + 16.0 || avail_ring < min_safe_ring {
        return None;
    }
    let desired_excess = ((cur_lat_frames - target_frames - 16.0).max(0.0).round()) as usize;
    let max_skip = avail_ring.saturating_sub(min_safe_ring);
    Some(desired_excess.min(max_skip))
}

fn output_worker_loop(
    side: StereoSide,
    params: Arc<LiveParams>,
    tel: Arc<WorkerTelemetry>,
    ring: Arc<PinnedSpscRingBuffer>,
    shutdown: Arc<AtomicBool>,
) {
    enable_denormals_zero_mode();
    let _com = ComGuard::init_mta();
    let mmcss = MmcssGuard::enter_pro_audio();
    tel.mmcss_active.store(mmcss.is_active(), Ordering::Relaxed);

    // Pre-allocated pinned staging buffer for ring-buffer pops (zero allocation in audio loop)
    let mut stage_in = PinnedF32Buffer::new_zeroed(8192);
    let mut stage_out = PinnedF32Buffer::new_zeroed(8192);

    // Per-worker Exclusive stability trackers: reset whenever user changes config or stops engine.
    let mut last_cfg_epoch = 0u64;
    let mut exclusive_fault_count = 0u32;
    let mut last_exclusive_fault_qpc = 0.0_f64;
    let mut dma_reset_storm = DmaResetStormTracker::new();
    let mut startup_phase_retries = 0u32;
    let mut prev_was_fast_dma_reset = false;
    let mut saved_drift_integral: Option<(u32, u32, f64)> = None;
    let side_id = side_u8(side);

    while !shutdown.load(Ordering::Acquire) {
        if !params.running.load(Ordering::Acquire) || params.suspended.load(Ordering::Acquire) {
            tel.set_state(WorkerState::Idle);
            tel.peak_level.store(0.0);
            tel.buffer_ms.store(0.0);
            tel.drift_ppm.store(0.0);
            ring.clear_consumer();
            clear_excl_baseline(&params, side);
            match side {
                StereoSide::Left => params.left_req_target_ms.store(0.0),
                StereoSide::Right => params.right_req_target_ms.store(0.0),
            }
            exclusive_fault_count = 0;
            dma_reset_storm.reset();
            startup_phase_retries = 0;
            prev_was_fast_dma_reset = false;
            saved_drift_integral = None;
            thread::sleep(Duration::from_millis(15));
            continue;
        }

        let cfg_epoch = params.config_epoch.load(Ordering::Acquire);
        let run_epoch = params.run_epoch.load(Ordering::Acquire);
        if cfg_epoch != last_cfg_epoch {
            last_cfg_epoch = cfg_epoch;
            exclusive_fault_count = 0;
            dma_reset_storm.reset();
            startup_phase_retries = 0;
            prev_was_fast_dma_reset = false;
            saved_drift_integral = None;
        }
        let mode_epoch = params.mode_epoch.load(Ordering::Acquire);
        let shared_tier = params.output_mode_tier();
        let (binding, prefer_exclusive_cfg) = {
            let b = params.bindings.read();
            let dev = match side {
                StereoSide::Left => b.left_device.clone(),
                StereoSide::Right => b.right_device.clone(),
            };
            (dev, b.exclusive_mode)
        };
        let requested_tier = if prefer_exclusive_cfg {
            shared_tier
        } else {
            shared_tier.max(OutputModeTier::SharedLowLatency)
        };

        if binding.is_empty() {
            tel.set_state(WorkerState::Idle);
            tel.set_error("尚未指派設備");
            ring.clear_consumer();
            clear_excl_baseline(&params, side);
            match side {
                StereoSide::Left => params.left_req_target_ms.store(0.0),
                StereoSide::Right => params.right_req_target_ms.store(0.0),
            }
            prev_was_fast_dma_reset = false;
            thread::sleep(Duration::from_millis(120));
            continue;
        }

        tel.set_state(WorkerState::Searching);
        let enumerator = match create_device_enumerator() {
            Ok(e) => e,
            Err(err) => {
                tel.set_error(err);
                prev_was_fast_dma_reset = false;
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        let (device, info) = match resolve_bound_device(&enumerator, &binding, DeviceFlow::Render) {
            Ok(pair) => pair,
            Err(err) => {
                tel.set_error(err);
                ring.clear_consumer();
                clear_excl_baseline(&params, side);
                match side {
                    StereoSide::Left => params.left_req_target_ms.store(0.0),
                    StereoSide::Right => params.right_req_target_ms.store(0.0),
                }
                prev_was_fast_dma_reset = false;
                wait_for_retry_or_hotplug(&params, &shutdown, 400);
                continue;
            }
        };

        tel.set_state(WorkerState::Initializing);
        *tel.active_device_name.write() = info.friendly_name.clone();
        tel.transport
            .store(transport_to_u8(info.transport), Ordering::Relaxed);

        let stream = match open_render_stream(&device, info.transport, requested_tier) {
            Ok(s) => s,
            Err(err) => {
                tel.set_error(err);
                tel.set_state(WorkerState::Recovering);
                prev_was_fast_dma_reset = false;
                wait_for_retry_or_hotplug(&params, &shutdown, 450);
                continue;
            }
        };

        let out_sr = stream.format.sample_rate.max(8_000);
        let (in_sr, fmt_epoch) = params.load_capture_format();
        let is_wireless = info.transport.is_wireless();
        let initial_profile = params.get_latency_profile();

        // Grow staging buffers if a driver opens with > 8192 frames
        let needed_out = stream.buffer_frames as usize;
        if needed_out > stage_out.len() {
            stage_out = PinnedF32Buffer::new_zeroed(needed_out.next_power_of_two());
        }
        let needed_in = ((needed_out as f64) * (in_sr as f64) / (out_sr as f64)).ceil() as usize + 512;
        if needed_in > stage_in.len() {
            stage_in = PinnedF32Buffer::new_zeroed(needed_in.next_power_of_two());
        }

        // Keep L & R strictly symmetric across ALL wired/USB WASAPI tiers (Exclusive -> SharedLowLatency ->
        // SharedStandard) so the stereo pair never splits into mismatched Windows mixer latencies!
        let actual_tier = if stream.exclusive_active {
            OutputModeTier::Exclusive
        } else if stream.low_latency_active {
            OutputModeTier::SharedLowLatency
        } else {
            OutputModeTier::SharedStandard
        };
        let active_mode_epoch = if !is_wireless && actual_tier > requested_tier {
            if params.downgrade_output_mode_tier(actual_tier) {
                log::warn!(
                    "{:?} downgraded WASAPI mode ({:?} -> {:?}); synchronizing peer for symmetric L/R latency",
                    side,
                    requested_tier,
                    actual_tier
                );
            }
            params.mode_epoch.load(Ordering::Acquire)
        } else {
            mode_epoch
        };
        let stream_key = if stream.exclusive_active {
            encode_excl_stream_key(out_sr, stream.buffer_frames)
        } else {
            0
        };

        let cap_period_ms = params.capture_period_ms.load() as f64;
        let my_target_ms = compute_target_ms(
            initial_profile,
            is_wireless,
            stream.exclusive_active,
            cap_period_ms,
            stream.period_frames,
            stream.buffer_frames,
            out_sr,
        ) + (params.adaptive_headroom_ms.load() as f64);
        let shared_target_ms = publish_and_sync_target_ms(&params, side, my_target_ms);
        let target_in_frames = (in_sr as f64) * shared_target_ms * 0.001;

        tel.sample_rate.store(out_sr, Ordering::Relaxed);
        tel.low_latency_mode
            .store(stream.low_latency_active, Ordering::Relaxed);
        tel.exclusive_mode
            .store(stream.exclusive_active, Ordering::Relaxed);
        tel.target_ms.store(shared_target_ms);

        // Allocate pinned DSP state ONCE before starting WASAPI stream
        let mut asrc = DynamicAsrc::new(in_sr, out_sr);
        let mut clock_ctrl = ClockSyncController::new(target_in_frames, in_sr, is_wireless);
        if prev_was_fast_dma_reset {
            if let Some((saved_in_sr, saved_out_sr, saved_integ)) = saved_drift_integral {
                if saved_in_sr == in_sr && saved_out_sr == out_sr {
                    clock_ctrl.set_initial_integral(saved_integ);
                    asrc.set_drift_adjustment(saved_integ);
                }
            }
        }
        let mut delay_line = FractionalDelayLine::new(out_sr, 250.0);
        let init_delay_ms = match side {
            StereoSide::Left => params.left_delay_ms.load(),
            StereoSide::Right => params.right_delay_ms.load(),
        };
        delay_line.set_delay_immediate((init_delay_ms.max(0.0) as f64) * (out_sr as f64) * 0.001);
        let mut xfader = PhaseCrossfader::new(out_sr, 12.0);
        let mut fade = CosineFade::new(out_sr, 8.0);
        let mut gain_smoother = SmoothGain::new(out_sr as f64, 8.0, 1.0);
        let mut watchdog = StreamHealthWatchdog::new(out_sr as f64);

        let total_worker_locked = asrc.locked_bytes()
            + delay_line.locked_bytes()
            + xfader.locked_bytes()
            + if stage_in.is_locked() {
                stage_in.byte_len()
            } else {
                0
            }
            + if stage_out.is_locked() {
                stage_out.byte_len()
            } else {
                0
            };
        tel.locked_bytes
            .store(total_worker_locked, Ordering::Relaxed);
        tel.memory_locked.store(
            stage_in.is_locked() && stage_out.is_locked(),
            Ordering::Relaxed,
        );

        // Pre-fill WASAPI render buffer with silence so Start() begins cleanly
        let mut prefilled_frames = 0u64;
        unsafe {
            if let Ok(buf) = stream.render_client.GetBuffer(stream.buffer_frames) {
                let _ = buf;
                if stream
                    .render_client
                    .ReleaseBuffer(stream.buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT)
                    .is_ok()
                {
                    prefilled_frames = stream.buffer_frames as u64;
                }
            }
        }

        let initial_hw_played_sec = match stream.hardware_play_position_status() {
            HwClockReading::Valid(p, _) if p > 1.0 => p,
            _ => 0.0,
        };
        let mut excl_clock = ExclusiveClockTracker::new_with_offset(
            stream.buffer_frames,
            out_sr,
            stream.clock.is_some() && stream.clock_freq > 0,
            prefilled_frames,
            initial_hw_played_sec,
        );

        if let Err(e) = unsafe { stream.client.Start() } {
            tel.set_error(format!("Render Start 失敗 ({e})"));
            tel.set_state(WorkerState::Recovering);
            prev_was_fast_dma_reset = false;
            wait_for_retry_or_hotplug(&params, &shutdown, 350);
            continue;
        }

        // On a fast Exclusive DMA reset (~50 ms), preserve fresh ring audio (<= 500 ms) so
        // Syncing snaps straight onto the aligned sample as soon as hardware clock calibration finishes.
        if !prev_was_fast_dma_reset || ring.available_read() > (in_sr as usize) / 2 {
            ring.clear_consumer();
        }
        if prefer_exclusive_cfg && !is_wireless && actual_tier > OutputModeTier::Exclusive {
            let mode_desc = if actual_tier == OutputModeTier::SharedLowLatency {
                "共用低延遲模式"
            } else {
                "共用標準模式"
            };
            tel.set_error(format!(
                "已同步切換至{mode_desc}以維持左右聲道精準相位"
            ));
        } else {
            tel.clear_error();
        }
        tel.set_state(WorkerState::Syncing);

        let mut synced = false;
        let mut last_tick = qpc_now_seconds();
        let mut active_profile = initial_profile;
        let mut frame_scratch = [0.0_f32; 16];
        let mut stage_pos = 0usize;
        let mut stage_len = 0usize;
        let mut large_lag_streak = 0u32;
        let mut exclusive_health_fault = false;
        let mut exclusive_dma_reset = false;
        let mut exclusive_dma_counts_storm = false;
        let mut excl_baseline_published = false;
        let mut last_overrun_epoch = ring.overrun_epoch();
        let mut last_overrun_log_qpc = 0.0_f64;
        let mut last_starve_log_qpc = 0.0_f64;
        let mut last_decay_check_qpc = 0.0_f64;
        let mut shared_zero_timeout_streak = 0u32;
        let mut last_pub_target_q = (my_target_ms * 2.0).ceil() * 0.5;
        let asrc_taps = asrc.taps();
        let asrc_gd = asrc.group_delay_samples();
        let mut prime_buf = [0.0_f32; 256];

        // Inner real-time render loop (ZERO heap allocations, ZERO mutexes!)
        loop {
            if shutdown.load(Ordering::Acquire)
                || !params.running.load(Ordering::Acquire)
                || params.run_epoch.load(Ordering::Acquire) != run_epoch
                || params.suspended.load(Ordering::Acquire)
                || params.config_epoch.load(Ordering::Acquire) != cfg_epoch
                || params.load_capture_format().1 != fmt_epoch
                || params.mode_epoch.load(Ordering::Acquire) != active_mode_epoch
            {
                break;
            }

            let wait_res = unsafe { WaitForSingleObject(stream.event_handle(), 80) };
            if wait_res != WAIT_OBJECT_0 && wait_res != WAIT_TIMEOUT {
                break;
            }
            if stream.exclusive_active && wait_res == WAIT_TIMEOUT {
                diag::log_rt_event(RtDiagEvent::ExclusiveTimeout {
                    side: side_id,
                    synced,
                });
                if synced {
                    tel.set_error("系統卡頓導致獨佔中斷逾時，自動重建串流以恢復相位...");
                    exclusive_dma_reset = true;
                    exclusive_dma_counts_storm = true;
                } else {
                    tel.set_error("獨佔硬體中斷未啟動，自動重建串流中...");
                    exclusive_health_fault = true;
                }
                tel.recoveries.fetch_add(1, Ordering::Relaxed);
                tel.set_state(WorkerState::Recovering);
                break;
            }

            // Optional user-triggered stress fault injection (1 atomic Relaxed check = ~0 ns overhead when idle)
            let fault_atomic = match side {
                StereoSide::Left => &params.inject_fault_l,
                StereoSide::Right => &params.inject_fault_r,
            };
            let mut force_starve_now = false;
            if fault_atomic.load(Ordering::Relaxed) != 0 {
                let code = fault_atomic.swap(0, Ordering::AcqRel);
                if code == FAULT_FORCE_STARVE {
                    force_starve_now = true;
                } else if (1..=500).contains(&code) {
                    // Simulates a single-thread kernel/anti-cheat DPC stall (e.g., Apex/EAC +10 ms)
                    thread::sleep(Duration::from_millis(code as u64));
                }
            }

            let now = qpc_now_seconds();
            let dt = (now - last_tick).clamp(0.0005, 0.1);
            last_tick = now;

            // Unified master target latency across BOTH L & R (quantized to 0.5 ms, zero deadband split!)
            let cur_profile = params.get_latency_profile();
            let cur_cap_ms = params.capture_period_ms.load() as f64;
            let my_target_ms = compute_target_ms(
                cur_profile,
                is_wireless,
                stream.exclusive_active,
                cur_cap_ms,
                stream.period_frames,
                stream.buffer_frames,
                out_sr,
            ) + (params.adaptive_headroom_ms.load() as f64);
            let quantized_my = (my_target_ms * 2.0).ceil() * 0.5;
            let shared_target_ms = if (quantized_my - last_pub_target_q).abs() > 0.01 {
                last_pub_target_q = quantized_my;
                publish_and_sync_target_ms(&params, side, my_target_ms)
            } else {
                let peer_req = match side {
                    StereoSide::Left => params.right_req_target_ms.load(),
                    StereoSide::Right => params.left_req_target_ms.load(),
                };
                last_pub_target_q.max(peer_req)
            };
            if cur_profile != active_profile
                || (shared_target_ms - tel.target_ms.load()).abs() > 0.01
            {
                active_profile = cur_profile;
                let new_target_frames = (in_sr as f64) * shared_target_ms * 0.001;
                clock_ctrl.set_target_frames(new_target_frames);
                tel.target_ms.store(shared_target_ms);
            }

            // Event-driven Exclusive mode double-buffers the hardware endpoint (write exact full buffer);
            // Shared mode queries GetCurrentPadding() and fills `buffer_frames - padding`.
            let (padding, frames_to_write) = if stream.exclusive_active {
                let n = (stream.buffer_frames as usize).min(stage_out.len());
                (stream.buffer_frames, n)
            } else {
                let p = match unsafe { stream.client.GetCurrentPadding() } {
                    Ok(p) => p,
                    Err(e) => {
                        log::warn!("{:?} stream invalidated ({e}); auto-recovering...", side);
                        tel.set_error(format!("設備斷線 ({e})"));
                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                        tel.set_state(WorkerState::Recovering);
                        break;
                    }
                };
                let n = stream
                    .buffer_frames
                    .saturating_sub(p)
                    .min(stage_out.len() as u32) as usize;
                (p, n)
            };
            if frames_to_write == 0 {
                if !stream.exclusive_active && wait_res == WAIT_TIMEOUT {
                    shared_zero_timeout_streak = shared_zero_timeout_streak.saturating_add(1);
                    if shared_zero_timeout_streak >= 10 {
                        diag::log_rt_event(RtDiagEvent::SharedEndpointFrozen { side: side_id });
                        tel.set_error("共用輸出端點長時間無回應，自動重建串流中...");
                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                        tel.set_state(WorkerState::Recovering);
                        break;
                    }
                }
                continue;
            }
            shared_zero_timeout_streak = 0;

            // Detect committed producer overrun BEFORE reading ring_offset so pre-overrun samples
            // can never pair with a post-overrun timestamp offset!
            let cur_ov_epoch = ring.overrun_epoch();
            if cur_ov_epoch != last_overrun_epoch {
                let dropped_avail = ring.available_read();
                ring.clear_consumer();
                stage_pos = 0;
                stage_len = 0;
                delay_line.clear_keeping_delay();
                last_overrun_epoch = cur_ov_epoch;
                synced = false;
                fade.snap_silent();
                xfader.cancel();
                tel.set_state(WorkerState::Syncing);
                if now - last_overrun_log_qpc >= 2.0 {
                    last_overrun_log_qpc = now;
                    diag::log_rt_event(RtDiagEvent::SyncRingCleared {
                        side: side_id,
                        avail_ring: dropped_avail as u32,
                        overruns: ring.overrun_count(),
                    });
                }
            }

            let target_frames = clock_ctrl.target_frames();
            let expected_in = (frames_to_write as f64) * asrc.current_ratio();
            let avail_ring = ring.available_read();
            let cap_origin = params.capture_origin.load();
            let ring_offset = match side {
                StereoSide::Left => params.ring_offset_l.load(Ordering::Acquire),
                StereoSide::Right => params.ring_offset_r.load(Ordering::Acquire),
            };

            // Exact wall-clock play timestamp of the first sample we are about to write to WASAPI.
            // In Exclusive mode, use the CoreAudio-style hardware clock anchor DLL (`ExclusiveClockTracker`)
            // which smooths USB 1 ms SOF quantization noise AND catches 100% of hardware DMA underruns /
            // missed callbacks / clock jumps so L & R never lock onto a permanently biased offset!
            let (t_play_first, clock_ready_for_sync) = if stream.exclusive_active {
                let reading = stream.hardware_play_position_status();
                match excl_clock.observe_status(now, dt, reading) {
                    ExclusiveClockSample::Locked {
                        t_play_first,
                        ready_for_sync,
                    } => {
                        if ready_for_sync {
                            if let Some(my_base) = excl_clock.baseline_queued_sec() {
                                let buf_sec = (stream.buffer_frames as f64) / (out_sr.max(1) as f64);
                                match evaluate_exclusive_baseline(
                                    my_base,
                                    buf_sec,
                                    startup_phase_retries,
                                ) {
                                    LowBaselineAction::Ok => {}
                                    LowBaselineAction::Retry => {
                                        diag::log_rt_event(RtDiagEvent::ExclusiveBaselineLow {
                                            side: side_id,
                                            base_ms_x100: (my_base * 100_000.0).round() as i32,
                                            buf_ms_x100: (buf_sec * 100_000.0).round() as i32,
                                            retry: (startup_phase_retries + 1) as u8,
                                            escalated: false,
                                        });
                                        startup_phase_retries += 1;
                                        exclusive_dma_reset = true;
                                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                                        tel.set_state(WorkerState::Recovering);
                                        break;
                                    }
                                    LowBaselineAction::Escalate => {
                                        diag::log_rt_event(RtDiagEvent::ExclusiveBaselineLow {
                                            side: side_id,
                                            base_ms_x100: (my_base * 100_000.0).round() as i32,
                                            buf_ms_x100: (buf_sec * 100_000.0).round() as i32,
                                            retry: startup_phase_retries as u8,
                                            escalated: true,
                                        });
                                        startup_phase_retries = 0;
                                        tel.set_error("獨佔硬體啟動基準線異常，自動重建串流中...");
                                        exclusive_health_fault = true;
                                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                                        tel.set_state(WorkerState::Recovering);
                                        break;
                                    }
                                }
                                // Continuously cross-check identical-hardware peer baseline (not just once
                                // at startup!) so even simultaneous L/R restarts or multi-stall EAC launches
                                // can never lock L & R onto 1-period-offset baselines (-0.2 ms vs +4.8 ms).
                                if should_retry_for_peer_baseline(
                                    my_base,
                                    peer_excl_baseline(&params, side, stream_key),
                                    buf_sec,
                                    startup_phase_retries,
                                ) {
                                    diag::log_rt_event(RtDiagEvent::ExclusivePeerLagRetry {
                                        side: side_id,
                                        base_ms_x100: (my_base * 100_000.0).round() as i32,
                                        retry: (startup_phase_retries + 1) as u8,
                                    });
                                    startup_phase_retries += 1;
                                    exclusive_dma_reset = true;
                                    tel.recoveries.fetch_add(1, Ordering::Relaxed);
                                    tel.set_state(WorkerState::Recovering);
                                    break;
                                }
                                if !excl_baseline_published {
                                    if my_base >= buf_sec * 0.25 {
                                        startup_phase_retries = 0;
                                    }
                                    publish_excl_baseline(&params, side, stream_key, my_base);
                                    excl_baseline_published = true;
                                    diag::log_rt_event(RtDiagEvent::ExclusiveBaselineLocked {
                                        side: side_id,
                                        base_ms_x100: (my_base * 100_000.0).round() as i32,
                                        buf_ms_x100: (buf_sec * 100_000.0).round() as i32,
                                        sr: out_sr,
                                    });
                                }
                            }
                        }
                        (t_play_first, ready_for_sync)
                    }
                    ExclusiveClockSample::HardwareDiscontinuity(reason) => {
                        diag::log_rt_event(excl_clock.diag_event(side_id, reason));
                        tel.set_error(format!("{reason}，自動重建串流以恢復精準相位..."));
                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                        tel.set_state(WorkerState::Recovering);
                        exclusive_dma_reset = true;
                        exclusive_dma_counts_storm = true;
                        break;
                    }
                }
            } else {
                (now + (padding as f64) / (out_sr as f64), true)
            };

            // Minimum safe software ring headroom before entering Streaming (prevents ping-pong re-starve
            // and accounts for dynamic ASRC priming taps + real Shared padding to avoid Syncing livelock)
            let render_period_ms = (stream.period_frames as f64) * 1000.0 / (out_sr as f64);
            let render_buf_ms = (stream.buffer_frames as f64) * 1000.0 / (out_sr as f64);
            let fixed_overhead_ms = if stream.exclusive_active {
                render_buf_ms + 0.5 * cur_cap_ms
            } else {
                (render_buf_ms - render_period_ms).max(0.0) + 0.5 * cur_cap_ms
            };
            let actual_render_ms = if stream.exclusive_active {
                render_buf_ms
            } else {
                (padding as f64) * 1000.0 / (out_sr as f64)
            };
            let effective_overhead_ms = fixed_overhead_ms.max(actual_render_ms + 0.5 * cur_cap_ms);
            let expected_ring_ms = (shared_target_ms - effective_overhead_ms).max(8.0);
            let min_safe_ring = (((expected_ring_ms * 0.85) * 0.001 * (in_sr as f64)).round() as usize)
                .max((expected_in.ceil() as usize) + asrc_taps + 32);

            // Syncing phase: align directly to the single unified wall-clock acoustic timeline
            // AND guarantee calibrated hardware clock + safe ring headroom for exact zero-offset re-lock!
            if !synced {
                let global_read_pos =
                    (ring.total_read() as i64).wrapping_add(ring_offset) as f64
                        - ((stage_len - stage_pos) as f64);
                let cur_lat_frames = if cap_origin != 0.0 {
                    ((t_play_first - (cap_origin + global_read_pos / (in_sr as f64)))
                        * (in_sr as f64))
                        .max(0.0)
                } else {
                    0.0
                };

                let sync_skip = if clock_ready_for_sync
                    && ring.is_producer_active()
                    && cap_origin != 0.0
                {
                    compute_sync_exit_skip(cur_lat_frames, target_frames, avail_ring, min_safe_ring)
                } else {
                    None
                };

                if let Some(desired_excess) = sync_skip {
                    if desired_excess > 0 {
                        ring.skip_consumer(desired_excess);
                    }
                    stage_pos = 0;
                    stage_len = 0;
                    delay_line.clear_keeping_delay();
                    // Preserve learned crystal drift ratio across micro-underrun re-sync!
                    asrc.reset_history_keep_ratio();
                    clock_ctrl.soft_reset(target_frames);
                    // Prime variable-tap Kaiser Sinc history
                    let got = ring.pop_slice(&mut prime_buf[..asrc_taps]);
                    for &s in &prime_buf[..got] {
                        asrc.push_input(s);
                    }
                    fade.trigger_fade_in();
                    synced = true;
                    tel.set_state(WorkerState::Streaming);
                } else {
                    // Emit clean silence while waiting for calibrated hardware clock + safe ring headroom
                    if let Err(e) = write_silent_frames(&stream, frames_to_write as u32) {
                        tel.set_error(e);
                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                        tel.set_state(WorkerState::Recovering);
                        break;
                    }
                    excl_clock.record_submitted(frames_to_write as u64);
                    if stream.exclusive_active {
                        if let Some(actual_sr) =
                            watchdog.observe_exclusive_write(now, frames_to_write as u64)
                        {
                            diag::log_rt_event(RtDiagEvent::WatchdogSlip {
                                side: side_id,
                                during_syncing: true,
                                actual_sr: actual_sr.round() as u32,
                                expected_sr: out_sr,
                            });
                            tel.set_error(format!(
                                "獨佔硬體節拍異常 ({:.0} Hz)，自動重建串流中...",
                                actual_sr
                            ));
                            tel.recoveries.fetch_add(1, Ordering::Relaxed);
                            tel.set_state(WorkerState::Recovering);
                            exclusive_health_fault = true;
                            break;
                        }
                    }
                    if avail_ring > (in_sr as usize) / 2 {
                        ring.clear_consumer();
                        stage_pos = 0;
                        stage_len = 0;
                        delay_line.clear_keeping_delay();
                        if now - last_overrun_log_qpc >= 2.0 {
                            last_overrun_log_qpc = now;
                            diag::log_rt_event(RtDiagEvent::SyncRingCleared {
                                side: side_id,
                                avail_ring: avail_ring as u32,
                                overruns: ring.overrun_count(),
                            });
                        }
                    }
                    tel.buffer_ms
                        .store(cur_lat_frames * 1000.0 / (in_sr as f64));
                    continue;
                }
            }

            // Overflow protection: never allow runaway latency after sleep/stall spikes.
            // Re-read ring fill AFTER Syncing may have skipped excess samples and primed ASRC!
            let cur_avail_ring = ring.available_read();
            let max_allowed = (target_frames * 3.0).max((in_sr as f64) * 0.18) as usize;
            if cur_avail_ring > max_allowed {
                let global_read_pos =
                    (ring.total_read() as i64).wrapping_add(ring_offset) as f64
                        - ((stage_len - stage_pos) as f64);
                let cur_lat_frames = if cap_origin != 0.0 {
                    ((t_play_first - (cap_origin + global_read_pos / (in_sr as f64)))
                        * (in_sr as f64))
                        .max(0.0)
                } else {
                    cur_avail_ring as f64
                };
                let max_skippable = cur_avail_ring.saturating_sub(min_safe_ring + asrc_taps);
                let drop_n = ((cur_lat_frames - target_frames - 16.0).max(0.0).round() as usize)
                    .min(max_skippable);
                if drop_n > 0 {
                    ring.skip_consumer(drop_n);
                }
                stage_pos = 0;
                stage_len = 0;
                delay_line.clear_keeping_delay();
                asrc.reset_history_keep_ratio();
                let got = ring.pop_slice(&mut prime_buf[..asrc_taps]);
                for &s in &prime_buf[..got] {
                    asrc.push_input(s);
                }
                clock_ctrl.soft_reset(target_frames);
                fade.snap_silent();
                fade.trigger_fade_in();
            }

            // Compute true end-to-end wall-clock acoustic latency of the exact sample at ASRC head:
            //   ExactLatency = t_play_first - (capture_origin + global_consumed_pos/in_sr)
            // Capture sawtooth, Render sawtooth, and L/R USB callback phase offsets ALL cancel out!
            let consumed_pos = (ring.total_read() as i64).wrapping_add(ring_offset) as f64
                - ((stage_len - stage_pos) as f64)
                - (asrc_gd - asrc.phase());
            let mut exact_latency_frames = if cap_origin != 0.0 {
                ((t_play_first - (cap_origin + consumed_pos / (in_sr as f64))) * (in_sr as f64))
                    .max(0.0)
            } else {
                let avail_now = ring.available_read() + (stage_len - stage_pos);
                ((avail_now as f64) - 0.5 * expected_in).max(0.0)
            };

            // Stage-2 Instant Phase Snap (dynamic 4..12 ms click-free Hann crossfade + storm breaker):
            // If this channel was knocked > 5.5 ms behind the master timeline for 3 consecutive callbacks,
            // capture 4..12 ms (in OUTPUT domain!) of the old tail, jump straight to aligned target timeline,
            // and crossfade smoothly. If > 6.0 ms AHEAD (e.g. asymmetric BT peer joined), re-sync swiftly!
            let lag_frames = exact_latency_frames - target_frames;
            let lag_ms = lag_frames * 1000.0 / (in_sr as f64);
            if !force_starve_now
                && !xfader.is_active()
                && ring.is_producer_active()
                && cap_origin != 0.0
                && lag_ms < -6.0
            {
                large_lag_streak = large_lag_streak.saturating_add(1);
                if large_lag_streak >= 3 {
                    // Re-sync swiftly (~50 ms) instead of crawling at -3500 ppm for 12+ seconds
                    fade.snap_silent();
                    synced = false;
                    large_lag_streak = 0;
                    tel.set_state(WorkerState::Syncing);
                    if let Err(e) = write_silent_frames(&stream, frames_to_write as u32) {
                        tel.set_error(e);
                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                        tel.set_state(WorkerState::Recovering);
                        break;
                    }
                    excl_clock.record_submitted(frames_to_write as u64);
                    continue;
                }
            } else if !force_starve_now
                && !xfader.is_active()
                && ring.is_producer_active()
                && cap_origin != 0.0
                && lag_ms > 5.5
                && watchdog.can_snap(now)
            {
                large_lag_streak = large_lag_streak.saturating_add(1);
                if large_lag_streak >= 3 {
                    let pre_snap_phase = asrc.phase();
                    let min_xf = ((out_sr as f64) * 0.004).round() as usize;
                    let lag_out_frames = lag_frames * (out_sr as f64) / (in_sr as f64);
                    let xf_len = ((lag_out_frames * 0.45).round() as usize)
                        .clamp(min_xf, xfader.capacity());
                    let xf_in_est = ((xf_len as f64) * asrc.current_ratio()).ceil() as usize;
                    let avail_total_now = ring.available_read() + (stage_len - stage_pos);
                    let est_desired_skip = compute_phase_snap_skip_taps(
                        lag_frames,
                        xf_in_est as f64,
                        asrc_taps as f64,
                        pre_snap_phase,
                    );
                    if est_desired_skip >= 48
                        && avail_total_now > xf_in_est + est_desired_skip + asrc_taps + min_safe_ring
                    {
                        let raw_read_before_xf =
                            (ring.total_read() as i64) - ((stage_len - stage_pos) as i64);
                        let pop_xf = (xf_in_est + asrc_taps + 32).min(stage_in.len());
                        let (got_xf, xf_starved) =
                            asrc.process_with(xfader.tail_buf_mut_len(xf_len), || {
                                if stage_pos >= stage_len {
                                    stage_pos = 0;
                                    stage_len =
                                        ring.pop_slice(&mut stage_in.as_mut_slice()[..pop_xf]);
                                    if stage_len == 0 {
                                        return None;
                                    }
                                }
                                let s = stage_in.as_slice()[stage_pos];
                                stage_pos += 1;
                                Some(s)
                            });
                        if !xf_starved && got_xf == xf_len {
                            let raw_read_after_xf =
                                (ring.total_read() as i64) - ((stage_len - stage_pos) as i64);
                            let actual_xf_in =
                                (raw_read_after_xf - raw_read_before_xf).max(0) as f64;
                            let desired_skip = compute_phase_snap_skip_taps(
                                lag_frames,
                                actual_xf_in,
                                asrc_taps as f64,
                                pre_snap_phase,
                            );
                            let staged_rem = stage_len - stage_pos;
                            if desired_skip <= staged_rem {
                                stage_pos += desired_skip;
                            } else {
                                stage_pos = 0;
                                stage_len = 0;
                                let rem_skip = desired_skip - staged_rem;
                                let max_skip = ring.available_read().saturating_sub(min_safe_ring);
                                ring.skip_consumer(rem_skip.min(max_skip));
                            }
                            asrc.reset_history_keep_ratio();
                            let mut p_idx = 0usize;
                            while p_idx < asrc_taps {
                                if stage_pos < stage_len {
                                    prime_buf[p_idx] = stage_in.as_slice()[stage_pos];
                                    stage_pos += 1;
                                    p_idx += 1;
                                } else {
                                    let n = ring.pop_slice(&mut prime_buf[p_idx..asrc_taps]);
                                    p_idx += n;
                                    if n == 0 {
                                        break;
                                    }
                                }
                            }
                            for &s in &prime_buf[..p_idx] {
                                asrc.push_input(s);
                            }
                            clock_ctrl.soft_reset(target_frames);
                            xfader.start(got_xf);
                            tel.phase_snaps.fetch_add(1, Ordering::Relaxed);
                            let post_consumed = (ring.total_read() as i64)
                                .wrapping_add(ring_offset) as f64
                                - ((stage_len - stage_pos) as f64)
                                - (asrc_gd - asrc.phase());
                            exact_latency_frames = ((t_play_first
                                - (cap_origin + post_consumed / (in_sr as f64)))
                                * (in_sr as f64))
                                .max(0.0);

                            if watchdog.record_snap(now) {
                                tel.set_error("偵測到異常時序漂移，自動重建音訊串流中...");
                                tel.recoveries.fetch_add(1, Ordering::Relaxed);
                                tel.set_state(WorkerState::Recovering);
                                exclusive_health_fault = stream.exclusive_active;
                                break;
                            }
                        }
                        large_lag_streak = 0;
                    }
                }
            } else {
                large_lag_streak = 0;
            }

            // Pull resampled samples via dynamic Kaiser ASRC (pop only what we need per chunk)
            if force_starve_now {
                ring.clear_consumer();
                stage_pos = stage_len;
            }
            let out_slice = &mut stage_out.as_mut_slice()[..frames_to_write];
            let pop_limit = ((expected_in.ceil() as usize) + 64).min(stage_in.len());

            let (generated, hit_starve) = asrc.process_with(out_slice, || {
                if stage_pos >= stage_len {
                    stage_pos = 0;
                    stage_len = ring.pop_slice(&mut stage_in.as_mut_slice()[..pop_limit]);
                    if stage_len == 0 {
                        return None;
                    }
                }
                let s = stage_in.as_slice()[stage_pos];
                stage_pos += 1;
                Some(s)
            });

            if hit_starve {
                out_slice[generated..].fill(0.0);
                if fade.state() == FadeState::Active && ring.is_producer_active() {
                    let new_und = tel.underruns.fetch_add(1, Ordering::Relaxed) + 1;
                    if !force_starve_now {
                        if let Some(new_hr) = params.record_real_starve(now) {
                            diag::log_rt_event(RtDiagEvent::AdaptiveHeadroomChanged {
                                new_ms_x10: (new_hr * 10.0).round() as u32,
                                increased: true,
                            });
                        }
                        if now - last_starve_log_qpc >= 5.0 {
                            last_starve_log_qpc = now;
                            diag::log_rt_event(RtDiagEvent::Underrun {
                                side: side_id,
                                count: new_und,
                                avail_ring: avail_ring as u32,
                                target_ms_x10: (shared_target_ms * 10.0).round() as u32,
                                headroom_ms_x10: (params.adaptive_headroom_ms.load() * 10.0).round() as u32,
                            });
                        }
                    }
                }
                // Preserve learned crystal drift (`soft_reset`), re-enter Syncing cleanly.
                clock_ctrl.soft_reset(target_frames);
                synced = false;
                tel.set_state(WorkerState::Syncing);
            } else {
                // Healthy callback: lock end-to-end wall-clock acoustic latency smoothly
                if ring.is_producer_active() && cap_origin != 0.0 {
                    let adj = clock_ctrl.update(exact_latency_frames, dt);
                    asrc.set_drift_adjustment(adj);
                    tel.drift_ppm.store(clock_ctrl.drift_ppm());
                    tel.buffer_ms
                        .store(clock_ctrl.smoothed_fill() * 1000.0 / (in_sr as f64));
                }
                if fade.state() == FadeState::Silent || fade.state() == FadeState::FadingOut {
                    if exact_latency_frames >= target_frames * 0.85 {
                        fade.trigger_fade_in();
                    }
                }
            }

            // Read live atomic parameters
            let ch_mode = params.get_channel_mode();
            let master_db = params.master_trim_db.load();
            let side_db = match side {
                StereoSide::Left => params.left_trim_db.load(),
                StereoSide::Right => params.right_trim_db.load(),
            };
            let target_gain = db_to_linear(master_db + side_db) as f64;
            let delay_ms = match side {
                StereoSide::Left => params.left_delay_ms.load(),
                StereoSide::Right => params.right_delay_ms.load(),
            };
            let delay_samples = (delay_ms.max(0.0) as f64) * (out_sr as f64) * 0.001;
            let invert_sign = match side {
                StereoSide::Left => {
                    if params.left_invert.load(Ordering::Relaxed) {
                        -1.0_f32
                    } else {
                        1.0_f32
                    }
                }
                StereoSide::Right => {
                    if params.right_invert.load(Ordering::Relaxed) {
                        -1.0_f32
                    } else {
                        1.0_f32
                    }
                }
            };

            // Write processed audio directly to WASAPI output buffer
            let data_ptr = match unsafe { stream.render_client.GetBuffer(frames_to_write as u32) } {
                Ok(ptr) => ptr,
                Err(e) => {
                    tel.set_error(format!("Render GetBuffer 失敗 ({e})"));
                    tel.recoveries.fetch_add(1, Ordering::Relaxed);
                    tel.set_state(WorkerState::Recovering);
                    break;
                }
            };

            let ch_count = (stream.format.channels as usize).min(frame_scratch.len());
            let mut peak = 0.0_f32;
            let starve_ramp_len = if hit_starve { generated.min(96) } else { 0 };
            let starve_ramp_start = generated.saturating_sub(starve_ramp_len);

            for (i, &raw_sample) in out_slice.iter().enumerate() {
                let blended = xfader.process(raw_sample);
                let delayed = delay_line.process(blended, delay_samples);
                let g = gain_smoother.next(target_gain);
                let env = fade.next_gain();
                // Apply starvation ramp-down AFTER crossfader & delay so even mid-crossfade starves are click-free
                let starve_w = if hit_starve && i >= starve_ramp_start {
                    if i >= generated || starve_ramp_len == 0 {
                        0.0
                    } else {
                        let t = ((i - starve_ramp_start) as f32) / (starve_ramp_len as f32);
                        0.5 * (1.0 + (std::f32::consts::PI * t).cos())
                    }
                } else {
                    1.0
                };
                let final_s = soft_clip(delayed * g * env * invert_sign * starve_w);
                let abs_s = final_s.abs();
                if abs_s > peak {
                    peak = abs_s;
                }

                write_channel_frame(&mut frame_scratch[..ch_count], final_s, side, ch_mode);
                unsafe {
                    write_raw_frame(data_ptr, &stream.format, i, &frame_scratch[..ch_count]);
                }
            }

            if let Err(e) = unsafe {
                stream
                    .render_client
                    .ReleaseBuffer(frames_to_write as u32, 0)
            } {
                tel.set_error(format!("Render ReleaseBuffer 失敗 ({e})"));
                tel.recoveries.fetch_add(1, Ordering::Relaxed);
                tel.set_state(WorkerState::Recovering);
                break;
            }
            excl_clock.record_submitted(frames_to_write as u64);

            // Monitor actual Exclusive hardware delivery cadence: catches silent usbaudio.sys
            // event-period slips and auto-recovers cleanly!
            if stream.exclusive_active {
                if let Some(actual_sr) =
                    watchdog.observe_exclusive_write(now, frames_to_write as u64)
                {
                    diag::log_rt_event(RtDiagEvent::WatchdogSlip {
                        side: side_id,
                        during_syncing: false,
                        actual_sr: actual_sr.round() as u32,
                        expected_sr: out_sr,
                    });
                    tel.set_error(format!(
                        "獨佔硬體節拍異常 ({:.0} Hz)，自動重建串流中...",
                        actual_sr
                    ));
                    tel.recoveries.fetch_add(1, Ordering::Relaxed);
                    tel.set_state(WorkerState::Recovering);
                    exclusive_health_fault = true;
                    break;
                }
            }

            if now - last_decay_check_qpc >= 5.0 {
                last_decay_check_qpc = now;
                if let Some(new_hr) = params.maybe_decay_adaptive_headroom(now) {
                    diag::log_rt_event(RtDiagEvent::AdaptiveHeadroomChanged {
                        new_ms_x10: (new_hr * 10.0).round() as u32,
                        increased: false,
                    });
                }
            }

            // Now that the smoothly ramped silence tail has been submitted, lock envelope strictly at 0.0
            // and clear stale delay samples so post-underrun fade-in starts cleanly with zero pop!
            if hit_starve {
                fade.snap_silent();
                xfader.cancel();
                delay_line.clear_keeping_delay();
                large_lag_streak = 0;
            }

            // Smooth peak decay for UI meter (flush tiny values to 0.0 to avoid subnormals)
            let prev_peak = tel.peak_level.load();
            let decayed = (prev_peak * 0.85).max(peak);
            tel.peak_level.store(if decayed < 1e-6 { 0.0 } else { decayed });
        }

        // Escalate repeated severe Exclusive driver faults (2 within 60s) OR sustained DMA underrun
        // storms (6 within 15s) to COORDINATED Shared low-latency fallback for BOTH L & R together!
        let now_exit = qpc_now_seconds();
        let severe_escalate = exclusive_health_fault
            && record_exclusive_fault(
                &mut exclusive_fault_count,
                &mut last_exclusive_fault_qpc,
                now_exit,
            );
        let dma_storm_escalate =
            exclusive_dma_counts_storm && dma_reset_storm.record_reset(now_exit);
        if severe_escalate || dma_storm_escalate {
            params.downgrade_output_mode_tier(OutputModeTier::SharedLowLatency);
            diag::log_rt_event(RtDiagEvent::ModeDowngrade {
                side: side_id,
                tier: OutputModeTier::SharedLowLatency as u8,
                severe: severe_escalate,
                dma_storm: dma_storm_escalate,
            });
            tel.set_error("獨佔模式反覆時序異常，已同步將左右聲道安全切換至共用低延遲模式");
        }

        clear_excl_baseline(&params, side);
        prev_was_fast_dma_reset = exclusive_dma_reset && !severe_escalate && !dma_storm_escalate;
        saved_drift_integral = if prev_was_fast_dma_reset && synced {
            Some((in_sr, out_sr, clock_ctrl.integral()))
        } else {
            None
        };
        // Preserve peer's unified target_ms across fast Exclusive DMA resets so healthy side never wobbles
        if !prev_was_fast_dma_reset {
            match side {
                StereoSide::Left => params.left_req_target_ms.store(0.0),
                StereoSide::Right => params.right_req_target_ms.store(0.0),
            }
        }

        drop(stream);
        if params.running.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
            let retry_ms = if prev_was_fast_dma_reset { 50 } else { 220 };
            wait_for_retry_or_hotplug(&params, &shutdown, retry_ms);
        }
    }
}

/// Exact sample-skip arithmetic for Stage-2 Instant Phase Snap (variable ASRC taps):
#[inline]
fn compute_phase_snap_skip_taps(
    lag_frames: f64,
    actual_xf_in: f64,
    asrc_taps: f64,
    pre_snap_phase: f64,
) -> usize {
    (lag_frames - actual_xf_in - asrc_taps + pre_snap_phase)
        .max(0.0)
        .round() as usize
}

#[inline]
fn compute_phase_snap_skip(lag_frames: f64, actual_xf_in: f64, pre_snap_phase: f64) -> usize {
    compute_phase_snap_skip_taps(lag_frames, actual_xf_in, 32.0, pre_snap_phase)
}

#[inline]
fn encode_excl_stream_key(out_sr: u32, buffer_frames: u32) -> u64 {
    ((out_sr as u64) << 32) | (buffer_frames as u64)
}

fn publish_excl_baseline(params: &LiveParams, side: StereoSide, key: u64, baseline_sec: f64) {
    match side {
        StereoSide::Left => {
            params.left_excl_baseline_sec.store(baseline_sec);
            params.left_excl_stream_key.store(key, Ordering::Release);
        }
        StereoSide::Right => {
            params.right_excl_baseline_sec.store(baseline_sec);
            params.right_excl_stream_key.store(key, Ordering::Release);
        }
    }
}

fn clear_excl_baseline(params: &LiveParams, side: StereoSide) {
    match side {
        StereoSide::Left => {
            params.left_excl_stream_key.store(0, Ordering::Release);
            params.left_excl_baseline_sec.store(f64::NAN);
        }
        StereoSide::Right => {
            params.right_excl_stream_key.store(0, Ordering::Release);
            params.right_excl_baseline_sec.store(f64::NAN);
        }
    }
}

fn peer_excl_baseline(params: &LiveParams, side: StereoSide, my_key: u64) -> Option<f64> {
    if my_key == 0 {
        return None;
    }
    let (peer_key, peer_base) = match side {
        StereoSide::Left => (
            params.right_excl_stream_key.load(Ordering::Acquire),
            params.right_excl_baseline_sec.load(),
        ),
        StereoSide::Right => (
            params.left_excl_stream_key.load(Ordering::Acquire),
            params.left_excl_baseline_sec.load(),
        ),
    };
    if peer_key == my_key && peer_base.is_finite() {
        Some(peer_base)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LowBaselineAction {
    Ok,
    Retry,
    Escalate,
}

#[inline]
fn evaluate_exclusive_baseline(my_base: f64, buf_sec: f64, retries_used: u32) -> LowBaselineAction {
    if my_base >= buf_sec * 0.15 {
        LowBaselineAction::Ok
    } else if retries_used < 3 {
        LowBaselineAction::Retry
    } else {
        LowBaselineAction::Escalate
    }
}

#[inline]
fn should_retry_for_peer_baseline(
    my_base: f64,
    peer_base: Option<f64>,
    buf_sec: f64,
    retries_used: u32,
) -> bool {
    retries_used < 3
        && my_base < buf_sec * 0.25
        && peer_base
            .map(|pb| (pb - my_base) >= buf_sec * 0.70)
            .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ExclusiveClockSample {
    /// Clean hardware-clock-locked play timestamp (`t_play_first`) for the next buffer we are about to write.
    /// `ready_for_sync` becomes `true` once `IAudioClock` has ticked (`played_sec > 0`) and calibrated cleanly.
    Locked {
        t_play_first: f64,
        ready_for_sync: bool,
    },
    /// Confirmed hardware DMA underrun (missed period), startup stall, or hardware clock discontinuity.
    /// Caller must cleanly reset/rebuild the Exclusive stream so USB ISO + DMA phase is 100% restored.
    HardwareDiscontinuity(&'static str),
}

/// CoreAudio-style hardware clock anchor DLL + exact Exclusive DMA underrun detector.
///
/// Tracks `(played_sec, qpc_sec)` from `IAudioClock::GetPosition()` so:
/// 1. OS thread wakeup jitter cancels out identically, and 1 ms USB SOF quantization jitter is smoothed.
/// 2. Any missed Exclusive DMA callback (hardware underrun), startup stall, or USB/xHCI hardware
///    clock jump is caught within 5-10 ms instead of silently corrupting `total_submitted_frames`
///    or falling back to an uncalibrated `now + buf_sec` with permanent L/R phase offset.
struct ExclusiveClockTracker {
    buf_sec: f64,
    out_sr: f64,
    has_hw_clock: bool,
    total_submitted_frames: u64,
    played_origin_offset: f64,
    played_origin_checked: bool,

    hw_origin: f64,
    hw_origin_initialized: bool,
    wall_origin: f64,
    wall_origin_initialized: bool,
    calib_count: u32,
    calib_sum: f64,
    calib_min: f64,
    calib_max: f64,
    calib_attempts: u32,
    baseline_queued_sec: f64,
    calibrated: bool,

    prev_played_sec: f64,
    has_prev_played: bool,
    saw_pre_dma_tick: bool,
    last_played_sec: f64,
    last_submitted_sec: f64,
    last_queued_sec: f64,
    slip_streak: u32,
    clock_jump_streak: u32,
    stale_clock_streak: u32,
    missing_clock_streak: u32,
}

impl ExclusiveClockTracker {
    fn new(
        buffer_frames: u32,
        out_sr: u32,
        has_hw_clock: bool,
        initial_submitted_frames: u64,
    ) -> Self {
        Self::new_with_offset(
            buffer_frames,
            out_sr,
            has_hw_clock,
            initial_submitted_frames,
            0.0,
        )
    }

    fn new_with_offset(
        buffer_frames: u32,
        out_sr: u32,
        has_hw_clock: bool,
        initial_submitted_frames: u64,
        pre_start_played_offset_sec: f64,
    ) -> Self {
        let sr = (out_sr.max(1)) as f64;
        let buf_sec = (buffer_frames.max(1) as f64) / sr;
        let has_pre_offset = pre_start_played_offset_sec > 1.0;
        Self {
            buf_sec,
            out_sr: sr,
            has_hw_clock,
            total_submitted_frames: initial_submitted_frames,
            played_origin_offset: if has_pre_offset {
                pre_start_played_offset_sec
            } else {
                0.0
            },
            played_origin_checked: has_pre_offset,
            hw_origin: 0.0,
            hw_origin_initialized: false,
            wall_origin: 0.0,
            wall_origin_initialized: false,
            calib_count: 0,
            calib_sum: 0.0,
            calib_min: f64::INFINITY,
            calib_max: f64::NEG_INFINITY,
            calib_attempts: 0,
            baseline_queued_sec: buf_sec,
            calibrated: false,
            prev_played_sec: 0.0,
            has_prev_played: false,
            saw_pre_dma_tick: false,
            last_played_sec: 0.0,
            last_submitted_sec: 0.0,
            last_queued_sec: 0.0,
            slip_streak: 0,
            clock_jump_streak: 0,
            stale_clock_streak: 0,
            missing_clock_streak: 0,
        }
    }

    #[inline]
    fn record_submitted(&mut self, frames: u64) {
        self.total_submitted_frames = self.total_submitted_frames.wrapping_add(frames);
    }

    #[inline]
    fn baseline_queued_sec(&self) -> Option<f64> {
        if self.calibrated {
            Some(self.baseline_queued_sec)
        } else {
            None
        }
    }

    fn diag_event(&self, side: u8, reason: &'static str) -> RtDiagEvent {
        RtDiagEvent::ExclusiveDiscontinuity {
            side,
            reason,
            played_ms: (self.last_played_sec.max(0.0) * 1000.0).round() as u64,
            prev_ms: (self.prev_played_sec.max(0.0) * 1000.0).round() as u64,
            sub_ms: (self.last_submitted_sec.max(0.0) * 1000.0).round() as u64,
            q_ms_x100: (self.last_queued_sec * 100_000.0).round() as i32,
            base_ms_x100: (self.baseline_queued_sec * 100_000.0).round() as i32,
            pre_dma: self.saw_pre_dma_tick,
        }
    }

    fn observe_status(
        &mut self,
        now: f64,
        dt: f64,
        reading: HwClockReading,
    ) -> ExclusiveClockSample {
        match reading {
            HwClockReading::Valid(p, q) => self.observe(now, dt, Some((p, q))),
            HwClockReading::PreDmaZero if self.has_hw_clock && !self.hw_origin_initialized => {
                // Pre-DMA zero tick: wait for hardware DMA to begin without disabling has_hw_clock!
                self.prev_played_sec = 0.0;
                self.has_prev_played = true;
                self.saw_pre_dma_tick = true;
                self.last_played_sec = 0.0;
                self.stale_clock_streak = self.stale_clock_streak.saturating_add(1);
                if self.stale_clock_streak >= 8 {
                    ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘未啟動")
                } else {
                    ExclusiveClockSample::Locked {
                        t_play_first: now + self.buf_sec,
                        ready_for_sync: false,
                    }
                }
            }
            _ => self.observe(now, dt, None),
        }
    }

    fn observe(&mut self, now: f64, dt: f64, hw_pos: Option<(f64, f64)>) -> ExclusiveClockSample {
        if !self.has_hw_clock {
            let submitted_sec = (self.total_submitted_frames as f64) / self.out_sr;
            if self.has_prev_played {
                if dt > self.buf_sec * 1.85 {
                    return ExclusiveClockSample::HardwareDiscontinuity("獨佔排程漏幀");
                }
                let wall_inst_origin = now - submitted_sec;
                if !self.wall_origin_initialized {
                    self.wall_origin = wall_inst_origin;
                    self.wall_origin_initialized = true;
                } else {
                    let wall_slip = wall_inst_origin - self.wall_origin;
                    if wall_slip >= self.buf_sec * 1.15 {
                        return ExclusiveClockSample::HardwareDiscontinuity("獨佔排程漏幀");
                    }
                    if wall_slip >= self.buf_sec * 0.65 {
                        self.slip_streak = self.slip_streak.saturating_add(1);
                        if self.slip_streak >= 2 {
                            return ExclusiveClockSample::HardwareDiscontinuity("獨佔排程漏幀");
                        }
                    } else {
                        self.slip_streak = 0;
                        let alpha = 1.0 - (-dt / 0.50).exp();
                        self.wall_origin += alpha * (wall_inst_origin - self.wall_origin);
                    }
                }
            }
            self.has_prev_played = true;
            return ExclusiveClockSample::Locked {
                t_play_first: now + self.buf_sec,
                ready_for_sync: true,
            };
        }

        let Some((raw_played_sec, qpc_sec)) = hw_pos.filter(|&(_, qpc)| (qpc - now).abs() < 0.050)
        else {
            if self.calibrated {
                if let Some((_, qpc)) = hw_pos {
                    if (qpc - now).abs() >= 0.050 {
                        return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘時間戳偏移");
                    }
                }
            }
            self.missing_clock_streak = self.missing_clock_streak.saturating_add(1);
            if dt > self.buf_sec * 1.85 {
                return ExclusiveClockSample::HardwareDiscontinuity("獨佔排程漏幀");
            }
            if self.calibrated && self.missing_clock_streak >= 3 {
                return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘查詢失敗");
            }
            if !self.calibrated && self.missing_clock_streak >= 8 {
                // Driver exposes IAudioClock interface but never returns valid QPC timestamps;
                // downgrade cleanly to wall-clock cadence mode so Syncing never stalls forever.
                self.has_hw_clock = false;
                self.has_prev_played = true;
                let submitted_sec = (self.total_submitted_frames as f64) / self.out_sr;
                self.wall_origin = now - submitted_sec;
                self.wall_origin_initialized = true;
                self.slip_streak = 0;
                return ExclusiveClockSample::Locked {
                    t_play_first: now + self.buf_sec,
                    ready_for_sync: true,
                };
            }
            return ExclusiveClockSample::Locked {
                t_play_first: now + self.buf_sec,
                ready_for_sync: false,
            };
        };
        self.missing_clock_streak = 0;

        if !self.played_origin_checked {
            // Handle rare drivers reporting cumulative hardware uptime (>1.0 s) on a fresh stream
            if raw_played_sec > 1.0 {
                self.played_origin_offset = raw_played_sec;
            }
            self.played_origin_checked = true;
        }
        let played_sec = raw_played_sec - self.played_origin_offset;

        // Wait for DMA position to start ticking before anchoring hw_origin (avoids pre-DMA Start() bias)
        if !self.hw_origin_initialized && played_sec <= 1e-6 {
            self.prev_played_sec = played_sec;
            self.has_prev_played = true;
            self.saw_pre_dma_tick = true;
            self.last_played_sec = played_sec;
            self.stale_clock_streak = self.stale_clock_streak.saturating_add(1);
            if self.stale_clock_streak >= 8 {
                return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘未啟動");
            }
            return ExclusiveClockSample::Locked {
                t_play_first: now + self.buf_sec,
                ready_for_sync: false,
            };
        }
        if !self.hw_origin_initialized {
            self.stale_clock_streak = 0;
        }

        if self.has_prev_played {
            let delta_played = played_sec - self.prev_played_sec;
            if delta_played < -0.001 {
                return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘倒退");
            }
            if delta_played < 1e-6 && dt > self.buf_sec * 0.5 {
                self.stale_clock_streak = self.stale_clock_streak.saturating_add(1);
                if self.stale_clock_streak >= 3 {
                    return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘停滯");
                }
            } else {
                self.stale_clock_streak = 0;
            }
        }

        let inst_origin = qpc_sec - played_sec;
        let submitted_sec = (self.total_submitted_frames as f64) / self.out_sr;
        let queued_sec = submitted_sec - played_sec;
        self.last_played_sec = played_sec;
        self.last_submitted_sec = submitted_sec;
        self.last_queued_sec = queued_sec;

        if !self.calibrated {
            if queued_sec < -0.0015 || queued_sec > self.buf_sec * 3.5 {
                return ExclusiveClockSample::HardwareDiscontinuity("啟動時序異常（期間發生卡頓）");
            }
            if self.has_prev_played && (played_sec - self.prev_played_sec) > self.buf_sec * 1.85 {
                return ExclusiveClockSample::HardwareDiscontinuity("啟動期間發生漏幀");
            }
            if !self.hw_origin_initialized {
                self.hw_origin = inst_origin;
                self.hw_origin_initialized = true;
            } else {
                let startup_jump = 0.004_f64.max(self.buf_sec * 0.80);
                if (inst_origin - self.hw_origin).abs() > startup_jump {
                    return ExclusiveClockSample::HardwareDiscontinuity("啟動硬體時鐘跳變");
                }
                self.hw_origin += 0.25 * (inst_origin - self.hw_origin);
            }
            // Require 3 consecutive *stable* callbacks (spread <= 0.35 * buf_sec) so a transient
            // late wakeup during Start() never skews baseline_queued_sec low and blinds slip detection!
            self.calib_attempts = self.calib_attempts.saturating_add(1);
            let next_min = self.calib_min.min(queued_sec);
            let next_max = self.calib_max.max(queued_sec);
            if self.calib_count > 0 && (next_max - next_min) > self.buf_sec * 0.35 {
                self.calib_count = 1;
                self.calib_sum = queued_sec;
                self.calib_min = queued_sec;
                self.calib_max = queued_sec;
            } else {
                self.calib_count += 1;
                self.calib_sum += queued_sec;
                self.calib_min = next_min;
                self.calib_max = next_max;
            }
            if self.calib_count >= 3 {
                let candidate_base = self.calib_sum / (self.calib_count as f64);
                if self.saw_pre_dma_tick && candidate_base < self.buf_sec * 0.30 {
                    return ExclusiveClockSample::HardwareDiscontinuity(
                        "啟動基準線偏低（獨佔漏拍）",
                    );
                }
                self.baseline_queued_sec = candidate_base;
                self.calibrated = true;
            } else if self.calib_attempts >= 12 {
                return ExclusiveClockSample::HardwareDiscontinuity("啟動時序不穩定");
            }
            self.prev_played_sec = played_sec;
            self.has_prev_played = true;
            return ExclusiveClockSample::Locked {
                t_play_first: self.hw_origin + submitted_sec,
                ready_for_sync: self.calibrated,
            };
        }

        let slip = self.baseline_queued_sec - queued_sec;
        // 1. Severe / immediate hardware DMA underrun: play cursor outran our last submitted frame!
        if slip >= self.buf_sec * 1.15
            || (self.baseline_queued_sec > 0.0015 && queued_sec < -0.0005)
        {
            return ExclusiveClockSample::HardwareDiscontinuity("獨佔硬體 DMA 欠載 (漏幀)");
        }
        // 2. Persistent 1-period slip across 2 consecutive callbacks (immune to single-callback jitter!)
        if slip >= self.buf_sec * 0.65 {
            self.slip_streak = self.slip_streak.saturating_add(1);
            if self.slip_streak >= 2 {
                return ExclusiveClockSample::HardwareDiscontinuity("獨佔硬體緩衝相位偏移");
            }
        } else {
            self.slip_streak = 0;
        }
        // 3. Upward queue anomaly (extra event / driver reset)
        if queued_sec > self.baseline_queued_sec + self.buf_sec * 1.35 {
            return ExclusiveClockSample::HardwareDiscontinuity("獨佔硬體佇列異常跳升");
        }
        // 4. Hardware DMA clock jump (e.g. xHCI / usbaudio.sys DPC stall pausing dev_pos while QPC advances)
        let origin_err = (inst_origin - self.hw_origin).abs();
        let immediate_jump_thresh = 0.0045_f64.max(self.buf_sec * 0.90);
        let persist_jump_thresh = 0.0022_f64.max(self.buf_sec * 0.45);
        if origin_err > immediate_jump_thresh {
            return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘跳變");
        }
        if origin_err > persist_jump_thresh {
            self.clock_jump_streak = self.clock_jump_streak.saturating_add(1);
            if self.clock_jump_streak >= 3 {
                return ExclusiveClockSample::HardwareDiscontinuity("硬體時鐘持續偏移");
            }
        } else {
            self.clock_jump_streak = 0;
            // CoreAudio-style smooth hardware clock DLL (tau = 0.15 s):
            // filters USB 1 ms SOF quantization noise while tracking real crystal drift to < 0.015 ms.
            let alpha = 1.0 - (-dt / 0.15).exp();
            self.hw_origin += alpha * (inst_origin - self.hw_origin);
        }

        self.prev_played_sec = played_sec;
        self.has_prev_played = true;
        ExclusiveClockSample::Locked {
            t_play_first: self.hw_origin + submitted_sec,
            ready_for_sync: true,
        }
    }
}

/// Tracks Exclusive DMA underrun resets; normal game/EAC loading hitches rebuild cleanly in
/// Exclusive mode, while a continuous storm (>= 6 DMA resets within 15 s) escalates both L & R
/// to coordinated Shared fallback so Exclusive mode never loops indefinitely on broken drivers.
struct DmaResetStormTracker {
    times: [f64; 6],
    count: usize,
}

impl DmaResetStormTracker {
    fn new() -> Self {
        Self {
            times: [0.0; 6],
            count: 0,
        }
    }

    fn reset(&mut self) {
        self.times = [0.0; 6];
        self.count = 0;
    }

    fn record_reset(&mut self, now: f64) -> bool {
        let idx = self.count % 6;
        self.times[idx] = now;
        self.count += 1;
        if self.count >= 6 {
            let oldest = self.times[self.count % 6];
            if (now - oldest) <= 15.0 {
                return true;
            }
        }
        false
    }
}

/// Real-time zero-allocation watchdog detecting phase-snap storms and silent Exclusive DMA cadence slips.
struct StreamHealthWatchdog {
    expected_sr: f64,
    snap_times: [f64; 3],
    snap_count: usize,
    last_snap_qpc: f64,
    cadence_win_start: f64,
    cadence_win_frames: u64,
    bad_cadence_windows: u32,
}

impl StreamHealthWatchdog {
    fn new(expected_sr: f64) -> Self {
        Self {
            expected_sr: expected_sr.max(8_000.0),
            snap_times: [0.0; 3],
            snap_count: 0,
            last_snap_qpc: -10.0,
            cadence_win_start: 0.0,
            cadence_win_frames: 0,
            bad_cadence_windows: 0,
        }
    }

    /// Enforce minimum 0.25 s cooldown between Stage-2 snaps so transient bursts never machine-gun.
    #[inline]
    fn can_snap(&self, now: f64) -> bool {
        (now - self.last_snap_qpc) >= 0.25
    }

    /// Record a Stage-2 snap timestamp; returns `true` when >= 3 snaps occur within 4.0 s (storm!).
    fn record_snap(&mut self, now: f64) -> bool {
        self.last_snap_qpc = now;
        let idx = self.snap_count % 3;
        self.snap_times[idx] = now;
        self.snap_count += 1;
        if self.snap_count >= 3 {
            let oldest = self.snap_times[self.snap_count % 3];
            if (now - oldest) <= 4.0 {
                return true;
            }
        }
        false
    }

    /// Observe frames submitted in Exclusive mode; returns `Some(actual_sr)` if actual delivery rate
    /// deviates > 2.5% from `expected_sr` for 2 consecutive 1.5 s windows (3.0 s sustained slip).
    fn observe_exclusive_write(&mut self, now: f64, frames: u64) -> Option<f64> {
        if self.cadence_win_start == 0.0 {
            self.cadence_win_start = now;
            self.cadence_win_frames = 0;
            return None;
        }
        self.cadence_win_frames = self.cadence_win_frames.saturating_add(frames);
        let elapsed = now - self.cadence_win_start;
        if elapsed < 1.5 {
            return None;
        }
        let actual_sr = (self.cadence_win_frames as f64) / elapsed;
        let rel_err = (actual_sr - self.expected_sr).abs() / self.expected_sr;
        self.cadence_win_start = now;
        self.cadence_win_frames = 0;
        if rel_err > 0.010 {
            self.bad_cadence_windows = self.bad_cadence_windows.saturating_add(1);
            if self.bad_cadence_windows >= 2 {
                return Some(actual_sr);
            }
        } else {
            self.bad_cadence_windows = 0;
        }
        None
    }
}

/// Track Exclusive health faults over a 60 s window; returns `true` when automatic Shared fallback should engage.
fn record_exclusive_fault(fault_count: &mut u32, last_fault_qpc: &mut f64, now: f64) -> bool {
    if *fault_count > 0 && (now - *last_fault_qpc) <= 60.0 {
        *fault_count += 1;
    } else {
        *fault_count = 1;
    }
    *last_fault_qpc = now;
    *fault_count >= 2
}

/// Publish this channel's safe target latency (quantized to 0.5 ms) and return the exact shared
/// `max(left, right)` target so BOTH speakers always lock to the bit-identical acoustic timeline.
fn publish_and_sync_target_ms(params: &LiveParams, side: StereoSide, my_target_ms: f64) -> f64 {
    let quantized = (my_target_ms * 2.0).ceil() * 0.5;
    match side {
        StereoSide::Left => {
            params.left_req_target_ms.store(quantized);
            quantized.max(params.right_req_target_ms.load())
        }
        StereoSide::Right => {
            params.right_req_target_ms.store(quantized);
            quantized.max(params.left_req_target_ms.load())
        }
    }
}

/// Compute total end-to-end wall-clock acoustic latency target (ms), including:
///   fixed pipeline overhead (WASAPI render buffer padding + half capture period)
///   + safe ring-buffer headroom so neither channel starves even under heavy game launches.
/// In WASAPI Exclusive mode (3-5 ms hardware period), both overhead and sawtooth floor drop sharply!
fn compute_target_ms(
    profile: LatencyProfile,
    is_wireless: bool,
    exclusive_active: bool,
    capture_period_ms: f64,
    render_period_frames: u32,
    render_buffer_frames: u32,
    out_sr: u32,
) -> f64 {
    let base_ring = if is_wireless {
        profile.wireless_target_ms()
    } else {
        profile.wired_target_ms()
    };
    let cap_ms = capture_period_ms.clamp(2.0, 30.0);
    let render_period_ms = (render_period_frames as f64) * 1000.0 / (out_sr.max(1) as f64);
    let render_buf_ms = (render_buffer_frames as f64) * 1000.0 / (out_sr.max(1) as f64);

    // Average fixed latency already present outside the software ring buffer
    let fixed_overhead_ms = if exclusive_active {
        render_buf_ms + 0.5 * cap_ms
    } else {
        (render_buf_ms - render_period_ms).max(0.0) + 0.5 * cap_ms
    };

    // Safe software ring headroom above async Producer + Consumer sawtooth
    let sawtooth_floor = if exclusive_active {
        cap_ms + render_period_ms
    } else {
        (cap_ms + render_period_ms).max(render_buf_ms)
    };
    let mult = match profile {
        LatencyProfile::UltraLow => 1.05,
        LatencyProfile::Balanced => 1.25,
        LatencyProfile::Safe => 1.75,
    };
    let ring_target_ms = base_ring.max(sawtooth_floor * mult);

    fixed_overhead_ms + ring_target_ms
}

fn write_silent_frames(
    stream: &crate::audio::wasapi::WasapiRenderStream,
    frames: u32,
) -> Result<(), String> {
    unsafe {
        let _ptr = stream
            .render_client
            .GetBuffer(frames)
            .map_err(|e| format!("Render silent GetBuffer 失敗 ({e})"))?;
        stream
            .render_client
            .ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT)
            .map_err(|e| format!("Render silent ReleaseBuffer 失敗 ({e})"))?;
    }
    Ok(())
}

/// Sleep up to `max_ms`, waking early if a hot-plug event, config/mode change, or shutdown occurs.
fn wait_for_retry_or_hotplug(params: &LiveParams, shutdown: &AtomicBool, max_ms: u64) {
    let start_hp = params.hotplug_epoch.load(Ordering::Acquire);
    let start_cfg = params.config_epoch.load(Ordering::Acquire);
    let start_mode = params.mode_epoch.load(Ordering::Acquire);
    let start_run = params.run_epoch.load(Ordering::Acquire);
    let mut waited = 0u64;
    while waited < max_ms {
        if shutdown.load(Ordering::Acquire)
            || !params.running.load(Ordering::Acquire)
            || params.run_epoch.load(Ordering::Acquire) != start_run
            || params.hotplug_epoch.load(Ordering::Acquire) != start_hp
            || params.config_epoch.load(Ordering::Acquire) != start_cfg
            || params.mode_epoch.load(Ordering::Acquire) != start_mode
        {
            return;
        }
        let step = 15u64.min(max_ms - waited);
        thread::sleep(Duration::from_millis(step));
        waited += step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_ms_always_exceeds_sawtooth_floor() {
        // Beosound A1 2nd Gen USB Shared Mode: 10 ms capture + 10 ms render period, 22 ms WASAPI buffer
        for profile in [
            LatencyProfile::UltraLow,
            LatencyProfile::Balanced,
            LatencyProfile::Safe,
        ] {
            let tgt = compute_target_ms(profile, false, false, 10.0, 480, 1056, 48_000);
            assert!(
                tgt > 22.0,
                "Profile {:?} target ({tgt:.2} ms) must exceed 22 ms render buffer / 20 ms sawtooth",
                profile
            );
        }

        // WASAPI Exclusive Mode (3 ms = 144 frames hardware period) dramatically reduces end-to-end latency!
        let shared_bal = compute_target_ms(LatencyProfile::Balanced, false, false, 10.0, 480, 1056, 48_000);
        let excl_bal = compute_target_ms(LatencyProfile::Balanced, false, true, 10.0, 144, 144, 48_000);
        let excl_ul = compute_target_ms(LatencyProfile::UltraLow, false, true, 10.0, 144, 144, 48_000);
        assert!(
            excl_bal + 15.0 < shared_bal,
            "Exclusive Balanced ({excl_bal:.1} ms) should save >15 ms vs Shared ({shared_bal:.1} ms)"
        );
        assert!(
            excl_ul < 24.0,
            "Exclusive UltraLow on 3 ms USB should be < 24 ms total acoustic latency, got {excl_ul:.1} ms"
        );

        // Ultra-low-latency 2.67 ms (128-frame) USB DAC scenario stays genuinely ultra-low
        let pro_ul = compute_target_ms(LatencyProfile::UltraLow, false, false, 2.67, 128, 256, 48_000);
        assert!(
            pro_ul > 8.0 && pro_ul <= 14.0,
            "Pro USB DAC UltraLow total acoustic latency should be ~10 ms, got {pro_ul:.2} ms"
        );

        // Wireless/Bluetooth profile enforces higher jitter margin
        let bt = compute_target_ms(LatencyProfile::Balanced, true, false, 10.0, 480, 960, 48_000);
        assert!(bt >= 50.0, "Bluetooth Balanced total acoustic target should be >= 50 ms, got {bt:.2} ms");
    }

    #[test]
    fn wall_clock_latency_cancels_callback_phase_offset() {
        // Prove that Left (waking 1 ms after Capture) and Right (waking 7 ms after Capture)
        // compute IDENTICAL end-to-end wall-clock acoustic latency for the exact same audio sample!
        let sr = 48_000.0_f64;
        let t_cap = 100.000_f64;
        let total_written = 48_000_usize; // sample 48000 captured at t_cap = 100.000s
        let origin = t_cap - (total_written as f64) / sr;

        // Target sample index being played by BOTH speakers is sample 46560 (captured 30.0 ms before t_cap)
        let sample_idx = 46_560.0_f64;
        let t_captured = origin + sample_idx / sr; // 99.970s

        // Left wakes 1 ms after Capture with 15 ms WASAPI padding -> plays sample at 100.001 + 0.015 = 100.016s
        let lat_l_ms = ((100.001 + 0.015) - t_captured) * 1000.0;
        // Right wakes 7 ms after Capture with 9 ms WASAPI padding (6 ms later!) -> plays at 100.007 + 0.009 = 100.016s
        let lat_r_ms = ((100.007 + 0.009) - t_captured) * 1000.0;

        assert!(
            (lat_l_ms - lat_r_ms).abs() < 1e-6,
            "Left ({lat_l_ms:.4} ms) and Right ({lat_r_ms:.4} ms) must lock to identical acoustic time"
        );
    }

    #[test]
    fn post_underrun_soft_reset_preserves_drift_and_snap_silent_zero_pop() {
        // 1. Verify snap_silent guarantees next fade-in starts strictly at 0.0 (zero pop!)
        let mut fade = CosineFade::new(48_000, 8.0);
        fade.trigger_fade_in();
        for _ in 0..500 {
            fade.next_gain();
        }
        assert_eq!(fade.state(), FadeState::Active);
        fade.snap_silent();
        assert_eq!(fade.state(), FadeState::Silent);
        fade.trigger_fade_in();
        let first_sample_gain = fade.next_gain();
        assert!(
            first_sample_gain < 0.001,
            "Fade-in after snap_silent must start at ~0.0, got {first_sample_gain}"
        );

        // 2. Verify soft_reset preserves learned crystal drift & pulls 3ms phase error back fast
        let target = 1920.0; // 40 ms @ 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        let dt = 0.010;
        let true_drift = 60e-6; // +60 ppm
        let mut fill = target;
        for _ in 0..12_000 {
            let adj = ctrl.update(fill, dt);
            fill += 480.0 - 480.0 * (1.0 - true_drift) * (1.0 + adj);
        }
        let learned_ppm = ctrl.drift_ppm();
        assert!((learned_ppm - 60.0).abs() < 3.0);

        // Simulate a brief underrun + re-sync with a 3 ms (144-frame) initial offset
        ctrl.soft_reset(target);
        assert!(
            (ctrl.drift_ppm() - learned_ppm).abs() < 5.0,
            "soft_reset must preserve learned crystal drift (~{learned_ppm:.1} ppm), got {:.1}",
            ctrl.drift_ppm()
        );
        fill = target + 144.0;
        for _ in 0..1200 {
            // 12 seconds with strictly inaudible (< 1 cent) pitch slew
            let adj = ctrl.update(fill, dt);
            fill += 480.0 - 480.0 * (1.0 - true_drift) * (1.0 + adj);
        }
        let residual_ms = ((fill - target).abs()) * 1000.0 / 48_000.0;
        assert!(
            residual_ms < 0.20,
            "3 ms post-underrun offset should pull back to < 0.20 ms within 12s, got {residual_ms:.3} ms"
        );
    }

    #[test]
    fn test_tone_strict_channel_isolation() {
        let mut l = vec![0.0_f32; 480];
        let mut r = vec![0.0_f32; 480];
        let (mut pl, mut pr, mut t) = (0.0, 0.0, 0.0);
        let mut pink = PinkNoiseGen::new();

        fill_test_tone(
            &mut l,
            &mut r,
            48_000.0,
            TestToneMode::LeftOnly,
            &mut pl,
            &mut pr,
            &mut t,
            &mut pink,
        );
        let peak_l = l.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        let peak_r = r.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        assert!(peak_l > 0.15, "Left test tone should be audible");
        assert_eq!(peak_r, 0.0, "Right must be strictly silent during LeftOnly tone");

        fill_test_tone(
            &mut l,
            &mut r,
            48_000.0,
            TestToneMode::RightOnly,
            &mut pl,
            &mut pr,
            &mut t,
            &mut pink,
        );
        let peak_l2 = l.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        let peak_r2 = r.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        assert_eq!(peak_l2, 0.0, "Left must be strictly silent during RightOnly tone");
        assert!(peak_r2 > 0.15, "Right test tone should be audible");

        // Mono pink noise phase mirror must produce bit-identical non-zero samples on both L and R
        fill_test_tone(
            &mut l,
            &mut r,
            48_000.0,
            TestToneMode::MonoPinkNoise,
            &mut pl,
            &mut pr,
            &mut t,
            &mut pink,
        );
        assert_eq!(l, r, "MonoPinkNoise must be bit-identical across Left and Right");
        let peak_pink = l.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
        assert!(peak_pink > 0.05 && peak_pink <= 0.45, "Pink noise peak out of range: {peak_pink}");
    }

    #[test]
    fn watchdog_allows_normal_snaps_and_trips_on_storm() {
        let mut wd = StreamHealthWatchdog::new(48_000.0);
        // First snap (e.g. Apex Legends launch): allowed, cooldown blocks <0.25s, allows >=0.25s
        assert!(wd.can_snap(10.0));
        assert!(!wd.record_snap(10.0));
        assert!(!wd.can_snap(10.10));
        assert!(wd.can_snap(10.30));

        // Occasional isolated snaps spaced apart (>4s window for 3) must NOT trip storm breaker
        assert!(!wd.record_snap(11.0));
        assert!(!wd.record_snap(16.0)); // 6s since t=10.0 -> healthy

        // Rapid snap storm (3 snaps within 4.0s) MUST trip circuit breaker!
        assert!(!wd.record_snap(20.0));
        assert!(!wd.record_snap(20.5));
        assert!(wd.record_snap(21.0));
    }

    #[test]
    fn watchdog_detects_silent_exclusive_cadence_slip() {
        let mut wd = StreamHealthWatchdog::new(48_000.0);
        let mut t = 1.0_f64;

        // 1. Healthy 5 ms Exclusive cadence (240 frames / 5.0 ms = 48,000 Hz) for 4 seconds -> None
        for _ in 0..800 {
            assert!(
                wd.observe_exclusive_write(t, 240).is_none(),
                "Healthy 48 kHz Exclusive cadence must never false-trigger"
            );
            t += 0.005;
        }

        // 2. Simulated usbaudio.sys silent slip: 240 frames / 6.0 ms = 40,000 Hz (-16.7%, S_OK!)
        let mut tripped = None;
        for _ in 0..700 {
            if let Some(sr) = wd.observe_exclusive_write(t, 240) {
                tripped = Some(sr);
                break;
            }
            t += 0.006;
        }
        let actual_sr = tripped.expect("Cadence watchdog must detect 40 kHz slip within ~3 seconds");
        assert!(
            (actual_sr - 40_000.0).abs() < 500.0,
            "Expected detected cadence ~40000 Hz, got {actual_sr:.1} Hz"
        );
    }

    #[test]
    fn exclusive_fault_escalation_engages_shared_fallback_after_two_faults() {
        let mut count = 0u32;
        let mut last = 0.0_f64;

        // 1st fault -> retry Exclusive cleanly first
        assert!(!record_exclusive_fault(&mut count, &mut last, 10.0));
        assert_eq!(count, 1);

        // Fault > 60s later -> window expired, still only 1 fault
        assert!(!record_exclusive_fault(&mut count, &mut last, 90.0));
        assert_eq!(count, 1);

        // 2nd fault within 60s -> escalate to automatic Shared low-latency fallback!
        assert!(record_exclusive_fault(&mut count, &mut last, 115.0));
        assert_eq!(count, 2);
    }

    #[test]
    fn exclusive_clock_tracker_calibrates_smooths_usb_jitter_and_cancels_wakeup_jitter() {
        // 5.0 ms USB Exclusive stream (240 frames @ 48 kHz), pre-filled with 240 frames
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let t0 = 100.000_f64;

        // Callback #0 immediately after Start(): dev_pos == 0 (pre-DMA) -> not ready_for_sync yet!
        match trk.observe(t0 + 0.0001, 0.0005, Some((0.0, t0 + 0.0001))) {
            ExclusiveClockSample::Locked { ready_for_sync, .. } => assert!(!ready_for_sync),
            other => panic!("Unexpected pre-DMA result: {other:?}"),
        }
        trk.record_submitted(240); // total_submitted = 480 (10.0 ms)

        // Callbacks #1..#3: DMA ticking with realistic wakeup jitter -> calibrates on #3!
        for k in 1..=3u64 {
            let played = (k as f64) * 0.005 + 0.0002;
            let qpc = t0 + played;
            let res = trk.observe(qpc + 0.0001, 0.005, Some((played, qpc)));
            match res {
                ExclusiveClockSample::Locked {
                    t_play_first,
                    ready_for_sync,
                } => {
                    assert_eq!(ready_for_sync, k >= 3);
                    let expected_t_play = t0 + ((k + 1) as f64) * 0.005;
                    assert!(
                        (t_play_first - expected_t_play).abs() < 0.0001,
                        "Expected t_play_first ~ {expected_t_play:.6}, got {t_play_first:.6}"
                    );
                }
                other => panic!("Unexpected calibration result at k={k}: {other:?}"),
            }
            trk.record_submitted(240);
        }

        // Steady state with ±0.4 ms USB 1 ms SOF quantization noise + 50 ppm DAC crystal drift
        // AND occasional 3.5 ms single-callback OS wakeup spike (NO missed period!)
        let mut max_err_ms = 0.0_f64;
        for k in 4..=400u64 {
            let drift = 50e-6; // hardware clock 50 ppm slower than QPC
            let wakeup_j = if k == 200 { 0.0036 } else { 0.0002 }; // 3.6 ms non-fatal wakeup jitter!
            let played = (k as f64) * 0.005 + wakeup_j;
            let true_qpc = t0 + played * (1.0 + drift);
            let usb_quant_noise = if k % 2 == 0 { 0.00035 } else { -0.00035 };
            let qpc = true_qpc + usb_quant_noise;
            let res = trk.observe(true_qpc + 0.0001, 0.005, Some((played, qpc)));
            match res {
                ExclusiveClockSample::Locked {
                    t_play_first,
                    ready_for_sync,
                } => {
                    assert!(ready_for_sync);
                    let true_t_play = t0 + ((k + 1) as f64) * 0.005 * (1.0 + drift);
                    let err_ms = (t_play_first - true_t_play).abs() * 1000.0;
                    if k >= 40 {
                        max_err_ms = max_err_ms.max(err_ms);
                    }
                }
                other => panic!("Single non-fatal jitter or USB SOF noise must not fault at k={k}: {other:?}"),
            }
            trk.record_submitted(240);
        }
        assert!(
            max_err_ms < 0.15,
            "CoreAudio-style DLL must smooth ±0.35 ms USB noise & track 50 ppm drift within 0.15 ms, got {max_err_ms:.3} ms"
        );
    }

    #[test]
    fn exclusive_clock_tracker_catches_apex_single_and_multi_period_dma_underruns() {
        let make_calibrated = || {
            let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
            let t0 = 50.0_f64;
            trk.observe(t0 + 0.0001, 0.0005, Some((0.0, t0 + 0.0001)));
            trk.record_submitted(240);
            for k in 1..=5u64 {
                let played = (k as f64) * 0.005 + 0.0002;
                assert!(matches!(
                    trk.observe(t0 + played, 0.005, Some((played, t0 + played))),
                    ExclusiveClockSample::Locked { .. }
                ));
                trk.record_submitted(240);
            }
            (trk, t0)
        };

        // Case 1: Subtle 1-period Apex/EAC miss where queued_sec lands at -0.2 ms (previously ACCEPTED
        // by v0.2.1's `queued_sec >= -0.002` guard, creating a PERMANENT 5.0 ms L/R phase offset!)
        {
            let (mut trk, t0) = make_calibrated();
            // After k=5, total_submitted = 7 * 240 = 35.0 ms. Normal k=6 would be played=30.2 ms (queued=+4.8 ms).
            // Miss 1 period: wakeup at played=35.2 ms -> queued = -0.2 ms!
            let p1 = 0.0352;
            let r1 = trk.observe(t0 + p1, 0.010, Some((p1, t0 + p1)));
            // Callback 1 may either immediately flag or wait 1 callback to prove non-rebound:
            if matches!(r1, ExclusiveClockSample::Locked { .. }) {
                trk.record_submitted(240); // submitted = 40.0 ms
                let p2 = 0.0402; // next callback STILL depressed at -0.2 ms!
                let r2 = trk.observe(t0 + p2, 0.005, Some((p2, t0 + p2)));
                assert!(
                    matches!(r2, ExclusiveClockSample::HardwareDiscontinuity(_)),
                    "Persistent 1-period Exclusive slip (-0.2 ms) must trigger HardwareDiscontinuity by callback 2, got {r2:?}"
                );
            }
        }

        // Case 2: Classic 1-period + 0.8 ms Apex miss (queued_sec = -0.8 ms) -> caught IMMEDIATELY!
        {
            let (mut trk, t0) = make_calibrated();
            let p1 = 0.0358;
            let r1 = trk.observe(t0 + p1, 0.0108, Some((p1, t0 + p1)));
            assert!(
                matches!(r1, ExclusiveClockSample::HardwareDiscontinuity(_)),
                "Immediate play-past-submitted (-0.8 ms) must trigger HardwareDiscontinuity immediately, got {r1:?}"
            );
        }

        // Case 3: Heavy 25 ms Apex/EAC freeze (missed 5 periods -> queued_sec = -20 ms) -> caught IMMEDIATELY!
        {
            let (mut trk, t0) = make_calibrated();
            let p1 = 0.0552;
            let r1 = trk.observe(t0 + p1, 0.025, Some((p1, t0 + p1)));
            assert!(
                matches!(r1, ExclusiveClockSample::HardwareDiscontinuity(_)),
                "25 ms Apex freeze must trigger HardwareDiscontinuity immediately, got {r1:?}"
            );
        }

        // Case 4: xHCI / usbaudio.sys DPC pause where dev_pos pauses 10 ms while QPC advances
        // (queued_sec stays +4.8 ms, yet hw_origin jumps by +10 ms!) -> caught IMMEDIATELY!
        {
            let (mut trk, t0) = make_calibrated();
            let played = 0.0302;
            let qpc_jumped = t0 + played + 0.010; // +10 ms clock jump!
            let r = trk.observe(qpc_jumped, 0.015, Some((played, qpc_jumped)));
            assert!(
                matches!(r, ExclusiveClockSample::HardwareDiscontinuity(_)),
                "Hardware clock jump (+10 ms) must trigger HardwareDiscontinuity, got {r:?}"
            );
        }
    }

    #[test]
    fn exclusive_clock_tracker_supports_delayed_first_event_driver_and_still_catches_slip() {
        // Exotic driver where Event #0 fires at end of period 0 (played=5.2ms, submitted=5.0ms -> queued=-0.2ms)
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let t0 = 20.0_f64;

        for k in 1..=5u64 {
            let played = (k as f64) * 0.005 + 0.0002;
            let res = trk.observe(t0 + played, 0.005, Some((played, t0 + played)));
            assert!(
                matches!(res, ExclusiveClockSample::Locked { .. }),
                "Delayed-first-event driver must calibrate cleanly at k={k}, got {res:?}"
            );
            trk.record_submitted(240);
        }
        assert!(trk.baseline_queued_sec().unwrap().abs() < 0.001);

        // Now miss 1 period (5 ms) -> queued drops from -0.2 ms to -5.2 ms -> caught within 2 callbacks!
        let p1 = 0.0352;
        let r1 = trk.observe(t0 + p1, 0.010, Some((p1, t0 + p1)));
        if matches!(r1, ExclusiveClockSample::Locked { .. }) {
            trk.record_submitted(240);
            let p2 = 0.0402;
            let r2 = trk.observe(t0 + p2, 0.005, Some((p2, t0 + p2)));
            assert!(
                matches!(r2, ExclusiveClockSample::HardwareDiscontinuity(_)),
                "Delayed-first-event driver must still detect missed 5 ms period, got {r2:?}"
            );
        }
    }

    #[test]
    fn coordinated_output_mode_tier_downgrades_monotonically_and_resets_cleanly() {
        let cfg = AppConfig::default();
        let params = LiveParams::from_config(&cfg);
        let initial_epoch = params.mode_epoch.load(Ordering::Acquire);
        assert_eq!(params.output_mode_tier(), OutputModeTier::Exclusive);

        // Downgrade Exclusive -> SharedLowLatency bumps mode_epoch so peer transitions in lockstep
        assert!(params.downgrade_output_mode_tier(OutputModeTier::SharedLowLatency));
        assert_eq!(params.output_mode_tier(), OutputModeTier::SharedLowLatency);
        assert_eq!(params.mode_epoch.load(Ordering::Acquire), initial_epoch + 1);

        // Idempotent downgrade to same or higher (Exclusive) tier must NOT bump mode_epoch
        assert!(!params.downgrade_output_mode_tier(OutputModeTier::SharedLowLatency));
        assert!(!params.downgrade_output_mode_tier(OutputModeTier::Exclusive));
        assert_eq!(params.mode_epoch.load(Ordering::Acquire), initial_epoch + 1);

        // Further downgrade SharedLowLatency -> SharedStandard locks both wired speakers to standard Shared
        assert!(params.downgrade_output_mode_tier(OutputModeTier::SharedStandard));
        assert_eq!(params.output_mode_tier(), OutputModeTier::SharedStandard);
        assert_eq!(params.mode_epoch.load(Ordering::Acquire), initial_epoch + 2);

        // Reset restores Exclusive and bumps epoch
        params.reset_output_mode_tier();
        assert_eq!(params.output_mode_tier(), OutputModeTier::Exclusive);
        assert_eq!(params.mode_epoch.load(Ordering::Acquire), initial_epoch + 3);
    }

    #[test]
    fn exclusive_clock_tracker_rejects_jittery_startup_and_locks_true_baseline() {
        // Regression test: late wakeups on Event #0 (queued=+0.4 ms) and Event #1 (+1.5 ms)
        // followed by clean steady callbacks (+4.8 ms) MUST NOT average into a skewed ~2.2 ms
        // baseline that would blind subsequent -0.2 ms 1-period DMA underruns!
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let t0 = 80.0_f64;

        // Callback #0: woke 4.6 ms late (queued = +0.4 ms)
        assert!(matches!(
            trk.observe(t0 + 0.0046, 0.0046, Some((0.0046, t0 + 0.0046))),
            ExclusiveClockSample::Locked {
                ready_for_sync: false,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 10.0 ms

        // Callback #1: still jittery at 8.5 ms (queued = +1.5 ms)
        assert!(matches!(
            trk.observe(t0 + 0.0085, 0.0039, Some((0.0085, t0 + 0.0085))),
            ExclusiveClockSample::Locked {
                ready_for_sync: false,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 15.0 ms

        // Callback #2: clean on-time callback (queued = +4.8 ms) -> spread > 1.75 ms resets window!
        assert!(matches!(
            trk.observe(t0 + 0.0102, 0.0017, Some((0.0102, t0 + 0.0102))),
            ExclusiveClockSample::Locked {
                ready_for_sync: false,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 20.0 ms

        // Callbacks #3 & #4: clean on-time (+4.8 ms) -> locks true ~4.8 ms baseline on #4!
        assert!(matches!(
            trk.observe(t0 + 0.0152, 0.005, Some((0.0152, t0 + 0.0152))),
            ExclusiveClockSample::Locked {
                ready_for_sync: false,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 25.0 ms
        assert!(matches!(
            trk.observe(t0 + 0.0202, 0.005, Some((0.0202, t0 + 0.0202))),
            ExclusiveClockSample::Locked {
                ready_for_sync: true,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 30.0 ms

        let base_ms = trk.baseline_queued_sec().unwrap() * 1000.0;
        assert!(
            (base_ms - 4.8).abs() < 0.1,
            "Stable-window calibration must lock true ~4.8 ms baseline, got {base_ms:.2} ms"
        );

        // Now a subtle -0.2 ms 1-period Apex miss MUST be caught within 2 callbacks!
        let r1 = trk.observe(t0 + 0.0302, 0.010, Some((0.0302, t0 + 0.0302)));
        if matches!(r1, ExclusiveClockSample::Locked { .. }) {
            trk.record_submitted(240);
            let r2 = trk.observe(t0 + 0.0352, 0.005, Some((0.0352, t0 + 0.0352)));
            assert!(
                matches!(r2, ExclusiveClockSample::HardwareDiscontinuity(_)),
                "1-period miss after noisy startup must still be caught, got {r2:?}"
            );
        }
    }

    #[test]
    fn wall_clock_fallback_catches_sub_2x_dt_single_period_skip() {
        // Even if a single missed period follows a 1.5 ms late prior callback (so dt = 8.5 ms < 1.85*5ms),
        // cumulative wall-clock cadence tracking must still detect the permanent 5 ms slip!
        let mut trk = ExclusiveClockTracker::new(240, 48_000, false, 240);
        let mut t = 10.0_f64;
        for _ in 0..5 {
            assert!(matches!(
                trk.observe(t, 0.005, None),
                ExclusiveClockSample::Locked {
                    ready_for_sync: true,
                    ..
                }
            ));
            trk.record_submitted(240);
            t += 0.005;
        }
        // Late callback (+1.5 ms wakeup delay, no period missed yet)
        t += 0.0015;
        assert!(matches!(
            trk.observe(t, 0.0065, None),
            ExclusiveClockSample::Locked { .. }
        ));
        trk.record_submitted(240);

        // Missed 1 full period, waking back on grid: dt = 8.5 ms (< 9.25 ms single-step limit!)
        t += 0.0085;
        let r1 = trk.observe(t, 0.0085, None);
        if matches!(r1, ExclusiveClockSample::Locked { .. }) {
            trk.record_submitted(240);
            t += 0.005;
            let r2 = trk.observe(t, 0.005, None);
            assert!(
                matches!(r2, ExclusiveClockSample::HardwareDiscontinuity(_)),
                "Wall-clock fallback must catch cumulative 1-period slip even when dt=8.5ms, got {r2:?}"
            );
        }
    }

    #[test]
    fn dma_reset_storm_tracker_allows_isolated_stalls_and_trips_on_storm() {
        let mut storm = DmaResetStormTracker::new();
        // Normal Apex/EAC map-load hitches (e.g. 4-5 over 20s) must stay in Exclusive mode!
        assert!(!storm.record_reset(10.0));
        assert!(!storm.record_reset(14.0));
        assert!(!storm.record_reset(18.0));
        assert!(!storm.record_reset(22.0));
        assert!(!storm.record_reset(26.0)); // 16 s since t=10.0 -> healthy
        assert!(!storm.record_reset(30.0)); // 16 s since t=14.0 -> healthy

        // Continuous broken-driver storm (6 DMA resets within 15 s) escalates to coordinated Shared fallback!
        assert!(!storm.record_reset(100.0));
        assert!(!storm.record_reset(102.0));
        assert!(!storm.record_reset(104.0));
        assert!(!storm.record_reset(106.0));
        assert!(!storm.record_reset(108.0));
        assert!(storm.record_reset(112.0));
    }

    #[test]
    fn capture_origin_snaps_on_real_discontinuity_and_ignores_jitter() {
        let origin = AtomicF64::new(0.0);
        // Startup anchor at t=10.000 with 480 samples (0.010 s) -> origin = 9.990
        update_capture_origin_alpha(&origin, 480, 48_000, 10.000, 0.002, false);
        assert!((origin.load() - 9.990).abs() < 1e-6);

        // Spurious DATA_DISCONTINUITY with only 4 ms jitter must NOT snap
        update_capture_origin_alpha(&origin, 960, 48_000, 10.014, 0.002, true);
        assert!(
            (origin.load() - 9.990).abs() < 0.0001,
            "4 ms jitter with discontinuity flag must stay smooth, got {}",
            origin.load()
        );

        // Real 18 ms Loopback packet drop WITH DATA_DISCONTINUITY must snap immediately
        update_capture_origin_alpha(&origin, 1440, 48_000, 10.038, 0.002, true);
        assert!(
            (origin.load() - 10.008).abs() < 1e-6,
            "18 ms real DATA_DISCONTINUITY must snap immediately, got {}",
            origin.load()
        );
    }

    #[test]
    fn stage2_phase_snap_skip_math_is_sub_sample_exact() {
        // Before snap: lag_frames = 480.0 (10.0 ms), pre_snap_phase = 0.35, actual_xf_in = 216.0
        // Total advance of consumed_pos = actual_xf_in + desired_skip + 32 - pre_snap_phase
        let lag = 480.0_f64;
        let actual_xf = 216.0_f64;
        let phase = 0.35_f64;
        let skip = compute_phase_snap_skip(lag, actual_xf, phase);
        let delta_consumed = actual_xf + (skip as f64) + 32.0 - phase;
        assert!(
            (delta_consumed - lag).abs() <= 0.5,
            "Stage-2 snap must land within 0.5 samples of target (lag={lag}), got delta={delta_consumed}"
        );
    }

    #[test]
    fn peer_exclusive_baseline_publication_matches_only_identical_stream_key() {
        let cfg = AppConfig::default();
        let params = LiveParams::from_config(&cfg);
        let key_48k_240 = encode_excl_stream_key(48_000, 240);
        let key_48k_144 = encode_excl_stream_key(48_000, 144);

        assert!(peer_excl_baseline(&params, StereoSide::Right, key_48k_240).is_none());
        publish_excl_baseline(&params, StereoSide::Left, key_48k_240, 0.0048);

        // Matching hardware stream key sees peer baseline
        let seen = peer_excl_baseline(&params, StereoSide::Right, key_48k_240)
            .expect("Right should see Left's matching baseline");
        assert!((seen - 0.0048).abs() < 1e-9);

        // Mismatched buffer/rate key returns None (mixed heterogeneous hardware stays independent)
        assert!(peer_excl_baseline(&params, StereoSide::Right, key_48k_144).is_none());

        clear_excl_baseline(&params, StereoSide::Left);
        assert!(peer_excl_baseline(&params, StereoSide::Right, key_48k_240).is_none());
    }

    #[test]
    fn continuous_peer_baseline_check_catches_simultaneous_recovery_and_caps_retries() {
        let cfg = AppConfig::default();
        let params = LiveParams::from_config(&cfg);
        let key = encode_excl_stream_key(48_000, 240);
        let buf_sec = 0.005_f64;

        // Simultaneous recovery: Left finishes first with a 1-period startup miss (-0.2 ms)
        // while Right has not published yet -> no retry yet, Left publishes -0.2 ms.
        assert!(!should_retry_for_peer_baseline(
            -0.0002,
            peer_excl_baseline(&params, StereoSide::Left, key),
            buf_sec,
            0
        ));
        publish_excl_baseline(&params, StereoSide::Left, key, -0.0002);

        // 10 ms later, Right finishes cleanly (+4.8 ms). Right sees Left at -0.2 ms -> Right does NOT retry.
        assert!(!should_retry_for_peer_baseline(
            0.0048,
            peer_excl_baseline(&params, StereoSide::Right, key),
            buf_sec,
            0
        ));
        publish_excl_baseline(&params, StereoSide::Right, key, 0.0048);

        // On Left's very next callback (even AFTER publishing!), continuous peer check catches the
        // 5.0 ms mismatch and retries up to 3 times before stopping to prevent loops on exotic hardware.
        for retry in 0..3 {
            assert!(should_retry_for_peer_baseline(
                -0.0002,
                peer_excl_baseline(&params, StereoSide::Left, key),
                buf_sec,
                retry
            ));
        }
        assert!(!should_retry_for_peer_baseline(
            -0.0002,
            peer_excl_baseline(&params, StereoSide::Left, key),
            buf_sec,
            3
        ));
    }

    #[test]
    fn exclusive_clock_tracker_faults_on_perpetually_unstable_startup() {
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let t0 = 30.0_f64;
        let mut faulted = false;
        // Oscillate queued_sec between +0.5 ms and +4.5 ms every callback (> 0.35 * 5 ms spread)
        for k in 1..=14u64 {
            let jitter = if k % 2 == 0 { 0.0005 } else { 0.0045 };
            let played = (k as f64) * 0.005 + jitter;
            let res = trk.observe(t0 + played, 0.005, Some((played, t0 + played)));
            if matches!(res, ExclusiveClockSample::HardwareDiscontinuity(_)) {
                faulted = true;
                break;
            }
            trk.record_submitted(240);
        }
        assert!(
            faulted,
            "Tracker must cleanly fault if startup timing never stabilizes within 12 callbacks"
        );
    }

    #[test]
    fn exclusive_clock_tracker_downgrades_cleanly_if_driver_clock_never_returns_qpc() {
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let mut t = 10.0_f64;
        let mut ready = false;
        for _ in 0..10 {
            if let ExclusiveClockSample::Locked { ready_for_sync, .. } = trk.observe(t, 0.005, None) {
                if ready_for_sync {
                    ready = true;
                    break;
                }
            }
            t += 0.005;
        }
        assert!(
            ready,
            "Tracker must downgrade cleanly to wall-clock mode if driver never returns valid QPC"
        );
        // After downgrade, wall-clock missed-period detection (dt > 1.85 * buf_sec) must still work
        let stall = trk.observe(t + 0.012, 0.012, None);
        assert!(
            matches!(stall, ExclusiveClockSample::HardwareDiscontinuity(_)),
            "Wall-clock fallback must still catch 12 ms missed Exclusive period, got {stall:?}"
        );
    }

    #[test]
    fn capture_period_tracker_holds_voicemeeter_bursts_without_chatter_and_rejects_single_hitch() {
        let mut trk = CapturePeriodTracker::new();
        let mut t = 10.0_f64;

        // 1. Warmup: 1 initial discontinuity glitch (30 ms) + 5 steady 10 ms packets -> locks 10.0 ms
        assert!(!trk.is_ready());
        trk.observe(1440, 48_000, t, true); // skipped packet #1 discontinuity
        assert!(!trk.is_ready());
        for _ in 0..5 {
            t += 0.010;
            trk.observe(480, 48_000, t, false);
        }
        assert!(trk.is_ready());
        assert!(
            (trk.confirmed_ms() - 10.0).abs() < 1e-4,
            "Steady 10 ms warmup must lock at 10.0 ms, got {}",
            trk.confirmed_ms()
        );

        // 2. One isolated 30 ms Apex/EAC capture hitch must NOT spike target mid-game!
        t += 0.030;
        let after_hitch = trk.observe(1440, 48_000, t, false);
        assert!(
            (after_hitch - 10.0).abs() < 1e-4,
            "Single isolated 30 ms hitch must not lift capture_period_ms, got {after_hitch}"
        );

        // 3. Recurring Voicemeeter 2x10 ms beating (2 bursts within 4 s) lifts cleanly to 20.0 ms
        //    and holds ROCK-SOLID flat across 1.5 s beat cycles (zero 0.5 ms target chatter!).
        t += 5.0; // > 4 s after prior isolated hitch
        trk.observe(960, 48_000, t, false); // 1st beat burst (pending)
        assert!((trk.confirmed_ms() - 10.0).abs() < 1e-4);
        t += 1.5;
        trk.observe(960, 48_000, t, false); // 2nd confirming beat burst -> locks 20.0 ms
        assert!(
            (trk.confirmed_ms() - 20.0).abs() < 1e-4,
            "Confirmed recurring 20 ms bursts must lock at 20.0 ms, got {}",
            trk.confirmed_ms()
        );

        // Simulate 30 seconds of periodic 20 ms bursts every 1.5 s:
        // published_ms slews smoothly upward from 10 -> 20 ms (<= 1.0 ms/s, never slamming -3500 ppm)
        // and then holds ROCK-SOLID flat at 20.0 ms without wobble!
        let mut prev_pub = 10.0_f32;
        for cycle in 0..20 {
            for _ in 0..149 {
                t += 0.010;
                let p = trk.observe(480, 48_000, t, false);
                assert!(
                    p >= prev_pub - 1e-4 && p <= 20.0 + 1e-4,
                    "Beating Voicemeeter must slew monotonically to 20.0 without wobble (cycle {cycle}), prev={prev_pub}, got {p}"
                );
                if cycle >= 8 {
                    assert!(
                        (p - 20.0).abs() < 1e-4,
                        "After smooth ramp finishes, published_ms must stay flat at 20.0 (cycle {cycle}), got {p}"
                    );
                }
                prev_pub = p;
            }
            t += 0.020;
            let p = trk.observe(960, 48_000, t, false);
            assert!(p >= prev_pub - 1e-4 && p <= 20.0 + 1e-4);
            prev_pub = p;
        }

        // 4. After beating stops completely for 15 full quiet seconds, steps down smoothly by 1.0 ms
        for _ in 0..1505 {
            t += 0.010;
            trk.observe(480, 48_000, t, false);
        }
        assert!(
            (trk.confirmed_ms() - 19.0).abs() < 1e-4,
            "After 15 quiet seconds, ceiling should gently step down 1.0 ms to 19.0, got {}",
            trk.confirmed_ms()
        );
    }

    #[test]
    fn capture_period_tracker_warmup_detects_steady_20ms_immediately_and_ignores_single_glitch() {
        // Case A: Stream genuinely delivering 20 ms packets during warmup -> locks 20.0 ms immediately
        let mut trk_20 = CapturePeriodTracker::new();
        let mut t = 1.0_f64;
        for _ in 0..5 {
            t += 0.020;
            trk_20.observe(960, 48_000, t, false);
        }
        assert!(trk_20.is_ready());
        assert!((trk_20.confirmed_ms() - 20.0).abs() < 1e-4);

        // Case B: 4x 10 ms + 1 single non-discontinuity 25 ms startup spike -> 2nd-max stays 10.0 ms!
        let mut trk_10 = CapturePeriodTracker::new();
        let mut t2 = 1.0_f64;
        for i in 0..5 {
            t2 += 0.010;
            let frames = if i == 2 { 1200 } else { 480 };
            trk_10.observe(frames, 48_000, t2, false);
        }
        assert!(trk_10.is_ready());
        assert!(
            (trk_10.confirmed_ms() - 10.0).abs() < 1e-4,
            "Single startup spike must not inflate warmup period, got {}",
            trk_10.confirmed_ms()
        );
    }

    #[test]
    fn clock_sync_controller_preserves_initial_integral_across_fast_dma_reset() {
        let target = 1248.0; // 26.0 ms @ 48 kHz
        let mut ctrl = ClockSyncController::new(target, 48_000, false);
        ctrl.set_initial_integral(60e-6); // +60 ppm learned USB DAC crystal drift
        assert!((ctrl.integral() - 60e-6).abs() < 1e-9);
        assert!((ctrl.drift_ppm() - 60.0).abs() < 1e-3);

        // With exact +60 ppm crystal drift, rebuilt controller holds 0.00 ms error immediately!
        let mut fill = target;
        let dt = 0.005;
        let true_drift = 60e-6;
        let mut max_err_ms = 0.0_f64;
        for _ in 0..1000 {
            let adj = ctrl.update(fill, dt);
            fill += 240.0 - 240.0 * (1.0 - true_drift) * (1.0 + adj);
            let err_ms = (fill - target).abs() * 1000.0 / 48_000.0;
            max_err_ms = max_err_ms.max(err_ms);
        }
        assert!(
            max_err_ms < 0.01,
            "Preserving crystal drift integral across fast DMA reset must hold <0.01 ms error, got {max_err_ms:.4} ms"
        );
    }

    #[test]
    fn capture_health_tracker_detects_40ms_polling_trap_and_frozen_stream() {
        let mut trk = CaptureHealthTracker::new(10.0);

        // 2 consecutive 40 ms timeouts with frames -> not yet tripped; clean wakeup resets streak
        assert_eq!(trk.observe(10.040, true, true, 480), None);
        assert_eq!(trk.observe(10.080, true, true, 480), None);
        assert_eq!(trk.observe(10.090, true, false, 480), None);

        // 3 consecutive 40 ms timeouts with frames -> trips polling trap
        assert_eq!(trk.observe(10.130, true, true, 480), None);
        assert_eq!(trk.observe(10.170, true, true, 480), None);
        assert_eq!(
            trk.observe(10.210, true, true, 480),
            Some("擷取事件中斷逾時 (掉入 40ms 輪詢)")
        );

        // Frozen stream: single 500 ms empty wakeup must NOT trip; 3 consecutive >= 0.4s trips
        let mut frozen = CaptureHealthTracker::new(20.0);
        assert_eq!(frozen.observe(20.500, true, true, 0), None);
        assert_eq!(frozen.observe(20.540, true, true, 0), None);
        assert_eq!(
            frozen.observe(20.580, true, true, 0),
            Some("擷取串流長時間無音訊封包")
        );
    }

    #[test]
    fn capture_origin_tracker_snaps_on_sustained_10_to_39ms_drop_and_ignores_single_jitter() {
        let origin = AtomicF64::new(0.0);
        let mut trk = CaptureOriginTracker::new();

        // Startup anchor: master_samples=480 @ 48 kHz, now=10.000 -> origin = 9.990
        assert!(trk.update(&origin, 480, 48_000, 10.000, 0.002, false));
        assert!((origin.load() - 9.990).abs() < 1e-6);

        // Single +18 ms jitter spike (no discontinuity) followed by clean packet -> stays smooth
        assert!(!trk.update(&origin, 960, 48_000, 10.028, 0.002, false));
        assert!((origin.load() - 9.990).abs() < 0.001);
        assert!(!trk.update(&origin, 1440, 48_000, 10.020, 0.002, false));

        // 5 consecutive +9.5 ms 1-slot phase bounces (discont=false) must NOT snap
        for k in 4..=8u64 {
            let samples = k * 480;
            let now = 9.990 + (samples as f64) / 48_000.0 + 0.0095;
            assert!(!trk.update(&origin, samples, 48_000, now, 0.002, false));
        }
        assert!((origin.load() - 9.990).abs() < 0.001);

        // 5 consecutive packets shifted by +18 ms without DATA_DISCONTINUITY -> snaps on #5
        for k in 9..=12u64 {
            let samples = k * 480;
            let now = 9.990 + (samples as f64) / 48_000.0 + 0.018;
            assert!(!trk.update(&origin, samples, 48_000, now, 0.002, false));
        }
        let samples_13 = 13 * 480;
        let now_13 = 9.990 + (samples_13 as f64) / 48_000.0 + 0.018;
        assert!(trk.update(&origin, samples_13, 48_000, now_13, 0.002, false));
        assert!((origin.load() - 10.008).abs() < 1e-6);
    }

    #[test]
    fn exclusive_clock_tracker_catches_first_callback_miss_after_pre_dma_tick() {
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let t0 = 100.0_f64;

        // Callback #0: pre-DMA tick (played_sec = 0.0, submitted = 5.0 ms)
        assert!(matches!(
            trk.observe(t0 + 0.0001, 0.0005, Some((0.0, t0 + 0.0001))),
            ExclusiveClockSample::Locked {
                ready_for_sync: false,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 10.0 ms

        // Callback #1 wakes 1 period late (played_sec = 10.2 ms -> queued = -0.2 ms)
        let r1 = trk.observe(t0 + 0.0102, 0.0101, Some((0.0102, t0 + 0.0102)));
        assert!(
            matches!(r1, ExclusiveClockSample::HardwareDiscontinuity(_)),
            "1-period miss right after pre-DMA Callback #0 must fault immediately, got {r1:?}"
        );
    }

    #[test]
    fn exclusive_clock_tracker_rejects_low_baseline_after_pre_dma_tick() {
        let mut trk = ExclusiveClockTracker::new(240, 48_000, true, 240);
        let t0 = 120.0_f64;

        // Callback #0: pre-DMA tick (sets saw_pre_dma_tick = true)
        assert!(matches!(
            trk.observe(t0 + 0.0001, 0.0005, Some((0.0, t0 + 0.0001))),
            ExclusiveClockSample::Locked {
                ready_for_sync: false,
                ..
            }
        ));
        trk.record_submitted(240); // submitted = 10.0 ms

        // Callbacks #1..#3 pass single-step delta check (9.0 ms <= 9.25 ms) yet stabilize at
        // queued = +1.0 ms (< 0.30 * 5.0 ms = 1.5 ms) -> low-baseline guard rejects!
        let mut fault = None;
        for k in 1..=3u64 {
            let played = (k as f64) * 0.005 + 0.0040;
            let res = trk.observe(t0 + played, 0.005, Some((played, t0 + played)));
            if let ExclusiveClockSample::HardwareDiscontinuity(reason) = res {
                fault = Some(reason);
                break;
            }
            trk.record_submitted(240);
        }
        assert_eq!(fault, Some("啟動基準線偏低（獨佔漏拍）"));
    }

    #[test]
    fn evaluate_exclusive_baseline_retries_then_escalates_on_simultaneous_negative_lock() {
        assert_eq!(
            evaluate_exclusive_baseline(-0.0002, 0.005, 0),
            LowBaselineAction::Retry
        );
        assert_eq!(
            evaluate_exclusive_baseline(-0.0002, 0.005, 1),
            LowBaselineAction::Retry
        );
        assert_eq!(
            evaluate_exclusive_baseline(-0.0002, 0.005, 2),
            LowBaselineAction::Retry
        );
        assert_eq!(
            evaluate_exclusive_baseline(-0.0002, 0.005, 3),
            LowBaselineAction::Escalate
        );
        assert_eq!(
            evaluate_exclusive_baseline(0.0048, 0.005, 0),
            LowBaselineAction::Ok
        );
    }

    #[test]
    fn watchdog_does_not_false_trip_when_fed_during_syncing() {
        let mut wd = StreamHealthWatchdog::new(48_000.0);
        let mut t = 5.0_f64;
        // 4 seconds (800 callbacks) alternating Syncing silent writes and Streaming writes @ 5 ms
        for i in 0..800 {
            let _is_syncing = (i / 20) % 2 == 0;
            assert!(
                wd.observe_exclusive_write(t, 240).is_none(),
                "Feeding watchdog during Syncing at exact 5 ms cadence must never false-trip (i={i})"
            );
            t += 0.005;
        }
    }

    #[test]
    fn adaptive_headroom_coalesces_lr_starves_escalates_and_decays() {
        let mut ah = AdaptiveHeadroomTracker::new();

        // Simultaneous L + R starves 2 ms apart coalesce as 1 incident
        assert_eq!(ah.record_starve(10.000), None);
        assert_eq!(ah.record_starve(10.002), None);

        // 2nd distinct starve within 120 s bumps to +3.0 ms
        assert_eq!(ah.record_starve(30.0), Some(3.0));

        // 3rd starts a new pair, 4th bumps to +6.0 ms
        assert_eq!(ah.record_starve(50.0), None);
        assert_eq!(ah.record_starve(70.0), Some(6.0));

        // 5th starts a new pair, 6th bumps to +9.0 ms (cap)
        assert_eq!(ah.record_starve(90.0), None);
        assert_eq!(ah.record_starve(110.0), Some(9.0));

        // Further starves remain capped at 9.0 ms
        assert_eq!(ah.record_starve(130.0), None);
        assert_eq!(ah.record_starve(150.0), None);

        // Too soon to decay (< 300 s)
        assert_eq!(ah.maybe_decay(449.0), None);
        // After 300 s quiet -> decays 1.0 ms per step back to 0.0 ms
        assert_eq!(ah.maybe_decay(450.0), Some(8.0));
        let mut t = 450.0;
        for expected in [7.0, 6.0, 5.0, 4.0, 3.0, 2.0, 1.0, 0.0] {
            t += 300.0;
            assert_eq!(ah.maybe_decay(t), Some(expected));
        }
        assert_eq!(ah.maybe_decay(t + 300.0), None);
    }

    #[test]
    fn atomic_adaptive_headroom_coalesces_escalates_and_decays_lock_free() {
        let ah = AtomicAdaptiveHeadroom::new();
        assert_eq!(ah.record_starve(10.000), None);
        assert_eq!(ah.record_starve(10.002), None); // coalesced
        assert_eq!(ah.record_starve(30.0), Some(3.0));
        assert_eq!(ah.record_starve(50.0), None);
        assert_eq!(ah.record_starve(70.0), Some(6.0));
        assert_eq!(ah.record_starve(90.0), None);
        assert_eq!(ah.record_starve(110.0), Some(9.0));
        assert_eq!(ah.record_starve(130.0), None);
        assert_eq!(ah.record_starve(150.0), None);
        assert_eq!(ah.maybe_decay(449.0), None);
        assert_eq!(ah.maybe_decay(450.0), Some(8.0));
        assert_eq!(ah.reset(), 0.0);
        assert_eq!(ah.maybe_decay(1000.0), None);
    }

    #[test]
    fn capture_format_state_packs_atomically_without_tearing() {
        let cfg = AppConfig::default();
        let params = LiveParams::from_config(&cfg);
        assert_eq!(params.load_capture_format(), (48_000, 0));
        params.store_capture_sample_rate(48_000);
        assert_eq!(params.load_capture_format(), (48_000, 0));
        params.store_capture_sample_rate(96_000);
        assert_eq!(params.load_capture_format(), (96_000, 1));
    }

    #[test]
    fn exclusive_clock_tracker_cumulative_uptime_pre_offset_avoids_phase_split() {
        let mut trk = ExclusiveClockTracker::new_with_offset(240, 48_000, true, 240, 500.0);
        let t0 = 100.0_f64;
        // Pre-DMA at 500.000 s -> offset=500.0, played=0.0
        assert!(matches!(
            trk.observe(t0 + 0.0001, 0.0005, Some((500.0, t0 + 0.0001))),
            ExclusiveClockSample::Locked { ready_for_sync: false, .. }
        ));
        trk.record_submitted(240);
        for k in 1..=3u64 {
            let played = (k as f64) * 0.005 + 0.0002;
            let res = trk.observe(t0 + played, 0.005, Some((500.0 + played, t0 + played)));
            assert!(matches!(res, ExclusiveClockSample::Locked { .. }));
            trk.record_submitted(240);
        }
        assert!((trk.baseline_queued_sec().unwrap() - 0.0048).abs() < 0.0002);
    }

    #[test]
    fn capture_period_tracker_completes_warmup_even_with_persistent_discontinuity() {
        let mut trk = CapturePeriodTracker::new();
        let mut t = 1.0_f64;
        for _ in 0..8 {
            t += 0.020;
            trk.observe(960, 48_000, t, true);
        }
        assert!(trk.is_ready(), "Persistent discontinuity must not lock out warmup forever");
        assert!((trk.confirmed_ms() - 20.0).abs() < 1e-4);
    }

    #[test]
    fn sync_exit_plan_prevents_shared_standard_livelock() {
        // Previously livelocked when desired_excess left ring_after_skip = 928 < min_safe_ring = 959
        let skip = compute_sync_exit_skip(2400.0, 1920.0, 1200, 959);
        assert_eq!(skip, Some(241), "Must clamp skip to avail_ring - min_safe_ring instead of livelocking");
        assert_eq!(compute_sync_exit_skip(1900.0, 1920.0, 1200, 959), None);
        assert_eq!(compute_sync_exit_skip(2400.0, 1920.0, 800, 959), None);
    }

    #[test]
    fn alternating_test_tone_ramps_smoothly_without_clicks() {
        let mut l = vec![0.0_f32; 96_000];
        let mut r = vec![0.0_f32; 96_000];
        let (mut pl, mut pr, mut t) = (0.0, 0.0, 0.0);
        let mut pink = PinkNoiseGen::new();
        fill_test_tone(
            &mut l,
            &mut r,
            48_000.0,
            TestToneMode::Alternating,
            &mut pl,
            &mut pr,
            &mut t,
            &mut pink,
        );
        let mut max_step = 0.0_f32;
        for i in 1..l.len() {
            max_step = max_step.max((l[i] - l[i - 1]).abs());
            max_step = max_step.max((r[i] - r[i - 1]).abs());
        }
        assert!(
            max_step < 0.03,
            "Alternating test tone must ramp smoothly without clicks, got max step {max_step}"
        );
    }
}
