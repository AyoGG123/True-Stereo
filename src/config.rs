use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// How a mono channel (L or R) is mapped onto a target stereo output device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelMapMode {
    /// Duplicate channel to both L and R of the physical speaker (L -> [L, L], R -> [R, R]).
    /// Best for standalone mono/portable speakers (e.g., Beosound A1 Left & Right).
    DuplicateBoth,
    /// Send strictly to the matching side and mute the opposite side (L -> [L, 0], R -> [0, R]).
    StrictSingleSide,
}

impl Default for ChannelMapMode {
    fn default() -> Self {
        Self::DuplicateBoth
    }
}

/// Latency profile controlling target ring-buffer depth and PLL responsiveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LatencyProfile {
    /// Ultra-low latency (~6 ms target for USB/wired). Best for gaming/movies on clean USB ports.
    UltraLow,
    /// Balanced native-like latency (~10 ms target for USB/wired). Recommended default.
    Balanced,
    /// Conservative extra safety margin (~20 ms target) for unstable hubs or heavy systems.
    Safe,
}

impl Default for LatencyProfile {
    fn default() -> Self {
        Self::Balanced
    }
}

impl LatencyProfile {
    /// Target buffer depth in milliseconds for wired/USB devices.
    pub fn wired_target_ms(self) -> f64 {
        match self {
            Self::UltraLow => 6.0,
            Self::Balanced => 10.0,
            Self::Safe => 20.0,
        }
    }

    /// Target buffer depth in milliseconds for Bluetooth / wireless devices.
    pub fn wireless_target_ms(self) -> f64 {
        match self {
            Self::UltraLow => 25.0,
            Self::Balanced => 38.0,
            Self::Safe => 55.0,
        }
    }
}

/// How True Stereo captures system audio from the virtual endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureMode {
    /// WASAPI Loopback on a virtual Render endpoint (e.g., "True Stereo" / "CABLE Input").
    /// Uses an ultra-quiet keep-alive stream so loopback ticks smoothly even during silence.
    LoopbackRender,
    /// Direct WASAPI Capture on a virtual Recording endpoint (e.g., "CABLE Output").
    DirectCapture,
}

impl Default for CaptureMode {
    fn default() -> Self {
        Self::DirectCapture
    }
}

/// Persistent match rule for an audio device (survives USB port changes & reboots).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceBinding {
    /// Windows Core Audio Endpoint ID (exact primary match).
    pub endpoint_id: String,
    /// Human-readable friendly name (fallback match if Windows regenerates the ID).
    pub friendly_name: String,
}

impl DeviceBinding {
    pub fn is_empty(&self) -> bool {
        self.endpoint_id.is_empty() && self.friendly_name.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Virtual audio source device (Capture endpoint or Loopback Render endpoint).
    pub input_device: DeviceBinding,
    pub capture_mode: CaptureMode,

    /// Physical Left and Right output devices (e.g., A1 LEFT & A1 RIGHT).
    pub left_device: DeviceBinding,
    pub right_device: DeviceBinding,

    /// Channel routing mode.
    pub channel_mode: ChannelMapMode,
    /// Swap Left and Right channels.
    pub swap_lr: bool,

    /// Latency / stability profile.
    pub latency_profile: LatencyProfile,
    /// Prefer Bit-Perfect WASAPI Exclusive mode (3-5 ms hardware period) on wired/USB outputs.
    /// Automatically falls back to low-latency Shared mode if unsupported by a device.
    pub exclusive_mode: bool,

    /// Master software trim in dB (-24.0 .. +6.0). Usually 0.0 dB.
    pub master_trim_db: f32,
    /// Independent per-channel trim in dB (-12.0 .. +12.0).
    pub left_trim_db: f32,
    pub right_trim_db: f32,

    /// Optional manual delay offset in milliseconds (0.0 .. 250.0, 0.1ms step).
    /// Wired/USB devices default to 0.0 ms.
    pub left_delay_ms: f32,
    pub right_delay_ms: f32,

    /// Optional phase invert for acoustic troubleshooting.
    pub left_invert: bool,
    pub right_invert: bool,

    /// Whether engine automatically starts routing on launch.
    pub auto_start_engine: bool,
    /// Launch True Stereo minimized to system tray on Windows login.
    pub start_with_windows: bool,
    pub start_minimized: bool,
    /// Automatically filter out low-quality Bluetooth Hands-Free (HFP) endpoints.
    pub hide_bluetooth_hfp: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            input_device: DeviceBinding::default(),
            capture_mode: CaptureMode::DirectCapture,
            left_device: DeviceBinding::default(),
            right_device: DeviceBinding::default(),
            channel_mode: ChannelMapMode::DuplicateBoth,
            swap_lr: false,
            latency_profile: LatencyProfile::Balanced,
            exclusive_mode: false,
            master_trim_db: 0.0,
            left_trim_db: 0.0,
            right_trim_db: 0.0,
            left_delay_ms: 0.0,
            right_delay_ms: 0.0,
            left_invert: false,
            right_invert: false,
            auto_start_engine: true,
            start_with_windows: false,
            start_minimized: false,
            hide_bluetooth_hfp: true,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> Option<PathBuf> {
        directories::ProjectDirs::from("com", "TrueStereo", "TrueStereo")
            .map(|dirs| dirs.config_dir().join("config.toml"))
    }

    pub fn sanitize(&mut self) {
        let clean = |v: f32, default: f32, lo: f32, hi: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                default
            }
        };
        self.master_trim_db = clean(self.master_trim_db, 0.0, -24.0, 6.0);
        self.left_trim_db = clean(self.left_trim_db, 0.0, -12.0, 12.0);
        self.right_trim_db = clean(self.right_trim_db, 0.0, -12.0, 12.0);
        self.left_delay_ms = clean(self.left_delay_ms, 0.0, 0.0, 250.0);
        self.right_delay_ms = clean(self.right_delay_ms, 0.0, 0.0, 250.0);
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let mut cfg = match fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content).unwrap_or_else(|err| {
                log::warn!("Failed to parse config at {:?}: {}; using defaults", path, err);
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        cfg.sanitize();
        cfg
    }

    fn save_to_path(&self, path: &std::path::Path) -> Result<(), String> {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
        }
        let mut sanitized = self.clone();
        sanitized.sanitize();
        let serialized =
            toml::to_string_pretty(&sanitized).map_err(|e| format!("toml serialize failed: {e}"))?;

        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);
        {
            let mut file = fs::File::create(&tmp_path)
                .map_err(|e| format!("create temp config failed: {e}"))?;
            file.write_all(serialized.as_bytes())
                .map_err(|e| format!("write temp config failed: {e}"))?;
            let _ = file.sync_all();
        }
        if fs::rename(&tmp_path, path).is_err() {
            // Windows rename may fail if target is temporarily locked or across volumes; remove & retry
            let _ = fs::remove_file(path);
            if let Err(e) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                fs::write(path, serialized).map_err(|e2| format!("write config failed: {e}; {e2}"))?;
            }
        }
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = Self::config_path() else {
            return Err("Unable to determine Windows AppData config directory".to_string());
        };
        self.save_to_path(&path)
    }
}

/// Register or unregister True Stereo in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_windows_autostart(enabled: bool) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    struct RegKeyGuard(HKEY);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    let subkey: Vec<u16> = OsStr::new("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = OsStr::new("TrueStereo")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(format!("RegCreateKeyExW failed: {:?}", status));
        }
        let _guard = RegKeyGuard(hkey);

        if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            let wide: Vec<u16> = OsStr::new(&cmd)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let byte_slice = std::slice::from_raw_parts(
                wide.as_ptr() as *const u8,
                wide.len() * std::mem::size_of::<u16>(),
            );
            let set_res = RegSetValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                0,
                REG_SZ,
                Some(byte_slice),
            );
            if set_res.is_err() {
                Err(format!("RegSetValueExW failed: {:?}", set_res))
            } else {
                Ok(())
            }
        } else {
            let del_res = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
            // Ignore ERROR_FILE_NOT_FOUND when disabling autostart
            if del_res.is_err() && del_res.0 != 2 {
                Err(format!("RegDeleteValueW failed: {:?}", del_res))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_toml() {
        let mut cfg = AppConfig::default();
        cfg.left_device = DeviceBinding {
            endpoint_id: "{0.0.0.00000000}.{left}".into(),
            friendly_name: "A1 LEFT (USB Audio)".into(),
        };
        cfg.right_device = DeviceBinding {
            endpoint_id: "{0.0.0.00000000}.{right}".into(),
            friendly_name: "A1 RIGHT (USB Audio)".into(),
        };
        cfg.left_delay_ms = 0.0;
        cfg.right_delay_ms = 1.5;

        let toml_str = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: AppConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(parsed.left_device.friendly_name, "A1 LEFT (USB Audio)");
        assert_eq!(parsed.right_device.friendly_name, "A1 RIGHT (USB Audio)");
        assert!((parsed.right_delay_ms - 1.5).abs() < 1e-6);
        assert_eq!(parsed.channel_mode, ChannelMapMode::DuplicateBoth);
        assert!(!parsed.exclusive_mode);

        // Verify backwards compatibility: v0.1.x config without `exclusive_mode` loads cleanly
        let legacy_toml = r#"
            swap_lr = true
            left_delay_ms = 0.0
            right_delay_ms = 0.0
        "#;
        let legacy: AppConfig = toml::from_str(legacy_toml).expect("legacy deserialize");
        assert!(legacy.swap_lr);
        assert!(!legacy.exclusive_mode);
    }

    #[test]
    fn config_sanitize_and_atomic_save_clean_invalid_floats() {
        let mut cfg = AppConfig::default();
        cfg.master_trim_db = f32::NAN;
        cfg.left_trim_db = f32::INFINITY;
        cfg.right_trim_db = -50.0;
        cfg.left_delay_ms = -10.0;
        cfg.right_delay_ms = 999.0;
        cfg.sanitize();
        assert_eq!(cfg.master_trim_db, 0.0);
        assert_eq!(cfg.left_trim_db, 0.0);
        assert_eq!(cfg.right_trim_db, -12.0);
        assert_eq!(cfg.left_delay_ms, 0.0);
        assert_eq!(cfg.right_delay_ms, 250.0);

        let dir = std::env::temp_dir().join(format!(
            "true_stereo_cfg_test_{}",
            std::process::id()
        ));
        let path = dir.join("config.toml");
        cfg.save_to_path(&path).expect("atomic save");
        let content = fs::read_to_string(&path).expect("read saved");
        let parsed: AppConfig = toml::from_str(&content).expect("parse saved");
        assert_eq!(parsed.right_delay_ms, 250.0);
        let _ = fs::remove_dir_all(&dir);
    }
}
