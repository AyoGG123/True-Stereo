use crate::config::{CaptureMode, DeviceBinding};
use std::fmt;
use windows::core::{GUID, Interface, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_EnumeratorName, DEVPKEY_Device_InstanceId,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioClock,
    IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;

const WAVE_FORMAT_IEEE_FLOAT: u32 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u32 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const AUDCLNT_E_DEVICE_IN_USE_HR: i32 = 0x8889000A_u32 as i32;
const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR: i32 = 0x88890019_u32 as i32;
const SPEAKER_STEREO_MASK: u32 = 0x3;

fn format_wasapi_err(ctx: &str, err: windows::core::Error) -> String {
    if err.code().0 == AUDCLNT_E_DEVICE_IN_USE_HR {
        "設備正被其他程式獨佔使用（例如 Voicemeeter WDM 獨佔模式），關閉後將自動無縫接管".to_string()
    } else {
        format!("{ctx}: {err}")
    }
}
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};
use std::time::{Duration, Instant};

/// RAII wrapper ensuring `HANDLE` is closed strictly AFTER any COM objects referencing it drop.
pub struct OwnedHandle(pub HANDLE);

impl OwnedHandle {
    #[inline]
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII guard for `CoTaskMemFree` on `WAVEFORMATEX*` returned by `GetMixFormat`.
struct CoTaskMemGuard(*mut WAVEFORMATEX);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 as *const _));
            }
        }
    }
}

/// Distinguishes valid hardware clock readings from pre-DMA zero ticks and actual COM failures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HwClockReading {
    Valid(f64, f64),
    PreDmaZero,
    Unavailable,
}

/// RAII wrapper for COM initialization on worker or UI threads.
pub struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub fn init_mta() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }

    pub fn init_sta_or_existing() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceFlow {
    Render,
    Capture,
}

/// Auto-detected hardware transport type for adaptive buffer/PLL tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Usb,
    Wired,
    Bluetooth,
    Virtual,
    Unknown,
}

impl TransportKind {
    pub fn is_wireless(self) -> bool {
        matches!(self, Self::Bluetooth)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Wired => "有線",
            Self::Bluetooth => "藍牙",
            Self::Virtual => "虛擬裝置",
            Self::Unknown => "音訊裝置",
        }
    }
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub endpoint_id: String,
    pub friendly_name: String,
    pub flow: DeviceFlow,
    pub transport: TransportKind,
    pub is_bluetooth_hfp: bool,
    pub is_default: bool,
}

impl AudioDeviceInfo {
    pub fn to_binding(&self) -> DeviceBinding {
        DeviceBinding {
            endpoint_id: self.endpoint_id.clone(),
            friendly_name: self.friendly_name.clone(),
        }
    }

    pub fn display_label(&self) -> String {
        let mut label = format!("[{}] {}", self.transport.label(), self.friendly_name);
        if self.is_default {
            label.push_str(" ★預設");
        }
        label
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Debug, Clone, Copy)]
pub struct StreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub block_align: u16,
    pub sample_format: SampleFormat,
}

pub fn create_device_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))
    }
}

unsafe fn pwstr_to_string(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let s = pwstr.to_string().unwrap_or_default();
    CoTaskMemFree(Some(pwstr.0 as *const _));
    s
}

unsafe fn read_prop_string(store: &IPropertyStore, key: &PROPERTYKEY) -> String {
    match store.GetValue(key) {
        Ok(pv) => pv.to_string(),
        Err(_) => String::new(),
    }
}

fn devpkey_to_propertykey(fmtid: windows::core::GUID, pid: u32) -> PROPERTYKEY {
    PROPERTYKEY { fmtid, pid }
}

fn classify_transport(friendly_name: &str, enumerator: &str, instance_id: &str) -> (TransportKind, bool) {
    let name_up = friendly_name.to_uppercase();
    let enum_up = enumerator.to_uppercase();
    let inst_up = instance_id.to_uppercase();

    let is_hfp = enum_up.contains("BTHHFENUM")
        || inst_up.contains("BTHHFENUM")
        || name_up.contains("HANDS-FREE")
        || name_up.contains("AG AUDIO")
        || name_up.contains("免持");

    if is_hfp
        || enum_up.contains("BTHENUM")
        || inst_up.contains("BTHENUM")
        || enum_up.starts_with("BTH")
    {
        return (TransportKind::Bluetooth, is_hfp);
    }

    if name_up.contains("VB-AUDIO")
        || name_up.contains("CABLE ")
        || name_up.contains("CABLE INPUT")
        || name_up.contains("CABLE OUTPUT")
        || name_up.contains("VIRTUAL")
        || name_up.contains("VOICEMEETER")
        || name_up.contains("TRUE STEREO")
        || enum_up.contains("ROOT")
    {
        return (TransportKind::Virtual, false);
    }

    if enum_up.contains("USB") || inst_up.contains("USB\\") || name_up.contains("USB") {
        return (TransportKind::Usb, false);
    }

    if enum_up.contains("HDAUDIO")
        || enum_up.contains("INTELAUDIO")
        || enum_up.contains("PCI")
        || enum_up.contains("DISPLAY")
    {
        return (TransportKind::Wired, false);
    }

    (TransportKind::Unknown, false)
}

pub fn inspect_device(device: &IMMDevice, flow: DeviceFlow, default_id: &str) -> Result<AudioDeviceInfo, String> {
    unsafe {
        let id_pwstr = device
            .GetId()
            .map_err(|e| format!("IMMDevice::GetId failed: {e}"))?;
        let endpoint_id = pwstr_to_string(id_pwstr);

        let store = device
            .OpenPropertyStore(STGM_READ)
            .map_err(|e| format!("OpenPropertyStore failed: {e}"))?;

        let friendly_name = read_prop_string(&store, &PKEY_Device_FriendlyName);
        let enum_key = devpkey_to_propertykey(
            DEVPKEY_Device_EnumeratorName.fmtid,
            DEVPKEY_Device_EnumeratorName.pid,
        );
        let inst_key = devpkey_to_propertykey(
            DEVPKEY_Device_InstanceId.fmtid,
            DEVPKEY_Device_InstanceId.pid,
        );
        let enumerator = read_prop_string(&store, &enum_key);
        let instance_id = read_prop_string(&store, &inst_key);

        let (transport, is_bluetooth_hfp) =
            classify_transport(&friendly_name, &enumerator, &instance_id);

        Ok(AudioDeviceInfo {
            is_default: !default_id.is_empty() && endpoint_id == default_id,
            endpoint_id,
            friendly_name,
            flow,
            transport,
            is_bluetooth_hfp,
        })
    }
}

/// Enumerate active Windows audio endpoints for the specified flow.
pub fn list_active_devices(flow: DeviceFlow, hide_hfp: bool) -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init_mta();
    let enumerator = create_device_enumerator()?;
    let data_flow = match flow {
        DeviceFlow::Render => eRender,
        DeviceFlow::Capture => eCapture,
    };

    unsafe {
        let default_id = enumerator
            .GetDefaultAudioEndpoint(data_flow, eConsole)
            .ok()
            .and_then(|d| d.GetId().ok())
            .map(|p| pwstr_to_string(p))
            .unwrap_or_default();

        let collection = enumerator
            .EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;

        let count = collection
            .GetCount()
            .map_err(|e| format!("IMMDeviceCollection::GetCount failed: {e}"))?;

        let mut list = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(dev) = collection.Item(i) {
                if let Ok(info) = inspect_device(&dev, flow, &default_id) {
                    if hide_hfp && info.is_bluetooth_hfp {
                        continue;
                    }
                    list.push(info);
                }
            }
        }
        list.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
        Ok(list)
    }
}

/// Resolve a `DeviceBinding` to an active `IMMDevice` (tries exact Endpoint ID first,
/// then falls back to Friendly Name match so USB re-enumeration never requires manual refresh!).
pub fn resolve_bound_device(
    enumerator: &IMMDeviceEnumerator,
    binding: &DeviceBinding,
    flow: DeviceFlow,
) -> Result<(IMMDevice, AudioDeviceInfo), String> {
    if binding.is_empty() {
        return Err("尚未綁定音訊設備".to_string());
    }

    let data_flow = match flow {
        DeviceFlow::Render => eRender,
        DeviceFlow::Capture => eCapture,
    };

    unsafe {
        // 1. Primary fast path: exact Endpoint ID lookup (must be ACTIVE)
        if !binding.endpoint_id.is_empty() {
            let wide: Vec<u16> = binding
                .endpoint_id
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            if let Ok(dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                if let Ok(state) = dev.GetState() {
                    if state == DEVICE_STATE_ACTIVE {
                        if let Ok(info) = inspect_device(&dev, flow, "") {
                            return Ok((dev, info));
                        }
                    }
                }
            }
        }

        // 2. Fallback: match active endpoint by Friendly Name (handles USB port moves / driver updates)
        if !binding.friendly_name.is_empty() {
            let collection = enumerator
                .EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
                .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
            let count = collection.GetCount().unwrap_or(0);
            for i in 0..count {
                if let Ok(dev) = collection.Item(i) {
                    if let Ok(info) = inspect_device(&dev, flow, "") {
                        if !info.is_bluetooth_hfp
                            && info
                                .friendly_name
                                .eq_ignore_ascii_case(&binding.friendly_name)
                        {
                            return Ok((dev, info));
                        }
                    }
                }
            }
        }
    }

    Err(format!("找不到上線中的設備: {}", binding.friendly_name))
}

unsafe fn parse_waveformat(wf: *const WAVEFORMATEX) -> Result<StreamFormat, String> {
    if wf.is_null() {
        return Err("WAVEFORMATEX 指標為空".to_string());
    }
    let base = std::ptr::read_unaligned(wf);
    let n_channels = base.nChannels;
    let n_block_align = base.nBlockAlign;
    let n_samples_per_sec = base.nSamplesPerSec;
    let w_bits = base.wBitsPerSample;
    let cb_size = base.cbSize;
    if n_channels == 0 || n_block_align == 0 || n_samples_per_sec == 0 {
        return Err(format!(
            "無效的音訊格式參數: ch={n_channels}, align={n_block_align}, sr={n_samples_per_sec}"
        ));
    }
    let format_tag = base.wFormatTag as u32;
    let mut valid_bits = w_bits;
    let sample_format = if format_tag == WAVE_FORMAT_IEEE_FLOAT {
        if w_bits != 32 {
            return Err(format!("不支援的 IEEE Float 位元深度: {w_bits}"));
        }
        SampleFormat::F32
    } else if format_tag == WAVE_FORMAT_PCM {
        match w_bits {
            16 => SampleFormat::I16,
            24 => SampleFormat::I24,
            32 => SampleFormat::I32,
            other => return Err(format!("不支援的 PCM 位元深度: {other}")),
        }
    } else if format_tag == WAVE_FORMAT_EXTENSIBLE {
        if cb_size < 22 {
            return Err(format!(
                "WAVEFORMATEXTENSIBLE cbSize 過小 ({cb_size} < 22)"
            ));
        }
        let ext = std::ptr::read_unaligned(wf as *const WAVEFORMATEXTENSIBLE);
        let vb = ext.Samples.wValidBitsPerSample;
        if vb > 0 && vb <= w_bits {
            valid_bits = vb;
        }
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            if w_bits != 32 {
                return Err(format!(
                    "不支援的 Extensible Float 位元深度: {w_bits}"
                ));
            }
            SampleFormat::F32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match w_bits {
                16 => SampleFormat::I16,
                24 => SampleFormat::I24,
                32 => SampleFormat::I32,
                other => return Err(format!("不支援的 Extensible PCM 位元深度: {other}")),
            }
        } else {
            return Err(format!("不支援的 WAVEFORMATEXTENSIBLE SubFormat: {:?}", sub));
        }
    } else {
        return Err(format!("不支援的音訊格式 wFormatTag: {format_tag}"));
    };

    Ok(StreamFormat {
        sample_rate: n_samples_per_sec,
        channels: n_channels,
        bits_per_sample: w_bits,
        valid_bits_per_sample: valid_bits,
        block_align: n_block_align,
        sample_format,
    })
}

/// Read an interleaved raw WASAPI sample at `(frame_idx, ch_idx)` as normalized `f32` (`-1.0..1.0`).
/// Uses unaligned loads and guards against null pointers / zero-sized formats.
#[inline]
pub unsafe fn read_raw_sample(
    data: *const u8,
    fmt: &StreamFormat,
    frame_idx: usize,
    ch_idx: usize,
) -> f32 {
    if data.is_null() || fmt.channels == 0 || fmt.block_align == 0 {
        return 0.0;
    }
    let ch = ch_idx.min((fmt.channels as usize).saturating_sub(1));
    let frame_ptr = data.add(frame_idx * fmt.block_align as usize);
    match fmt.sample_format {
        SampleFormat::F32 => {
            let v = std::ptr::read_unaligned((frame_ptr as *const f32).add(ch));
            if v.is_finite() { v } else { 0.0 }
        }
        SampleFormat::I16 => {
            let v = std::ptr::read_unaligned((frame_ptr as *const i16).add(ch));
            (v as f32) / 32768.0
        }
        SampleFormat::I24 => {
            let p = frame_ptr.add(ch * 3);
            let b0 = *p as i32;
            let b1 = (*p.add(1) as i32) << 8;
            let b2 = ((*p.add(2) as i8) as i32) << 16;
            ((b0 | b1 | b2) as f32) / 8_388_608.0
        }
        SampleFormat::I32 => {
            let mut v = std::ptr::read_unaligned((frame_ptr as *const i32).add(ch));
            if fmt.valid_bits_per_sample == 24 {
                v &= !0xFF_i32;
            }
            (v as f32) / 2_147_483_648.0
        }
    }
}

/// Write a normalized `f32` slice (one frame of `fmt.channels` channels) into raw WASAPI buffer.
/// Uses unaligned stores, masks unused low bits on 24-in-32 PCM, and sanitizes non-finite floats.
#[inline]
pub unsafe fn write_raw_frame(
    data: *mut u8,
    fmt: &StreamFormat,
    frame_idx: usize,
    samples: &[f32],
) {
    if data.is_null() || fmt.channels == 0 || fmt.block_align == 0 {
        return;
    }
    let frame_ptr = data.add(frame_idx * fmt.block_align as usize);
    let ch_count = fmt.channels as usize;
    match fmt.sample_format {
        SampleFormat::F32 => {
            let dst = frame_ptr as *mut f32;
            for c in 0..ch_count {
                let s = samples.get(c).copied().unwrap_or(0.0);
                let safe = if s.is_finite() { s } else { 0.0 };
                std::ptr::write_unaligned(dst.add(c), safe);
            }
        }
        SampleFormat::I16 => {
            let dst = frame_ptr as *mut i16;
            for c in 0..ch_count {
                let s = samples.get(c).copied().unwrap_or(0.0);
                let safe = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                std::ptr::write_unaligned(dst.add(c), (safe * 32767.0) as i16);
            }
        }
        SampleFormat::I24 => {
            for c in 0..ch_count {
                let s = samples.get(c).copied().unwrap_or(0.0);
                let safe = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                let q = (safe * 8_388_607.0).clamp(-8_388_608.0, 8_388_607.0) as i32;
                let p = frame_ptr.add(c * 3);
                *p = (q & 0xFF) as u8;
                *p.add(1) = ((q >> 8) & 0xFF) as u8;
                *p.add(2) = ((q >> 16) & 0xFF) as u8;
            }
        }
        SampleFormat::I32 => {
            let dst = frame_ptr as *mut i32;
            let mask_24 = fmt.valid_bits_per_sample == 24;
            for c in 0..ch_count {
                let s = samples.get(c).copied().unwrap_or(0.0);
                let safe = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                let mut q = (safe * 2_147_483_647.0) as i32;
                if mask_24 {
                    q &= !0xFF_i32;
                }
                std::ptr::write_unaligned(dst.add(c), q);
            }
        }
    }
}

pub struct WasapiRenderStream {
    pub client: IAudioClient,
    pub render_client: IAudioRenderClient,
    pub clock: Option<IAudioClock>,
    pub clock_freq: u64,
    pub format: StreamFormat,
    pub buffer_frames: u32,
    pub period_frames: u32,
    pub low_latency_active: bool,
    pub exclusive_active: bool,
    /// Declared LAST so Rust drops COM interfaces before closing the event handle.
    event_handle: OwnedHandle,
}

impl WasapiRenderStream {
    #[inline]
    pub fn event_handle(&self) -> HANDLE {
        self.event_handle.raw()
    }

    /// Query exact hardware DMA playback progress distinguishing valid readings, pre-DMA zero
    /// ticks (`dev_pos == 0 && qpc == 0`), and genuine COM failures.
    #[inline]
    pub fn hardware_play_position_status(&self) -> HwClockReading {
        if self.clock_freq == 0 {
            return HwClockReading::Unavailable;
        }
        let Some(clock) = self.clock.as_ref() else {
            return HwClockReading::Unavailable;
        };
        let mut dev_pos = 0u64;
        let mut qpc_100ns = 0u64;
        unsafe {
            match clock.GetPosition(&mut dev_pos, Some(&mut qpc_100ns)) {
                Ok(()) if qpc_100ns > 0 => {
                    let played_sec = (dev_pos as f64) / (self.clock_freq as f64);
                    let qpc_sec = (qpc_100ns as f64) * 1e-7;
                    HwClockReading::Valid(played_sec, qpc_sec)
                }
                Ok(()) if dev_pos == 0 => HwClockReading::PreDmaZero,
                _ => HwClockReading::Unavailable,
            }
        }
    }

    /// Query exact hardware DMA playback progress `(played_seconds, qpc_seconds)` from `IAudioClock`.
    #[inline]
    pub fn hardware_play_position(&self) -> Option<(f64, f64)> {
        match self.hardware_play_position_status() {
            HwClockReading::Valid(p, q) => Some((p, q)),
            _ => None,
        }
    }
}

/// Select a rock-solid USB-friendly Exclusive period (5.0 ms sweet spot = 50,000 hns = 240 frames @ 48 kHz)
/// to avoid generic `usbaudio.sys` 3.0 ms timer-slip bugs while still cutting latency by ~10 ms vs Shared mode.
#[inline]
fn select_exclusive_period_hns(min_hns: i64, default_hns: i64) -> i64 {
    let target = 50_000_i64; // 5.0 ms (exact 5 USB Full-Speed 1 ms SOF frames)
    let lo = min_hns.max(30_000);
    let hi = default_hns.max(lo);
    target.clamp(lo, hi)
}

/// Coordinated WASAPI output pipeline tier shared in lockstep across Left & Right wired/USB workers.
/// Prevents asymmetric hidden latency splits (e.g. Exclusive vs Shared, or 3 ms IAudioClient3 vs 10 ms Shared).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum OutputModeTier {
    Exclusive = 0,
    SharedLowLatency = 1,
    SharedStandard = 2,
}

impl OutputModeTier {
    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::SharedLowLatency,
            2 => Self::SharedStandard,
            _ => Self::Exclusive,
        }
    }
}

impl Drop for WasapiRenderStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = self.client.Reset();
        }
    }
}

/// Build standard Exclusive-mode format candidates (32-bit Float -> 32-bit PCM -> 24-in-32 PCM -> 16-bit PCM).
fn build_exclusive_candidates(sample_rate: u32, channels: u16) -> Vec<WAVEFORMATEXTENSIBLE> {
    let ch = channels.clamp(1, 2);
    let mask = if ch == 2 { SPEAKER_STEREO_MASK } else { 0x4 };
    let make_ext = |bits: u16, valid_bits: u16, sub: GUID| -> WAVEFORMATEXTENSIBLE {
        let block_align = ch * (bits / 8);
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: ch,
                nSamplesPerSec: sample_rate,
                nAvgBytesPerSec: sample_rate * (block_align as u32),
                nBlockAlign: block_align,
                wBitsPerSample: bits,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: valid_bits,
            },
            dwChannelMask: mask,
            SubFormat: sub,
        }
    };

    vec![
        make_ext(32, 32, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        make_ext(32, 32, KSDATAFORMAT_SUBTYPE_PCM),
        make_ext(32, 24, KSDATAFORMAT_SUBTYPE_PCM),
        make_ext(16, 16, KSDATAFORMAT_SUBTYPE_PCM),
    ]
}

enum ExclusiveOpenError {
    DeviceInUse(String),
    Unavailable(String),
}

/// Attempt to open a Bit-Perfect Event-Driven WASAPI Exclusive stream (typically 3-5 ms on USB audio).
/// Handles `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` automatically per official Microsoft WASAPI spec.
unsafe fn try_open_exclusive_render(
    device: &IMMDevice,
) -> Result<WasapiRenderStream, ExclusiveOpenError> {
    let mut client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| ExclusiveOpenError::Unavailable(format!("Exclusive Activate failed: {e}")))?;

    let mut default_hns = 0i64;
    let mut min_hns = 0i64;
    client
        .GetDevicePeriod(Some(&mut default_hns), Some(&mut min_hns))
        .map_err(|e| ExclusiveOpenError::Unavailable(format!("GetDevicePeriod failed: {e}")))?;

    // Target 5.0 ms USB Exclusive sweet spot (avoids usbaudio.sys 3 ms timer-slip cliff)
    let mut period_hns = select_exclusive_period_hns(min_hns, default_hns);

    let mix_ptr = client
        .GetMixFormat()
        .map_err(|e| ExclusiveOpenError::Unavailable(format!("Exclusive GetMixFormat failed: {e}")))?;
    let base_sr = (*mix_ptr).nSamplesPerSec.max(44_100);
    let base_ch = (*mix_ptr).nChannels.clamp(1, 2);
    CoTaskMemFree(Some(mix_ptr as *const _));

    // Probe supported exclusive format (strictly require S_OK, not S_FALSE)
    let mut candidates = build_exclusive_candidates(base_sr, base_ch);
    let make_packed_24 = |sr: u32| -> WAVEFORMATEXTENSIBLE {
        let ch = base_ch.clamp(1, 2);
        let block_align = ch * 3;
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: ch,
                nSamplesPerSec: sr,
                nAvgBytesPerSec: sr * (block_align as u32),
                nBlockAlign: block_align,
                wBitsPerSample: 24,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 24,
            },
            dwChannelMask: if ch == 2 { SPEAKER_STEREO_MASK } else { 0x4 },
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        }
    };
    candidates.push(make_packed_24(base_sr));
    if base_sr != 48_000 {
        candidates.extend(build_exclusive_candidates(48_000, base_ch));
        candidates.push(make_packed_24(48_000));
    }

    let mut chosen: Option<WAVEFORMATEXTENSIBLE> = None;
    for cand in &candidates {
        let wf_ptr = &cand.Format as *const WAVEFORMATEX;
        let hr = client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, wf_ptr, None);
        if hr == S_OK {
            chosen = Some(*cand);
            break;
        }
    }

    // Also try plain legacy 16-bit WAVEFORMATEX at base_sr then 48 kHz
    let make_legacy_16 = |sr: u32| WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: base_ch,
        nSamplesPerSec: sr,
        nAvgBytesPerSec: sr * (base_ch as u32) * 2,
        nBlockAlign: base_ch * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let legacy_base = make_legacy_16(base_sr);
    let legacy_48k = make_legacy_16(48_000);
    let chosen_legacy = if chosen.is_none() {
        if client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &legacy_base, None) == S_OK {
            Some(legacy_base)
        } else if base_sr != 48_000
            && client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &legacy_48k, None) == S_OK
        {
            Some(legacy_48k)
        } else {
            None
        }
    } else {
        None
    };

    if chosen.is_none() && chosen_legacy.is_none() {
        return Err(ExclusiveOpenError::Unavailable(
            "裝置不支援標準 Exclusive 格式".to_string(),
        ));
    }

    let wf_ptr: *const WAVEFORMATEX = if let Some(ref ext) = chosen {
        &ext.Format as *const WAVEFORMATEX
    } else {
        chosen_legacy.as_ref().unwrap() as *const WAVEFORMATEX
    };
    let format = parse_waveformat(wf_ptr).map_err(ExclusiveOpenError::Unavailable)?;

    let init_res = client.Initialize(
        AUDCLNT_SHAREMODE_EXCLUSIVE,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        period_hns,
        period_hns,
        wf_ptr,
        None,
    );

    let map_init_err = |ctx: &str, e: windows::core::Error| {
        let msg = format_wasapi_err(ctx, e.clone());
        if e.code().0 == AUDCLNT_E_DEVICE_IN_USE_HR {
            ExclusiveOpenError::DeviceInUse(msg)
        } else {
            ExclusiveOpenError::Unavailable(msg)
        }
    };

    if let Err(e) = init_res {
        if e.code().0 == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_HR {
            // Re-align period to exact hardware DMA granularity and re-initialize a fresh IAudioClient
            let aligned_frames = client.GetBufferSize().map_err(|e2| {
                ExclusiveOpenError::Unavailable(format!(
                    "Exclusive aligned GetBufferSize failed: {e2}"
                ))
            })?;
            period_hns = ((10_000_000.0 * (aligned_frames as f64) / (format.sample_rate as f64))
                + 0.5) as i64;
            client = device.Activate(CLSCTX_ALL, None).map_err(|e2| {
                ExclusiveOpenError::Unavailable(format!("Exclusive re-Activate failed: {e2}"))
            })?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period_hns,
                    period_hns,
                    wf_ptr,
                    None,
                )
                .map_err(|e2| map_init_err("Exclusive aligned Initialize 失敗", e2))?;
        } else {
            return Err(map_init_err("Exclusive Initialize 失敗", e));
        }
    }

    let event_handle = OwnedHandle(
        CreateEventW(None, false, false, None)
            .map_err(|e| ExclusiveOpenError::Unavailable(format!("CreateEventW failed: {e}")))?,
    );
    client
        .SetEventHandle(event_handle.raw())
        .map_err(|e| ExclusiveOpenError::Unavailable(format!("Exclusive SetEventHandle failed: {e}")))?;

    let buffer_frames = client
        .GetBufferSize()
        .map_err(|e| ExclusiveOpenError::Unavailable(format!("Exclusive GetBufferSize failed: {e}")))?;
    let render_client: IAudioRenderClient = client.GetService().map_err(|e| {
        ExclusiveOpenError::Unavailable(format!("Exclusive GetService(IAudioRenderClient) failed: {e}"))
    })?;
    let clock: Option<IAudioClock> = client.GetService().ok();
    let clock_freq = clock
        .as_ref()
        .and_then(|c| c.GetFrequency().ok())
        .unwrap_or(0);

    log::info!(
        "Opened WASAPI Exclusive render stream: {} Hz, {:?}, buffer={} frames ({:.2} ms), clock_freq={}",
        format.sample_rate,
        format.sample_format,
        buffer_frames,
        (buffer_frames as f64) * 1000.0 / (format.sample_rate as f64),
        clock_freq
    );

    Ok(WasapiRenderStream {
        client,
        render_client,
        clock,
        clock_freq,
        format,
        buffer_frames,
        period_frames: buffer_frames,
        low_latency_active: true,
        exclusive_active: true,
        event_handle,
    })
}

/// Open an event-driven WASAPI Render stream at the requested coordinated `OutputModeTier`.
/// On wired/USB devices:
/// - `Exclusive`: tries Bit-Perfect Exclusive mode (5 ms sweet spot), falling back to `IAudioClient3` / Shared.
/// - `SharedLowLatency`: tries `IAudioClient3` minimal shared period, falling back to standard Shared.
/// - `SharedStandard`: opens standard event-driven Shared mode directly (locks peer symmetry).
pub fn open_render_stream(
    device: &IMMDevice,
    transport: TransportKind,
    requested_tier: OutputModeTier,
) -> Result<WasapiRenderStream, String> {
    let prefer_exclusive = requested_tier == OutputModeTier::Exclusive;
    let allow_low_latency_shared = requested_tier <= OutputModeTier::SharedLowLatency;

    if prefer_exclusive && !transport.is_wireless() {
        match unsafe { try_open_exclusive_render(device) } {
            Ok(s) => return Ok(s),
            Err(ExclusiveOpenError::DeviceInUse(e)) => {
                // During fast Exclusive stream resets, usbaudio.sys may still be releasing the prior
                // KS pin for ~10-35 ms. Retry Exclusive once cleanly before reporting busy.
                std::thread::sleep(std::time::Duration::from_millis(40));
                match unsafe { try_open_exclusive_render(device) } {
                    Ok(s) => return Ok(s),
                    Err(ExclusiveOpenError::DeviceInUse(e2)) => return Err(e2),
                    Err(ExclusiveOpenError::Unavailable(e2)) => {
                        log::info!(
                            "Exclusive mode unavailable after retry ({e}; {e2}); falling back to low-latency shared mode"
                        );
                    }
                }
            }
            Err(ExclusiveOpenError::Unavailable(e)) => {
                log::info!("Exclusive mode unavailable ({e}); falling back to low-latency shared mode");
            }
        }
    }

    unsafe {
        let client3: Result<IAudioClient3, _> = device.Activate(CLSCTX_ALL, None);
        let client: IAudioClient = match &client3 {
            Ok(c3) => c3.cast().map_err(|e| format!("Cast IAudioClient3->IAudioClient failed: {e}"))?,
            Err(_) => device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("Activate IAudioClient failed: {e}"))?,
        };

        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat failed: {e}"))?;
        let _mix_guard = CoTaskMemGuard(mix_ptr);
        let format = parse_waveformat(mix_ptr);

        let mut low_latency_active = false;
        let mut period_frames = (format.as_ref().map(|f| f.sample_rate).unwrap_or(48_000) / 100).max(128);
        let mut active_client = client;

        let init_res = if let (Ok(c3), Ok(_fmt)) = (&client3, &format) {
            if allow_low_latency_shared && !transport.is_wireless() {
                let mut default_p = 0u32;
                let mut fund_p = 0u32;
                let mut min_p = 0u32;
                let mut max_p = 0u32;
                if c3
                    .GetSharedModeEnginePeriod(
                        mix_ptr,
                        &mut default_p,
                        &mut fund_p,
                        &mut min_p,
                        &mut max_p,
                    )
                    .is_ok()
                    && min_p > 0
                {
                    match c3.InitializeSharedAudioStream(
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        min_p,
                        mix_ptr,
                        None,
                    ) {
                        Ok(()) => {
                            low_latency_active = true;
                            period_frames = min_p;
                            Ok(())
                        }
                        Err(e) if e.code().0 == AUDCLNT_E_DEVICE_IN_USE_HR => Err(e),
                        Err(e) => {
                            log::info!(
                                "IAudioClient3 min period ({min_p}) unavailable ({e}); falling back to standard shared event mode"
                            );
                            // Re-activate a fresh IAudioClient before fallback Initialize
                            if let Ok(fresh) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                                active_client = fresh;
                            }
                            active_client.Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                0,
                                0,
                                mix_ptr,
                                None,
                            )
                        }
                    }
                } else {
                    active_client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        0,
                        0,
                        mix_ptr,
                        None,
                    )
                }
            } else {
                active_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    mix_ptr,
                    None,
                )
            }
        } else {
            active_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                0,
                0,
                mix_ptr,
                None,
            )
        };

        drop(_mix_guard);

        let format = format?;
        init_res.map_err(|e| format_wasapi_err("Render IAudioClient::Initialize 失敗", e))?;

        let event_handle = OwnedHandle(
            CreateEventW(None, false, false, None)
                .map_err(|e| format!("CreateEventW failed: {e}"))?,
        );
        active_client
            .SetEventHandle(event_handle.raw())
            .map_err(|e| format!("SetEventHandle failed: {e}"))?;

        let buffer_frames = active_client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize failed: {e}"))?;
        if !low_latency_active {
            let mut default_hns = 0i64;
            if active_client
                .GetDevicePeriod(Some(&mut default_hns), None)
                .is_ok()
                && default_hns > 0
            {
                let real_period = ((default_hns as f64) * (format.sample_rate as f64) / 10_000_000.0)
                    .round() as u32;
                period_frames = real_period.clamp(1, buffer_frames.max(1));
            }
        }
        let render_client: IAudioRenderClient = active_client
            .GetService()
            .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;
        let clock: Option<IAudioClock> = active_client.GetService().ok();
        let clock_freq = clock
            .as_ref()
            .and_then(|c| c.GetFrequency().ok())
            .unwrap_or(0);

        Ok(WasapiRenderStream {
            client: active_client,
            render_client,
            clock,
            clock_freq,
            format,
            buffer_frames,
            period_frames,
            low_latency_active,
            exclusive_active: false,
            event_handle,
        })
    }
}

pub struct WasapiCaptureStream {
    pub client: IAudioClient,
    pub capture_client: IAudioCaptureClient,
    pub format: StreamFormat,
    /// Optional event-driven silent render client keeping loopback clock ticking continuously.
    pub loopback_keepalive: Option<(IAudioClient, IAudioRenderClient, u32)>,
    pub event_driven: bool,
    /// Declared LAST so Rust drops COM interfaces before closing the event handle.
    event_handle: OwnedHandle,
}

impl WasapiCaptureStream {
    #[inline]
    pub fn event_handle(&self) -> HANDLE {
        self.event_handle.raw()
    }
    /// Pump silent frames into the loopback keep-alive render stream so the Windows audio engine
    /// never pauses loopback callbacks during silence or video pauses.
    pub fn pump_keepalive_silence(&self) -> Result<(), String> {
        if let Some((ref ka_client, ref ka_render, ka_buf_frames)) = self.loopback_keepalive {
            unsafe {
                let padding = ka_client
                    .GetCurrentPadding()
                    .map_err(|e| format!("Keep-alive GetCurrentPadding 失敗 ({e})"))?;
                let avail = ka_buf_frames.saturating_sub(padding);
                if avail > 0 {
                    let _ptr = ka_render
                        .GetBuffer(avail)
                        .map_err(|e| format!("Keep-alive GetBuffer 失敗 ({e})"))?;
                    // AUDCLNT_BUFFERFLAGS_SILENT = 2
                    ka_render
                        .ReleaseBuffer(avail, 2)
                        .map_err(|e| format!("Keep-alive ReleaseBuffer 失敗 ({e})"))?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for WasapiCaptureStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            if let Some((ref ka, _, _)) = self.loopback_keepalive {
                let _ = ka.Stop();
            }
        }
    }
}

/// Open a WASAPI Capture stream (either direct Recording endpoint or Loopback on Render endpoint).
pub fn open_capture_stream(
    device: &IMMDevice,
    mode: CaptureMode,
) -> Result<WasapiCaptureStream, String> {
    unsafe {
        let client3: Result<IAudioClient3, _> = device.Activate(CLSCTX_ALL, None);
        let client: IAudioClient = match &client3 {
            Ok(c3) => c3.cast().map_err(|e| format!("Cast IAudioClient3 failed: {e}"))?,
            Err(_) => device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("Activate Capture IAudioClient failed: {e}"))?,
        };

        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("Capture GetMixFormat failed: {e}"))?;
        let _mix_guard = CoTaskMemGuard(mix_ptr);
        let format = parse_waveformat(mix_ptr);

        let event_handle = OwnedHandle(
            CreateEventW(None, false, false, None)
                .map_err(|e| format!("CreateEventW failed: {e}"))?,
        );

        let mut active_client = client;
        let mut event_driven = false;
        let mut loopback_keepalive = None;

        let init_res = match mode {
            CaptureMode::DirectCapture => {
                let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                let res = if let (Ok(c3), Ok(_)) = (&client3, &format) {
                    let mut def_p = 0u32;
                    let mut fund_p = 0u32;
                    let mut min_p = 0u32;
                    let mut max_p = 0u32;
                    if c3
                        .GetSharedModeEnginePeriod(mix_ptr, &mut def_p, &mut fund_p, &mut min_p, &mut max_p)
                        .is_ok()
                        && min_p > 0
                    {
                        c3.InitializeSharedAudioStream(flags, min_p, mix_ptr, None)
                            .or_else(|e| {
                                log::info!(
                                    "Capture IAudioClient3 min period ({min_p}) unavailable ({e}); re-activating fresh client for standard shared mode"
                                );
                                if let Ok(fresh) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                                    active_client = fresh;
                                }
                                active_client.Initialize(
                                    AUDCLNT_SHAREMODE_SHARED,
                                    flags,
                                    0,
                                    0,
                                    mix_ptr,
                                    None,
                                )
                            })
                    } else {
                        active_client.Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            flags,
                            0,
                            0,
                            mix_ptr,
                            None,
                        )
                    }
                } else {
                    active_client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        0,
                        0,
                        mix_ptr,
                        None,
                    )
                };
                if res.is_ok() && active_client.SetEventHandle(event_handle.raw()).is_ok() {
                    event_driven = true;
                }
                res
            }
            CaptureMode::LoopbackRender => {
                // Windows WASAPI Loopback streams do not support AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                // reliably across Windows 10/11 builds. Instead, initialize loopback cleanly and
                // drive event-driven wakeups from an attached silent keep-alive render client!
                let res = active_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    400_000, // 40 ms shared capture ring
                    0,
                    mix_ptr,
                    None,
                );

                if res.is_ok() {
                    if let Ok(ka_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                        let mut active_ka_client = ka_client;
                        let ka_init = if let Ok(ka_c3) = active_ka_client.cast::<IAudioClient3>() {
                            let mut def_p = 0u32;
                            let mut fund_p = 0u32;
                            let mut min_p = 0u32;
                            let mut max_p = 0u32;
                            if ka_c3
                                .GetSharedModeEnginePeriod(
                                    mix_ptr,
                                    &mut def_p,
                                    &mut fund_p,
                                    &mut min_p,
                                    &mut max_p,
                                )
                                .is_ok()
                                && min_p > 0
                            {
                                ka_c3
                                    .InitializeSharedAudioStream(
                                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                        min_p,
                                        mix_ptr,
                                        None,
                                    )
                                    .or_else(|e| {
                                        log::info!(
                                            "Keep-alive IAudioClient3 min period ({min_p}) unavailable ({e}); re-activating fresh client"
                                        );
                                        if let Ok(fresh) =
                                            device.Activate::<IAudioClient>(CLSCTX_ALL, None)
                                        {
                                            active_ka_client = fresh;
                                        }
                                        active_ka_client.Initialize(
                                            AUDCLNT_SHAREMODE_SHARED,
                                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                            0,
                                            0,
                                            mix_ptr,
                                            None,
                                        )
                                    })
                            } else {
                                active_ka_client.Initialize(
                                    AUDCLNT_SHAREMODE_SHARED,
                                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                    0,
                                    0,
                                    mix_ptr,
                                    None,
                                )
                            }
                        } else {
                            active_ka_client.Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                0,
                                0,
                                mix_ptr,
                                None,
                            )
                        };

                        if ka_init.is_ok()
                            && active_ka_client.SetEventHandle(event_handle.raw()).is_ok()
                        {
                            if let (Ok(ka_render), Ok(ka_frames)) = (
                                active_ka_client.GetService::<IAudioRenderClient>(),
                                active_ka_client.GetBufferSize(),
                            ) {
                                if ka_render.GetBuffer(ka_frames).is_ok() {
                                    let _ = ka_render.ReleaseBuffer(ka_frames, 2);
                                }
                                // Defer active_ka_client.Start() until format/GetService succeed
                                loopback_keepalive =
                                    Some((active_ka_client, ka_render, ka_frames));
                            }
                        }
                    }
                }
                res
            }
        };

        drop(_mix_guard);

        let format = format?;
        init_res.map_err(|e| format!("Capture IAudioClient::Initialize failed: {e}"))?;

        let capture_client: IAudioCaptureClient = active_client
            .GetService()
            .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;

        if let Some((ref ka_client, _, _)) = loopback_keepalive {
            if ka_client.Start().is_ok() {
                event_driven = true;
            } else {
                loopback_keepalive = None;
            }
        }

        Ok(WasapiCaptureStream {
            client: active_client,
            capture_client,
            format,
            loopback_keepalive,
            event_driven,
            event_handle,
        })
    }
}

/// Cached UI-thread COM handle for reading & writing Windows hardware endpoint volumes
/// without recreating `MMDeviceEnumerator` / `IAudioEndpointVolume` on every poll!
pub struct CachedVolumeEndpoint {
    endpoint_id: String,
    vol: Option<IAudioEndpointVolume>,
    last_failed: Option<(String, Instant)>,
    /// Declared LAST so `vol` drops strictly before `CoUninitialize`.
    _com: Option<ComGuard>,
}

impl CachedVolumeEndpoint {
    pub fn new() -> Self {
        Self {
            endpoint_id: String::new(),
            vol: None,
            last_failed: None,
            _com: None,
        }
    }

    fn ensure_bound(&mut self, endpoint_id: &str) -> Option<&IAudioEndpointVolume> {
        if endpoint_id.is_empty() {
            self.endpoint_id.clear();
            self.vol = None;
            return None;
        }
        if self.endpoint_id != endpoint_id || self.vol.is_none() {
            if let Some((ref failed_id, ts)) = self.last_failed {
                if failed_id == endpoint_id && ts.elapsed() < Duration::from_secs(5) {
                    return None;
                }
            }
            self.endpoint_id.clear();
            self.vol = None;
            if self._com.is_none() {
                self._com = Some(ComGuard::init_sta_or_existing());
            }
            let mut bound = false;
            if let Ok(enumerator) = create_device_enumerator() {
                let wide: Vec<u16> = endpoint_id.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    if let Ok(dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                        if let Ok(v) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                            self.endpoint_id = endpoint_id.to_string();
                            self.vol = Some(v);
                            self.last_failed = None;
                            bound = true;
                        }
                    }
                }
            }
            if !bound {
                self.last_failed = Some((endpoint_id.to_string(), Instant::now()));
            }
        }
        self.vol.as_ref()
    }

    pub fn invalidate(&mut self) {
        self.vol = None;
        self.last_failed = None;
    }

    pub fn get(&mut self, endpoint_id: &str) -> Option<(f32, bool)> {
        let vol = self.ensure_bound(endpoint_id)?;
        unsafe {
            match (vol.GetMasterVolumeLevelScalar(), vol.GetMute()) {
                (Ok(scalar), Ok(muted)) => Some((scalar, muted.as_bool())),
                _ => {
                    self.vol = None;
                    None
                }
            }
        }
    }

    pub fn set(&mut self, endpoint_id: &str, scalar: f32, mute: bool) -> Result<(), String> {
        let vol = self
            .ensure_bound(endpoint_id)
            .ok_or_else(|| "無法取得設備音量介面".to_string())?;
        unsafe {
            let r1 = vol.SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null());
            let r2 = vol.SetMute(mute, std::ptr::null());
            match (r1, r2) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(e), _) | (_, Err(e)) => {
                    self.vol = None;
                    Err(format!("設定硬體音量失敗: {e}"))
                }
            }
        }
    }
}

/// Read current Windows hardware endpoint volume (0.0..1.0) and mute state.
pub fn get_endpoint_volume(endpoint_id: &str) -> Option<(f32, bool)> {
    if endpoint_id.is_empty() {
        return None;
    }
    let _com = ComGuard::init_mta();
    let enumerator = create_device_enumerator().ok()?;
    let wide: Vec<u16> = endpoint_id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let dev = enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
        let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).ok()?;
        let scalar = vol.GetMasterVolumeLevelScalar().ok()?;
        let muted = vol.GetMute().ok()?.as_bool();
        Some((scalar, muted))
    }
}

/// Set Windows hardware endpoint volume (0.0..1.0) and unmute (useful for aligning L/R USB DACs to 100%).
pub fn set_endpoint_volume(endpoint_id: &str, scalar: f32, mute: bool) -> Result<(), String> {
    if endpoint_id.is_empty() {
        return Err("空設備 ID".to_string());
    }
    let _com = ComGuard::init_mta();
    let enumerator = create_device_enumerator()?;
    let wide: Vec<u16> = endpoint_id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let dev = enumerator
            .GetDevice(PCWSTR(wide.as_ptr()))
            .map_err(|e| format!("GetDevice failed: {e}"))?;
        let vol: IAudioEndpointVolume = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioEndpointVolume failed: {e}"))?;
        vol.SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null())
            .map_err(|e| format!("SetMasterVolumeLevelScalar failed: {e}"))?;
        vol.SetMute(mute, std::ptr::null())
            .map_err(|e| format!("SetMute failed: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_transport_usb_bt_hfp_virtual_and_wired() {
        assert_eq!(
            classify_transport(
                "A1 LEFT (Beosound A1 2nd Gen)",
                "USB",
                "USB\\VID_1234&PID_5678\\001"
            ),
            (TransportKind::Usb, false)
        );
        assert_eq!(
            classify_transport(
                "Voicemeeter Input (VB-Audio Voicemeeter VAIO)",
                "ROOT",
                "ROOT\\MEDIA\\0000"
            ),
            (TransportKind::Virtual, false)
        );
        assert_eq!(
            classify_transport("CABLE Output (VB-Audio Virtual Cable)", "SWD", ""),
            (TransportKind::Virtual, false)
        );
        assert_eq!(
            classify_transport(
                "Beosound A1 2nd Gen Stereo",
                "BTHENUM",
                "BTHENUM\\{0000110b}"
            ),
            (TransportKind::Bluetooth, false)
        );
        assert_eq!(
            classify_transport(
                "Beosound A1 Hands-Free AG Audio",
                "BTHHFENUM",
                "BTHHFENUM\\BthHFPAudio"
            ),
            (TransportKind::Bluetooth, true)
        );
        assert_eq!(
            classify_transport("Realtek High Definition Audio", "HDAUDIO", "HDAUDIO\\FUNC_01"),
            (TransportKind::Wired, false)
        );
    }

    #[test]
    fn raw_frame_read_write_f32_i16_i32_roundtrip() {
        // 1. F32 stereo
        let fmt_f32 = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            valid_bits_per_sample: 32,
            block_align: 8,
            sample_format: SampleFormat::F32,
        };
        let mut buf_f32 = [0u8; 16];
        unsafe {
            write_raw_frame(buf_f32.as_mut_ptr(), &fmt_f32, 0, &[0.75, -0.25]);
            write_raw_frame(buf_f32.as_mut_ptr(), &fmt_f32, 1, &[-1.0, 0.5]);
            assert!((read_raw_sample(buf_f32.as_ptr(), &fmt_f32, 0, 0) - 0.75).abs() < 1e-6);
            assert!((read_raw_sample(buf_f32.as_ptr(), &fmt_f32, 0, 1) - (-0.25)).abs() < 1e-6);
            assert!((read_raw_sample(buf_f32.as_ptr(), &fmt_f32, 1, 0) - (-1.0)).abs() < 1e-6);
            assert!((read_raw_sample(buf_f32.as_ptr(), &fmt_f32, 1, 1) - 0.5).abs() < 1e-6);
        }

        // 2. I16 stereo (including clamping > 1.0)
        let fmt_i16 = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            valid_bits_per_sample: 16,
            block_align: 4,
            sample_format: SampleFormat::I16,
        };
        let mut buf_i16 = [0u8; 8];
        unsafe {
            write_raw_frame(buf_i16.as_mut_ptr(), &fmt_i16, 0, &[0.5, -0.5]);
            write_raw_frame(buf_i16.as_mut_ptr(), &fmt_i16, 1, &[2.0, -2.0]);
            assert!((read_raw_sample(buf_i16.as_ptr(), &fmt_i16, 0, 0) - 0.5).abs() < 1e-3);
            assert!((read_raw_sample(buf_i16.as_ptr(), &fmt_i16, 0, 1) - (-0.5)).abs() < 1e-3);
            assert!((read_raw_sample(buf_i16.as_ptr(), &fmt_i16, 1, 0) - 1.0).abs() < 1e-3);
            assert!((read_raw_sample(buf_i16.as_ptr(), &fmt_i16, 1, 1) - (-1.0)).abs() < 1e-3);
        }

        // 3. I32 stereo
        let fmt_i32 = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            valid_bits_per_sample: 32,
            block_align: 8,
            sample_format: SampleFormat::I32,
        };
        let mut buf_i32 = [0u8; 8];
        unsafe {
            write_raw_frame(buf_i32.as_mut_ptr(), &fmt_i32, 0, &[0.25, -0.75]);
            assert!((read_raw_sample(buf_i32.as_ptr(), &fmt_i32, 0, 0) - 0.25).abs() < 1e-6);
            assert!((read_raw_sample(buf_i32.as_ptr(), &fmt_i32, 0, 1) - (-0.75)).abs() < 1e-6);
        }

        // 4. I24 packed stereo + 24-in-32 LSB zeroing + 1-byte unaligned pointer safety
        let fmt_i24 = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 24,
            valid_bits_per_sample: 24,
            block_align: 6,
            sample_format: SampleFormat::I24,
        };
        let mut buf_i24 = [0u8; 6];
        unsafe {
            write_raw_frame(buf_i24.as_mut_ptr(), &fmt_i24, 0, &[0.5, -0.5]);
            assert!((read_raw_sample(buf_i24.as_ptr(), &fmt_i24, 0, 0) - 0.5).abs() < 1e-5);
            assert!((read_raw_sample(buf_i24.as_ptr(), &fmt_i24, 0, 1) - (-0.5)).abs() < 1e-5);
        }

        let fmt_24in32 = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            valid_bits_per_sample: 24,
            block_align: 8,
            sample_format: SampleFormat::I32,
        };
        let mut unaligned = [0xFFu8; 17];
        unsafe {
            let ptr = unaligned.as_mut_ptr().add(1); // intentionally 1-byte misaligned!
            write_raw_frame(ptr, &fmt_24in32, 0, &[0.25, -0.25]);
            assert_eq!(*ptr, 0, "24-in-32 LSB must be zeroed");
            assert!((read_raw_sample(ptr, &fmt_24in32, 0, 0) - 0.25).abs() < 1e-5);
            assert!((read_raw_sample(ptr, &fmt_24in32, 0, 1) - (-0.25)).abs() < 1e-5);
            write_raw_frame(ptr, &fmt_f32, 0, &[f32::NAN, f32::INFINITY]);
            assert_eq!(read_raw_sample(ptr, &fmt_f32, 0, 0), 0.0);
            assert_eq!(read_raw_sample(ptr, &fmt_f32, 0, 1), 0.0);
        }

        // Reject WAVEFORMATEXTENSIBLE with cbSize < 22
        let short_ext = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 384_000,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 8,
        };
        assert!(unsafe { parse_waveformat(&short_ext as *const WAVEFORMATEX) }.is_err());
    }

    #[test]
    fn exclusive_format_candidates_valid_alignment_and_parse() {
        let cands = build_exclusive_candidates(48_000, 2);
        assert_eq!(cands.len(), 4);
        let expected_formats = [
            (SampleFormat::F32, 32u16, 8u16),
            (SampleFormat::I32, 32u16, 8u16),
            (SampleFormat::I32, 32u16, 8u16),
            (SampleFormat::I16, 16u16, 4u16),
        ];
        for (cand, &(exp_sf, exp_bits, exp_align)) in cands.iter().zip(expected_formats.iter()) {
            let wf = cand.Format;
            let n_channels = wf.nChannels;
            let n_samples = wf.nSamplesPerSec;
            let bits = wf.wBitsPerSample;
            let align = wf.nBlockAlign;
            let avg_bytes = wf.nAvgBytesPerSec;
            let cb_size = wf.cbSize;
            assert_eq!(n_channels, 2);
            assert_eq!(n_samples, 48_000);
            assert_eq!(bits, exp_bits);
            assert_eq!(align, exp_align);
            assert_eq!(avg_bytes, 48_000 * exp_align as u32);
            assert_eq!(cb_size, 22);
            let parsed = unsafe { parse_waveformat(&cand.Format as *const WAVEFORMATEX) }
                .expect("exclusive candidate must parse cleanly");
            assert_eq!(parsed.sample_format, exp_sf);
            assert_eq!(parsed.sample_rate, 48_000);
        }
    }

    #[test]
    fn exclusive_period_picks_5ms_usb_sweet_spot() {
        // Typical USB audio: min=3ms, default=10ms -> picks stable 5.0 ms (50,000 hns)
        assert_eq!(select_exclusive_period_hns(30_000, 100_000), 50_000);
        // Ultra-low driver: min=2ms, default=10ms -> picks 5.0 ms
        assert_eq!(select_exclusive_period_hns(20_000, 100_000), 50_000);
        // Higher minimum driver: min=6.4ms, default=10ms -> honors driver min 6.4 ms
        assert_eq!(select_exclusive_period_hns(64_000, 100_000), 64_000);
        // Compact default driver: min=2ms, default=4ms -> clamps to default 4.0 ms
        assert_eq!(select_exclusive_period_hns(20_000, 40_000), 40_000);
    }
}
