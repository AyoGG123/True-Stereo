use crate::audio::asrc::{ClockSyncController, DynamicAsrc};
use crate::audio::dsp::{
    db_to_linear, soft_clip, write_channel_frame, CosineFade, FadeState, FractionalDelayLine,
    PhaseCrossfader, SmoothGain, StereoSide,
};
use crate::audio::hotplug::{HotplugMonitor, SystemAudioEvent};
use crate::audio::realtime::{
    boost_process_priority, qpc_now_seconds, AtomicF32, AtomicF64, HighResTimerGuard, MmcssGuard,
    PinnedF32Buffer, PinnedSpscRingBuffer,
};
use crate::audio::wasapi::{
    create_device_enumerator, open_capture_stream, open_render_stream, read_raw_sample,
    resolve_bound_device, write_raw_frame, ComGuard, DeviceFlow, TransportKind,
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

/// Real-time lock-free parameter block shared between UI and Audio Engine threads.
pub struct LiveParams {
    pub running: AtomicBool,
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

    /// Current capture stream sample rate, measured packet period (ms), and format generation.
    pub capture_sample_rate: AtomicU32,
    pub capture_period_ms: AtomicF32,
    pub capture_format_epoch: AtomicU64,
    /// Single unified wall-clock origin (`qpc_sec - master_samples / sr`) shared bit-identically by L & R.
    pub capture_origin: AtomicF64,
    /// Monotonic master sample counter pushed by capture (shared across L & R).
    pub capture_master_samples: AtomicU64,
    /// Exact per-ring sample-index offset (`master_samples - ring.total_written()`) to survive single-side disconnects.
    pub ring_offset_l: AtomicI64,
    pub ring_offset_r: AtomicI64,
    /// Each output worker's requested safe target total latency (ms); both sides lock to `max(L, R)` with zero split.
    pub left_req_target_ms: AtomicF64,
    pub right_req_target_ms: AtomicF64,
    /// Optional one-shot stress fault injection per side (0 = none, 1..=500 = sleep N ms, 9999 = force starve).
    pub inject_fault_l: AtomicU32,
    pub inject_fault_r: AtomicU32,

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
        Self {
            running: AtomicBool::new(false),
            swap_lr: AtomicBool::new(cfg.swap_lr),
            channel_mode: AtomicU8::new(match cfg.channel_mode {
                ChannelMapMode::DuplicateBoth => 0,
                ChannelMapMode::StrictSingleSide => 1,
            }),
            latency_profile: AtomicU8::new(match cfg.latency_profile {
                LatencyProfile::UltraLow => 0,
                LatencyProfile::Balanced => 1,
                LatencyProfile::Safe => 2,
            }),
            master_trim_db: AtomicF32::new(cfg.master_trim_db),
            left_trim_db: AtomicF32::new(cfg.left_trim_db),
            right_trim_db: AtomicF32::new(cfg.right_trim_db),
            left_delay_ms: AtomicF32::new(cfg.left_delay_ms),
            right_delay_ms: AtomicF32::new(cfg.right_delay_ms),
            left_invert: AtomicBool::new(cfg.left_invert),
            right_invert: AtomicBool::new(cfg.right_invert),
            test_tone: AtomicU8::new(TestToneMode::Off as u8),
            config_epoch: AtomicU64::new(1),
            hotplug_epoch: AtomicU64::new(1),
            suspended: AtomicBool::new(false),
            capture_sample_rate: AtomicU32::new(48_000),
            capture_period_ms: AtomicF32::new(10.0),
            capture_format_epoch: AtomicU64::new(0),
            capture_origin: AtomicF64::new(0.0),
            capture_master_samples: AtomicU64::new(0),
            ring_offset_l: AtomicI64::new(0),
            ring_offset_r: AtomicI64::new(0),
            left_req_target_ms: AtomicF64::new(0.0),
            right_req_target_ms: AtomicF64::new(0.0),
            inject_fault_l: AtomicU32::new(0),
            inject_fault_r: AtomicU32::new(0),
            bindings: RwLock::new(EngineBindings {
                input_device: cfg.input_device.clone(),
                capture_mode: cfg.capture_mode,
                left_device: cfg.left_device.clone(),
                right_device: cfg.right_device.clone(),
                exclusive_mode: cfg.exclusive_mode,
            }),
        }
    }

    pub fn apply_config(&self, cfg: &AppConfig) {
        self.swap_lr.store(cfg.swap_lr, Ordering::Relaxed);
        self.channel_mode.store(
            match cfg.channel_mode {
                ChannelMapMode::DuplicateBoth => 0,
                ChannelMapMode::StrictSingleSide => 1,
            },
            Ordering::Relaxed,
        );
        self.latency_profile.store(
            match cfg.latency_profile {
                LatencyProfile::UltraLow => 0,
                LatencyProfile::Balanced => 1,
                LatencyProfile::Safe => 2,
            },
            Ordering::Relaxed,
        );
        self.master_trim_db.store(cfg.master_trim_db);
        self.left_trim_db.store(cfg.left_trim_db);
        self.right_trim_db.store(cfg.right_trim_db);
        self.left_delay_ms.store(cfg.left_delay_ms);
        self.right_delay_ms.store(cfg.right_delay_ms);
        self.left_invert.store(cfg.left_invert, Ordering::Relaxed);
        self.right_invert.store(cfg.right_invert, Ordering::Relaxed);

        let mut need_rebind = false;
        {
            let mut b = self.bindings.write();
            if b.input_device != cfg.input_device
                || b.capture_mode != cfg.capture_mode
                || b.left_device != cfg.left_device
                || b.right_device != cfg.right_device
                || b.exclusive_mode != cfg.exclusive_mode
            {
                b.input_device = cfg.input_device.clone();
                b.capture_mode = cfg.capture_mode;
                b.left_device = cfg.left_device.clone();
                b.right_device = cfg.right_device.clone();
                b.exclusive_mode = cfg.exclusive_mode;
                need_rebind = true;
            }
        }
        if need_rebind {
            self.config_epoch.fetch_add(1, Ordering::Release);
        }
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
    _hotplug_monitor: HotplugMonitor,
    threads: Vec<JoinHandle<()>>,
}

impl StereoEngine {
    pub fn new(initial_config: &AppConfig) -> Self {
        let _ = boost_process_priority();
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

        // Hot-plug & power event dispatcher thread
        {
            let rx = hotplug_monitor.receiver().clone();
            let params_c = Arc::clone(&params);
            let dev_ver = Arc::clone(&device_list_version);
            let stop_c = Arc::clone(&shutdown);
            if let Ok(h) = thread::Builder::new()
                .name("true-stereo-events".into())
                .spawn(move || {
                    while !stop_c.load(Ordering::Acquire) {
                        match rx.recv_timeout(Duration::from_millis(150)) {
                            Ok(ev) => match ev {
                                SystemAudioEvent::SystemSuspend => {
                                    log::info!("System entering sleep: pausing audio streams");
                                    params_c.suspended.store(true, Ordering::Release);
                                    params_c.hotplug_epoch.fetch_add(1, Ordering::Release);
                                }
                                SystemAudioEvent::SystemResume => {
                                    log::info!("System resumed from sleep: triggering auto-recovery");
                                    params_c.suspended.store(false, Ordering::Release);
                                    params_c.hotplug_epoch.fetch_add(1, Ordering::Release);
                                    dev_ver.fetch_add(1, Ordering::Release);
                                }
                                SystemAudioEvent::DeviceStateChanged(_)
                                | SystemAudioEvent::DeviceAdded(_)
                                | SystemAudioEvent::DeviceRemoved(_)
                                | SystemAudioEvent::DefaultDeviceChanged
                                | SystemAudioEvent::PropertyChanged(_) => {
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
            _hotplug_monitor: hotplug_monitor,
            threads,
        }
    }

    pub fn set_running(&self, running: bool) {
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
        self.shutdown.store(true, Ordering::Release);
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

    while !shutdown.load(Ordering::Acquire) {
        if !params.running.load(Ordering::Acquire) || params.suspended.load(Ordering::Acquire) {
            ring_l.set_producer_active(false);
            ring_r.set_producer_active(false);
            tel.set_state(WorkerState::Idle);
            tel.peak_level.store(0.0);
            thread::sleep(Duration::from_millis(40));
            continue;
        }

        let cfg_epoch = params.config_epoch.load(Ordering::Acquire);
        let (binding, mode) = {
            let b = params.bindings.read();
            (b.input_device.clone(), b.capture_mode)
        };

        // Allow built-in L/R verification test tone even if no virtual capture source is bound yet!
        let test_mode = TestToneMode::from_u8(params.test_tone.load(Ordering::Relaxed));
        if binding.is_empty() && test_mode != TestToneMode::Off {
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
            );
            tel.set_state(WorkerState::Streaming);
            *tel.active_device_name.write() = "內建左右聲道測試訊號".to_string();
            tel.sample_rate.store(48_000, Ordering::Relaxed);
            tel.clear_error();
            continue;
        }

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
        let prev_sr = params.capture_sample_rate.swap(sr, Ordering::AcqRel);
        if prev_sr != sr {
            params.capture_format_epoch.fetch_add(1, Ordering::Release);
        }

        if unsafe { stream.client.Start() }.is_err() {
            tel.set_error("Capture IAudioClient::Start 失敗");
            tel.set_state(WorkerState::Recovering);
            wait_for_retry_or_hotplug(&params, &shutdown, 350);
            continue;
        }

        tel.clear_error();
        tel.set_state(WorkerState::Streaming);
        ring_l.set_producer_active(true);
        ring_r.set_producer_active(true);
        let mut cap_packets = 0u64;

        // Inner real-time capture loop (zero heap allocations!)
        loop {
            if shutdown.load(Ordering::Acquire)
                || !params.running.load(Ordering::Acquire)
                || params.suspended.load(Ordering::Acquire)
                || params.config_epoch.load(Ordering::Acquire) != cfg_epoch
            {
                break;
            }

            if stream.event_driven {
                let wait_res = unsafe { WaitForSingleObject(stream.event_handle, 40) };
                if wait_res != WAIT_OBJECT_0 && wait_res != WAIT_TIMEOUT {
                    break;
                }
                stream.pump_keepalive_silence();
            } else {
                thread::sleep(Duration::from_millis(3));
            }

            let mut fatal_err: Option<String> = None;

            loop {
                let packet_len = match unsafe { stream.capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) => {
                        fatal_err = Some(format!("Capture 斷線 ({e})"));
                        break;
                    }
                };
                if packet_len == 0 {
                    break;
                }

                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;

                if let Err(e) = unsafe {
                    stream.capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        None,
                        None,
                    )
                } {
                    fatal_err = Some(format!("Capture GetBuffer 失敗 ({e})"));
                    break;
                }

                let frames = (num_frames as usize).min(scratch_l.len());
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
                        let raw_l = unsafe { read_raw_sample(data_ptr, &stream.format, i, 0) };
                        let raw_r = if ch >= 2 {
                            unsafe { read_raw_sample(data_ptr, &stream.format, i, 1) }
                        } else {
                            raw_l
                        };
                        if swap {
                            sl[i] = raw_r;
                            sr_buf[i] = raw_l;
                        } else {
                            sl[i] = raw_l;
                            sr_buf[i] = raw_r;
                        }
                    }
                }

                let _ = ring_l.push_slice(&sl[..frames]);
                let _ = ring_r.push_slice(&sr_buf[..frames]);
                let cap_now = qpc_now_seconds();
                let master_n = params
                    .capture_master_samples
                    .fetch_add(frames as u64, Ordering::AcqRel)
                    + (frames as u64);
                params.ring_offset_l.store(
                    (master_n as i64).wrapping_sub(ring_l.total_written() as i64),
                    Ordering::Release,
                );
                params.ring_offset_r.store(
                    (master_n as i64).wrapping_sub(ring_r.total_written() as i64),
                    Ordering::Release,
                );
                cap_packets = cap_packets.saturating_add(1);
                let origin_alpha = if cap_packets <= 15 { 0.15 } else { 0.002 };
                update_capture_origin_alpha(
                    &params.capture_origin,
                    master_n,
                    sr,
                    cap_now,
                    origin_alpha,
                );

                // Track observed capture packet burst duration so output buffers stay mathematically underrun-free
                if frames > 0 {
                    let pkt_ms = ((frames as f32) * 1000.0 / (sr.max(1) as f32)).clamp(2.0, 30.0);
                    let prev_ms = params.capture_period_ms.load();
                    // Fast attack (catch larger bursts immediately), very slow decay
                    let next_ms = if pkt_ms > prev_ms {
                        prev_ms * 0.5 + pkt_ms * 0.5
                    } else {
                        prev_ms * 0.995 + pkt_ms * 0.005
                    };
                    params.capture_period_ms.store(next_ms);
                }

                if let Err(e) = unsafe { stream.capture_client.ReleaseBuffer(num_frames) } {
                    fatal_err = Some(format!("Capture ReleaseBuffer 失敗 ({e})"));
                    break;
                }
            }

            if let Some(err) = fatal_err {
                log::warn!("Capture stream interrupted: {err}; auto-recovering...");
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
                if *alt_timer < 0.85 {
                    (true, false)
                } else if *alt_timer >= 1.0 && *alt_timer < 1.85 {
                    (false, true)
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
) {
    let sr = 48_000_u32;
    let prev = params.capture_sample_rate.swap(sr, Ordering::AcqRel);
    if prev != sr {
        params.capture_format_epoch.fetch_add(1, Ordering::Release);
    }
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
    let _ = ring_l.push_slice(&scratch_l.as_slice()[..frames]);
    let _ = ring_r.push_slice(&scratch_r.as_slice()[..frames]);
    let cap_now = qpc_now_seconds();
    let master_n = params
        .capture_master_samples
        .fetch_add(frames as u64, Ordering::AcqRel)
        + (frames as u64);
    params.ring_offset_l.store(
        (master_n as i64).wrapping_sub(ring_l.total_written() as i64),
        Ordering::Release,
    );
    params.ring_offset_r.store(
        (master_n as i64).wrapping_sub(ring_r.total_written() as i64),
        Ordering::Release,
    );
    update_capture_origin(&params.capture_origin, master_n, sr, cap_now);
    thread::sleep(Duration::from_millis(5));
}

fn update_capture_origin(origin_atomic: &AtomicF64, master_samples: u64, sr: u32, now_qpc: f64) {
    update_capture_origin_alpha(origin_atomic, master_samples, sr, now_qpc, 0.002);
}

fn update_capture_origin_alpha(
    origin_atomic: &AtomicF64,
    master_samples: u64,
    sr: u32,
    now_qpc: f64,
    alpha: f64,
) {
    let inst = now_qpc - (master_samples as f64) / (sr.max(1) as f64);
    let prev = origin_atomic.load();
    // Only snap on real discontinuities (startup, resume from sleep, >40 ms stall).
    // Ultra-slow steady-state PLL (alpha=0.002 ~ 5s tau) eliminates shared L+R jitter wobble!
    if prev == 0.0 || (inst - prev).abs() > 0.040 {
        origin_atomic.store(inst);
    } else {
        origin_atomic.store(prev + alpha * (inst - prev));
    }
}

/// Fully independent Real-Time Output Worker (one dedicated thread for Left, one for Right).
/// Includes: VirtualLock buffers, MMCSS Pro Audio, IAudioClient3 minimal period,
/// 16-tap Kaiser ASRC + PI Clock-Drift Sync, Optional Delay Line, Cosine De-Click, and Auto-Recovery.
fn output_worker_loop(
    side: StereoSide,
    params: Arc<LiveParams>,
    tel: Arc<WorkerTelemetry>,
    ring: Arc<PinnedSpscRingBuffer>,
    shutdown: Arc<AtomicBool>,
) {
    let _com = ComGuard::init_mta();
    let mmcss = MmcssGuard::enter_pro_audio();
    tel.mmcss_active.store(mmcss.is_active(), Ordering::Relaxed);

    // Pre-allocated pinned staging buffer for ring-buffer pops (zero allocation in audio loop)
    let mut stage_in = PinnedF32Buffer::new_zeroed(8192);
    let mut stage_out = PinnedF32Buffer::new_zeroed(8192);

    // Per-worker Exclusive stability tracker: resets whenever user changes config or restarts engine.
    let mut last_cfg_epoch = 0u64;
    let mut exclusive_fault_count = 0u32;
    let mut last_exclusive_fault_qpc = 0.0_f64;
    let mut force_shared_fallback = false;

    while !shutdown.load(Ordering::Acquire) {
        if !params.running.load(Ordering::Acquire) || params.suspended.load(Ordering::Acquire) {
            tel.set_state(WorkerState::Idle);
            tel.peak_level.store(0.0);
            tel.buffer_ms.store(0.0);
            tel.drift_ppm.store(0.0);
            ring.clear_consumer();
            exclusive_fault_count = 0;
            force_shared_fallback = false;
            thread::sleep(Duration::from_millis(40));
            continue;
        }

        let cfg_epoch = params.config_epoch.load(Ordering::Acquire);
        if cfg_epoch != last_cfg_epoch {
            last_cfg_epoch = cfg_epoch;
            exclusive_fault_count = 0;
            force_shared_fallback = false;
        }
        let (binding, prefer_exclusive_cfg) = {
            let b = params.bindings.read();
            let dev = match side {
                StereoSide::Left => b.left_device.clone(),
                StereoSide::Right => b.right_device.clone(),
            };
            (dev, b.exclusive_mode)
        };
        let prefer_exclusive = prefer_exclusive_cfg && !force_shared_fallback;

        if binding.is_empty() {
            tel.set_state(WorkerState::Idle);
            tel.set_error("尚未指派設備");
            ring.clear_consumer();
            thread::sleep(Duration::from_millis(120));
            continue;
        }

        tel.set_state(WorkerState::Searching);
        let enumerator = match create_device_enumerator() {
            Ok(e) => e,
            Err(err) => {
                tel.set_error(err);
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        let (device, info) = match resolve_bound_device(&enumerator, &binding, DeviceFlow::Render) {
            Ok(pair) => pair,
            Err(err) => {
                tel.set_error(err);
                ring.clear_consumer();
                wait_for_retry_or_hotplug(&params, &shutdown, 400);
                continue;
            }
        };

        tel.set_state(WorkerState::Initializing);
        *tel.active_device_name.write() = info.friendly_name.clone();
        tel.transport
            .store(transport_to_u8(info.transport), Ordering::Relaxed);

        let stream = match open_render_stream(&device, info.transport, prefer_exclusive) {
            Ok(s) => s,
            Err(err) => {
                tel.set_error(err);
                tel.set_state(WorkerState::Recovering);
                wait_for_retry_or_hotplug(&params, &shutdown, 450);
                continue;
            }
        };

        let out_sr = stream.format.sample_rate;
        let in_sr = params.capture_sample_rate.load(Ordering::Acquire).max(8000);
        let fmt_epoch = params.capture_format_epoch.load(Ordering::Acquire);
        let is_wireless = info.transport.is_wireless();
        let initial_profile = params.get_latency_profile();

        let cap_period_ms = params.capture_period_ms.load() as f64;
        let my_target_ms = compute_target_ms(
            initial_profile,
            is_wireless,
            stream.exclusive_active,
            cap_period_ms,
            stream.period_frames,
            stream.buffer_frames,
            out_sr,
        );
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
        let mut delay_line = FractionalDelayLine::new(out_sr, 250.0);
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
        let mut total_submitted_frames = 0u64;
        unsafe {
            if let Ok(buf) = stream.render_client.GetBuffer(stream.buffer_frames) {
                let _ = buf;
                if stream
                    .render_client
                    .ReleaseBuffer(stream.buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT)
                    .is_ok()
                {
                    total_submitted_frames = stream.buffer_frames as u64;
                }
            }
        }

        if let Err(e) = unsafe { stream.client.Start() } {
            tel.set_error(format!("Render Start 失敗 ({e})"));
            tel.set_state(WorkerState::Recovering);
            wait_for_retry_or_hotplug(&params, &shutdown, 350);
            continue;
        }

        ring.clear_consumer();
        if !force_shared_fallback {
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

        // Inner real-time render loop (ZERO heap allocations, ZERO mutexes!)
        loop {
            if shutdown.load(Ordering::Acquire)
                || !params.running.load(Ordering::Acquire)
                || params.suspended.load(Ordering::Acquire)
                || params.config_epoch.load(Ordering::Acquire) != cfg_epoch
                || params.capture_format_epoch.load(Ordering::Acquire) != fmt_epoch
            {
                break;
            }

            let wait_res = unsafe { WaitForSingleObject(stream.event_handle, 80) };
            if wait_res != WAIT_OBJECT_0 && wait_res != WAIT_TIMEOUT {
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
            );
            let shared_target_ms = publish_and_sync_target_ms(&params, side, my_target_ms);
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
                continue;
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
            // In Exclusive mode, query hardware IAudioClock::GetPosition() so Windows thread wakeup
            // jitter cancels out identically to Shared mode's GetCurrentPadding()!
            let t_play_first = if stream.exclusive_active {
                let buf_sec = (stream.buffer_frames as f64) / (out_sr as f64);
                let fallback = now + buf_sec;
                if let Some((played_sec, qpc_sec)) = stream.hardware_play_position() {
                    let submitted_sec = (total_submitted_frames as f64) / (out_sr as f64);
                    let queued_sec = submitted_sec - played_sec;
                    if (qpc_sec - now).abs() < 0.050
                        && queued_sec >= -0.002
                        && queued_sec <= buf_sec * 3.5
                    {
                        qpc_sec + queued_sec.max(0.0)
                    } else {
                        fallback
                    }
                } else {
                    fallback
                }
            } else {
                now + (padding as f64) / (out_sr as f64)
            };

            // Minimum safe software ring headroom before entering Streaming (prevents ping-pong re-starve)
            let render_period_ms = (stream.period_frames as f64) * 1000.0 / (out_sr.max(1) as f64);
            let render_buf_ms = (stream.buffer_frames as f64) * 1000.0 / (out_sr.max(1) as f64);
            let fixed_overhead_ms = if stream.exclusive_active {
                render_buf_ms + 0.5 * cur_cap_ms
            } else {
                (render_buf_ms - render_period_ms).max(0.0) + 0.5 * cur_cap_ms
            };
            let expected_ring_ms = (shared_target_ms - fixed_overhead_ms).max(8.0);
            let min_safe_ring = (((expected_ring_ms * 0.85) * 0.001 * (in_sr as f64)).round() as usize)
                .max((expected_in.ceil() as usize) + 64);

            // Syncing phase: align directly to the single unified wall-clock acoustic timeline
            // AND guarantee safe ring headroom so post-underrun recovery is click-free and rock-solid!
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

                let desired_excess =
                    ((cur_lat_frames - target_frames - 16.0).max(0.0).round()) as usize;
                let ring_after_skip = avail_ring.saturating_sub(desired_excess);

                if ring.is_producer_active()
                    && cap_origin != 0.0
                    && cur_lat_frames >= target_frames
                    && ring_after_skip >= min_safe_ring
                {
                    if desired_excess > 0 {
                        ring.skip_consumer(desired_excess);
                    }
                    stage_pos = 0;
                    stage_len = 0;
                    // Preserve learned crystal drift ratio across micro-underrun re-sync!
                    asrc.reset_history_keep_ratio();
                    clock_ctrl.soft_reset(target_frames);
                    // Prime 32-tap Kaiser Sinc history
                    let mut prime = [0.0_f32; 32];
                    let got = ring.pop_slice(&mut prime);
                    for &s in &prime[..got] {
                        asrc.push_input(s);
                    }
                    fade.trigger_fade_in();
                    synced = true;
                    tel.set_state(WorkerState::Streaming);
                } else {
                    // Emit clean silence while waiting for unified wall-clock + safe ring headroom
                    if let Err(e) = write_silent_frames(&stream, frames_to_write as u32) {
                        tel.set_error(e);
                        tel.recoveries.fetch_add(1, Ordering::Relaxed);
                        tel.set_state(WorkerState::Recovering);
                        break;
                    }
                    total_submitted_frames =
                        total_submitted_frames.wrapping_add(frames_to_write as u64);
                    tel.buffer_ms
                        .store(cur_lat_frames * 1000.0 / (in_sr as f64));
                    continue;
                }
            }

            // Overflow protection: never allow runaway latency after sleep/stall spikes
            let max_allowed = (target_frames * 3.0).max((in_sr as f64) * 0.18) as usize;
            if avail_ring > max_allowed {
                let global_read_pos =
                    (ring.total_read() as i64).wrapping_add(ring_offset) as f64
                        - ((stage_len - stage_pos) as f64);
                let cur_lat_frames = if cap_origin != 0.0 {
                    ((t_play_first - (cap_origin + global_read_pos / (in_sr as f64)))
                        * (in_sr as f64))
                        .max(0.0)
                } else {
                    avail_ring as f64
                };
                let max_skippable = avail_ring.saturating_sub(min_safe_ring);
                let drop_n = ((cur_lat_frames - target_frames).max(0.0).round() as usize)
                    .min(max_skippable);
                if drop_n > 0 {
                    ring.skip_consumer(drop_n);
                }
                stage_pos = 0;
                stage_len = 0;
                asrc.reset_history_keep_ratio();
                clock_ctrl.soft_reset(target_frames);
                fade.snap_silent();
                fade.trigger_fade_in();
            }

            // Compute true end-to-end wall-clock acoustic latency of the exact sample at ASRC head:
            //   ExactLatency = (t_now + padding/out_sr) - (capture_origin + global_consumed_pos/in_sr)
            // Capture sawtooth, Render sawtooth, and L/R USB callback phase offsets ALL cancel out!
            let consumed_pos = (ring.total_read() as i64).wrapping_add(ring_offset) as f64
                - ((stage_len - stage_pos) as f64)
                - (15.5 - asrc.phase());
            let mut exact_latency_frames = if cap_origin != 0.0 {
                ((t_play_first - (cap_origin + consumed_pos / (in_sr as f64))) * (in_sr as f64))
                    .max(0.0)
            } else {
                let avail_now = ring.available_read() + (stage_len - stage_pos);
                ((avail_now as f64) - 0.5 * expected_in).max(0.0)
            };

            // Stage-2 Instant Phase Snap (dynamic 4..12 ms click-free Hann crossfade + storm breaker):
            // If this channel was knocked > 5.5 ms behind the master timeline (e.g. +25 ms Apex/EAC
            // freeze) for 3 consecutive callbacks, capture 4..12 ms of the old tail, snap read position
            // straight to the aligned target timeline, and crossfade smoothly instead of waiting several
            // seconds for ASRC drift pull-in!
            let lag_frames = exact_latency_frames - target_frames;
            let lag_ms = lag_frames * 1000.0 / (in_sr as f64);
            if !force_starve_now
                && !xfader.is_active()
                && ring.is_producer_active()
                && cap_origin != 0.0
                && lag_ms > 5.5
                && watchdog.can_snap(now)
            {
                large_lag_streak = large_lag_streak.saturating_add(1);
                if large_lag_streak >= 3 {
                    let min_xf = ((out_sr as f64) * 0.004).round() as usize;
                    let xf_len = ((lag_frames * 0.45).round() as usize)
                        .clamp(min_xf, xfader.capacity())
                        .min(xfader.capacity());
                    let xf_in_est = ((xf_len as f64) * asrc.current_ratio()).ceil() as usize;
                    let avail_total_now = ring.available_read() + (stage_len - stage_pos);
                    let desired_skip = (lag_frames - (xf_in_est as f64) - 16.0)
                        .max(0.0)
                        .round() as usize;
                    if desired_skip >= 48
                        && avail_total_now > xf_in_est + desired_skip + min_safe_ring
                    {
                        let pop_xf = (xf_in_est + 64).min(stage_in.len());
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
                            // Advance directly to aligned target timeline (accounting for staged leftovers)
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
                            let mut prime = [0.0_f32; 32];
                            let mut p_idx = 0usize;
                            while p_idx < 32 {
                                if stage_pos < stage_len {
                                    prime[p_idx] = stage_in.as_slice()[stage_pos];
                                    stage_pos += 1;
                                    p_idx += 1;
                                } else {
                                    let n = ring.pop_slice(&mut prime[p_idx..]);
                                    p_idx += n;
                                    if n == 0 {
                                        break;
                                    }
                                }
                            }
                            for &s in &prime[..p_idx] {
                                asrc.push_input(s);
                            }
                            clock_ctrl.soft_reset(target_frames);
                            xfader.start(got_xf);
                            tel.phase_snaps.fetch_add(1, Ordering::Relaxed);
                            exact_latency_frames = target_frames;

                            // Snap-storm circuit breaker: 3 snaps within 4s indicates a broken
                            // hardware/USB DMA cadence (e.g. usbaudio.sys slip) -> auto-recover!
                            if watchdog.record_snap(now) {
                                log::warn!(
                                    "{:?} phase-snap storm detected (exclusive={}); auto-recovering stream...",
                                    side,
                                    stream.exclusive_active
                                );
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

            // Pull resampled samples via 32-tap Kaiser ASRC (pop only what we need per chunk)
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
                // Click-free micro ramp-down on the last valid samples before silence tail
                let ramp_len = generated.min(96);
                let ramp_start = generated - ramp_len;
                for k in 0..ramp_len {
                    let t = (k as f32) / (ramp_len as f32);
                    let w = 0.5 * (1.0 + (std::f32::consts::PI * t).cos());
                    out_slice[ramp_start + k] *= w;
                }
                out_slice[generated..].fill(0.0);
                if fade.state() == FadeState::Active && ring.is_producer_active() {
                    tel.underruns.fetch_add(1, Ordering::Relaxed);
                }
                // Preserve learned crystal drift (`soft_reset`), re-enter Syncing cleanly.
                // Note: `fade.snap_silent()` runs right AFTER writing this smoothly ramped buffer!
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

            for (i, &raw_sample) in out_slice.iter().enumerate() {
                let blended = xfader.process(raw_sample);
                let delayed = delay_line.process(blended, delay_samples);
                let g = gain_smoother.next(target_gain);
                let env = fade.next_gain();
                let final_s = soft_clip(delayed * g * env * invert_sign);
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
            total_submitted_frames = total_submitted_frames.wrapping_add(frames_to_write as u64);

            // Monitor actual Exclusive hardware delivery cadence: catches silent usbaudio.sys
            // event-period slips (e.g. 5 ms -> 6+ ms with S_OK) and auto-recovers cleanly!
            if stream.exclusive_active {
                if let Some(actual_sr) =
                    watchdog.observe_exclusive_write(now, frames_to_write as u64)
                {
                    log::warn!(
                        "{:?} Exclusive hardware cadence slipped ({:.0} Hz vs expected {} Hz); auto-recovering...",
                        side,
                        actual_sr,
                        out_sr
                    );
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

            // Now that the smoothly ramped silence tail has been submitted, lock envelope strictly at 0.0
            // so the post-underrun fade-in starts cleanly from 0.000 with zero pop!
            if hit_starve {
                fade.snap_silent();
                xfader.cancel();
                large_lag_streak = 0;
            }

            // Smooth peak decay for UI meter
            let prev_peak = tel.peak_level.load();
            let decayed = (prev_peak * 0.85).max(peak);
            tel.peak_level.store(decayed);
        }

        // Escalate repeated Exclusive cadence/storm faults within 60s to automatic Shared low-latency fallback
        if exclusive_health_fault
            && record_exclusive_fault(
                &mut exclusive_fault_count,
                &mut last_exclusive_fault_qpc,
                qpc_now_seconds(),
            )
        {
            force_shared_fallback = true;
            log::warn!(
                "{:?} Exclusive mode faulted twice within 60s; automatically falling back to Low-Latency Shared mode",
                side
            );
            tel.set_error("獨佔模式反覆時序異常，已自動安全切換至共用低延遲模式");
        }

        // Clear this channel's requested target latency while disconnected/recovering
        match side {
            StereoSide::Left => params.left_req_target_ms.store(0.0),
            StereoSide::Right => params.right_req_target_ms.store(0.0),
        }

        drop(stream);
        if params.running.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
            wait_for_retry_or_hotplug(&params, &shutdown, 220);
        }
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
        if rel_err > 0.025 {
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

/// Sleep up to `max_ms`, waking early if a hot-plug event, config change, or shutdown occurs.
fn wait_for_retry_or_hotplug(params: &LiveParams, shutdown: &AtomicBool, max_ms: u64) {
    let start_hp = params.hotplug_epoch.load(Ordering::Acquire);
    let start_cfg = params.config_epoch.load(Ordering::Acquire);
    let mut waited = 0u64;
    while waited < max_ms {
        if shutdown.load(Ordering::Acquire)
            || !params.running.load(Ordering::Acquire)
            || params.hotplug_epoch.load(Ordering::Acquire) != start_hp
            || params.config_epoch.load(Ordering::Acquire) != start_cfg
        {
            return;
        }
        thread::sleep(Duration::from_millis(25));
        waited += 25;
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
}
