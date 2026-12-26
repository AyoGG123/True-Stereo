use crate::audio::dsp::StereoSide;
use crate::audio::engine::{ChannelSnapshot, StereoEngine, TestToneMode, WorkerState};
use crate::audio::wasapi::{
    list_active_devices, AudioDeviceInfo, CachedVolumeEndpoint, DeviceFlow, TransportKind,
};
use crate::config::{
    set_windows_autostart, AppConfig, CaptureMode, ChannelMapMode, DeviceBinding, LatencyProfile,
};
use crate::ui::tray::{restore_win32_window, TrayCommand, TrayController};
use egui::{Color32, FontData, FontDefinitions, FontFamily, RichText, Rounding, Stroke, Vec2};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, ShowWindow, SW_HIDE};

const COLOR_BG_CARD: Color32 = Color32::from_rgb(24, 29, 39);
const COLOR_BORDER: Color32 = Color32::from_rgb(48, 58, 76);
const COLOR_LEFT: Color32 = Color32::from_rgb(56, 189, 248);
const COLOR_RIGHT: Color32 = Color32::from_rgb(52, 211, 153);
const COLOR_OK: Color32 = Color32::from_rgb(34, 197, 94);
const COLOR_WARN: Color32 = Color32::from_rgb(245, 158, 11);
const COLOR_ERR: Color32 = Color32::from_rgb(239, 68, 68);
const COLOR_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

pub struct TrueStereoApp {
    config: AppConfig,
    engine: StereoEngine,
    tray: Option<TrayController>,

    render_devices: Vec<AudioDeviceInfo>,
    capture_devices: Vec<AudioDeviceInfo>,
    last_dev_version: u64,
    last_vol_poll: Instant,
    left_vol_cache: CachedVolumeEndpoint,
    right_vol_cache: CachedVolumeEndpoint,
    left_hw_vol: Option<(f32, bool)>,
    right_hw_vol: Option<(f32, bool)>,
    link_hw_volume: bool,
    stress_target_side: StereoSide,

    status_toast: Option<(String, Instant)>,
    config_dirty_since: Option<Instant>,
    allow_quit: Arc<AtomicBool>,
    hwnd_raw: isize,
    start_hidden_frames: u8,
}

impl TrueStereoApp {
    pub fn new(cc: &eframe::CreationContext<'_>, start_minimized_arg: bool) -> Self {
        configure_fonts_and_style(&cc.egui_ctx);

        let hwnd_raw = cc
            .window_handle()
            .ok()
            .and_then(|wh| match wh.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        let mut config = AppConfig::load();
        if config.start_with_windows {
            // Keep Registry autostart path fresh if executable was moved
            let _ = set_windows_autostart(true);
        }
        let render_devices = list_active_devices(DeviceFlow::Render, config.hide_bluetooth_hfp)
            .unwrap_or_default();
        let capture_devices = list_active_devices(DeviceFlow::Capture, config.hide_bluetooth_hfp)
            .unwrap_or_default();

        // Auto-pick sensible defaults on first launch if config is empty
        auto_suggest_initial_bindings(&mut config, &render_devices, &capture_devices);

        let engine = StereoEngine::new(&config);
        if config.auto_start_engine {
            engine.set_running(true);
        }

        let allow_quit = Arc::new(AtomicBool::new(false));
        let tray = match TrayController::new(
            cc.egui_ctx.clone(),
            hwnd_raw,
            Arc::clone(&engine.params),
            Arc::clone(&allow_quit),
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!("System tray unavailable: {e}");
                None
            }
        };

        let mut left_vol_cache = CachedVolumeEndpoint::new();
        let mut right_vol_cache = CachedVolumeEndpoint::new();
        let left_hw_vol = left_vol_cache.get(&config.left_device.endpoint_id);
        let right_hw_vol = right_vol_cache.get(&config.right_device.endpoint_id);

        Self {
            start_hidden_frames: if start_minimized_arg || config.start_minimized {
                2
            } else {
                0
            },
            config,
            engine,
            tray,
            render_devices,
            capture_devices,
            last_dev_version: 0,
            last_vol_poll: Instant::now(),
            left_vol_cache,
            right_vol_cache,
            left_hw_vol,
            right_hw_vol,
            link_hw_volume: true,
            stress_target_side: StereoSide::Right,
            status_toast: None,
            config_dirty_since: None,
            allow_quit,
            hwnd_raw,
        }
    }

    fn refresh_devices(&mut self) {
        self.render_devices =
            list_active_devices(DeviceFlow::Render, self.config.hide_bluetooth_hfp)
                .unwrap_or_default();
        self.capture_devices =
            list_active_devices(DeviceFlow::Capture, self.config.hide_bluetooth_hfp)
                .unwrap_or_default();
    }

    fn sync_config_live(&mut self) {
        self.engine.params.apply_config(&self.config);
        self.config_dirty_since = Some(Instant::now());
    }

    fn sync_config_and_save(&mut self) {
        self.engine.params.apply_config(&self.config);
        self.config_dirty_since = None;
        if let Err(e) = self.config.save() {
            self.set_toast(format!("儲存設定失敗: {e}"));
        }
    }

    fn flush_config_if_due(&mut self, force: bool) {
        let should_save = match self.config_dirty_since {
            Some(ts) => force || ts.elapsed() >= Duration::from_millis(400),
            None => false,
        };
        if should_save {
            self.config_dirty_since = None;
            if let Err(e) = self.config.save() {
                self.set_toast(format!("儲存設定失敗: {e}"));
            }
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }

    fn handle_tray_commands(&mut self, ctx: &egui::Context) {
        let mut cmds = Vec::new();
        if let Some(ref tray) = self.tray {
            while let Some(c) = tray.try_recv() {
                cmds.push(c);
            }
        }
        for cmd in cmds {
            match cmd {
                TrayCommand::ShowWindow => {
                    restore_win32_window(self.hwnd_raw);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayCommand::ToggleRunning => {
                    // Already toggled immediately in tray callback; keep UI toast helpful
                    self.set_toast(if self.engine.is_running() {
                        "True Stereo 引擎已啟動"
                    } else {
                        "True Stereo 引擎已暫停"
                    });
                }
                TrayCommand::ToggleSwapLr => {
                    // Already persisted in tray background thread; keep UI state synced
                    self.config.swap_lr = self.engine.params.swap_lr.load(Ordering::Relaxed);
                }
                TrayCommand::Quit => {
                    self.flush_config_if_due(true);
                    self.allow_quit.store(true, Ordering::Release);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.engine.set_test_tone(TestToneMode::Off);
        self.flush_config_if_due(true);
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = ShowWindow(HWND(self.hwnd_raw as *mut _), SW_HIDE);
            }
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn is_window_visible(&self) -> bool {
        if self.hwnd_raw == 0 {
            return true;
        }
        unsafe {
            let hwnd = HWND(self.hwnd_raw as *mut _);
            IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
        }
    }
}

impl eframe::App for TrueStereoApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_config_if_due(true);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.start_hidden_frames > 0 {
            self.start_hidden_frames -= 1;
            self.hide_to_tray(ctx);
            return;
        }

        self.handle_tray_commands(ctx);
        self.flush_config_if_due(false);

        // Minimize to system tray on window X click (so audio keeps running silently!)
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_quit.load(Ordering::Acquire)
            && self.tray.is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
            return;
        }

        // True 0%-GPU / 0%-UI-CPU sleep while minimized to tray OR taskbar!
        if !self.is_window_visible() {
            return;
        }

        let snap = self.engine.snapshot();

        // Auto-refresh UI device list whenever Windows fires a hot-plug event (zero manual refresh!)
        if snap.device_list_version != self.last_dev_version {
            self.last_dev_version = snap.device_list_version;
            self.refresh_devices();
            self.left_vol_cache.invalidate();
            self.right_vol_cache.invalidate();
        }

        // Periodically poll hardware endpoint volume via cached COM handles (zero CoCreateInstance churn!)
        if self.last_vol_poll.elapsed() >= Duration::from_secs(1) {
            self.last_vol_poll = Instant::now();
            self.left_hw_vol = self.left_vol_cache.get(&self.config.left_device.endpoint_id);
            self.right_hw_vol = self.right_vol_cache.get(&self.config.right_device.endpoint_id);
        }

        // Smooth 20 FPS telemetry & VU meter updates ONLY while window is visible and unminimized
        ctx.request_repaint_after(Duration::from_millis(50));

        let mut config_changed = false;
        let mut slider_changed = false;

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(16.0))
            .show(ctx, |ui| {
                // ===== Top Header Bar =====
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("TRUE STEREO")
                                    .size(22.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.add_space(6.0);
                            badge(
                                ui,
                                if snap.all_memory_locked {
                                    format!(
                                        "RAM 實體鎖定 ({} KB)",
                                        snap.total_locked_bytes / 1024
                                    )
                                } else {
                                    "RAM 未鎖定".into()
                                },
                                if snap.all_memory_locked {
                                    COLOR_OK
                                } else {
                                    COLOR_WARN
                                },
                            );
                            if snap.left.mmcss_active || snap.right.mmcss_active {
                                badge(ui, "Pro Audio 即時排程".into(), COLOR_LEFT);
                            }
                            if snap.left.state == WorkerState::Streaming
                                && snap.right.state == WorkerState::Streaming
                            {
                                let delta_ms = (snap.left.buffer_ms - snap.right.buffer_ms).abs();
                                let phase_color = if delta_ms < 0.25 {
                                    COLOR_RIGHT
                                } else {
                                    COLOR_WARN
                                };
                                badge(
                                    ui,
                                    format!("L/R 相位差 {:.2} ms", delta_ms),
                                    phase_color,
                                );
                            }
                        });
                        ui.label(
                            RichText::new("雙音訊設備原生級立體聲聚合引擎 • 動態 ASRC 時鐘鎖定 • 免手動 Refresh")
                                .size(12.0)
                                .color(COLOR_MUTED),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let running = self.engine.is_running();
                        let btn_text = if running {
                            "● 引擎運作中 (點擊暫停)"
                        } else {
                            "▶ 啟動 True Stereo"
                        };
                        let btn_fill = if running {
                            Color32::from_rgb(21, 128, 61)
                        } else {
                            Color32::from_rgb(37, 99, 235)
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(btn_text).size(13.5).strong().color(Color32::WHITE),
                                )
                                .fill(btn_fill)
                                .min_size(Vec2::new(178.0, 34.0))
                                .rounding(Rounding::same(8.0)),
                            )
                            .clicked()
                        {
                            if running {
                                self.engine.set_test_tone(TestToneMode::Off);
                            }
                            self.engine.set_running(!running);
                        }
                    });
                });

                if self.engine.test_tone() != TestToneMode::Off {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("⚠ 目前正在輸出內建測試訊號（已覆蓋系統音訊）")
                                .size(12.0)
                                .strong()
                                .color(COLOR_WARN),
                        );
                        if ui.button("立即關閉測試音").clicked() {
                            self.engine.set_test_tone(TestToneMode::Off);
                        }
                    });
                }

                ui.add_space(12.0);

                egui::ScrollArea::vertical().show(ui, |ui| {
                    // ===== 1. Virtual Input Source Card =====
                    card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("1. 虛擬雙聲道輸入來源 (Windows 系統播放目標)")
                                    .strong()
                                    .size(14.0)
                                    .color(Color32::WHITE),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                state_pill(ui, snap.capture_state);
                                if snap.capture_sr > 0 {
                                    ui.label(
                                        RichText::new(format!("{} Hz", snap.capture_sr))
                                            .size(11.5)
                                            .color(COLOR_MUTED),
                                    );
                                }
                            });
                        });

                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(RichText::new("擷取模式:").color(COLOR_MUTED));
                            if ui
                                .selectable_value(
                                    &mut self.config.capture_mode,
                                    CaptureMode::DirectCapture,
                                    "直接擷取 (CABLE Output — 推薦低延遲)",
                                )
                                .changed()
                            {
                                self.config.input_device = DeviceBinding::default();
                                config_changed = true;
                            }
                            if ui
                                .selectable_value(
                                    &mut self.config.capture_mode,
                                    CaptureMode::LoopbackRender,
                                    "Loopback 監聽 (任意播放裝置)",
                                )
                                .changed()
                            {
                                self.config.input_device = DeviceBinding::default();
                                config_changed = true;
                            }
                        });

                        ui.add_space(4.0);

                        let source_list = match self.config.capture_mode {
                            CaptureMode::DirectCapture => &self.capture_devices,
                            CaptureMode::LoopbackRender => &self.render_devices,
                        };

                        ui.horizontal(|ui| {
                            ui.label(RichText::new("來源端點:").color(COLOR_MUTED));
                            let selected_text = if self.config.input_device.is_empty() {
                                "— 請選擇虛擬音訊來源 —".to_string()
                            } else {
                                self.config.input_device.friendly_name.clone()
                            };
                            egui::ComboBox::from_id_salt("input_source_combo")
                                .width(430.0)
                                .selected_text(selected_text)
                                .show_ui(ui, |ui| {
                                    for dev in source_list {
                                        let is_sel = self.config.input_device.endpoint_id
                                            == dev.endpoint_id;
                                        if ui.selectable_label(is_sel, dev.display_label()).clicked()
                                        {
                                            self.config.input_device = dev.to_binding();
                                            config_changed = true;
                                        }
                                    }
                                });
                        });

                        let has_virtual = source_list
                            .iter()
                            .any(|d| d.transport == TransportKind::Virtual);
                        if !has_virtual {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("提示：尚未偵測到 VB-Cable 等虛擬裝置。建議安裝 VB-Cable（並將 CABLE Input 改名為 True Stereo 設為 Windows 預設播放裝置），或在上方切換為 Loopback 監聽模式。")
                                    .size(11.5)
                                    .color(COLOR_WARN),
                            );
                        }

                        if !snap.capture_error.is_empty()
                            && snap.capture_state != WorkerState::Streaming
                        {
                            ui.label(
                                RichText::new(format!("狀態訊息: {}", snap.capture_error))
                                    .size(11.5)
                                    .color(COLOR_WARN),
                            );
                        }
                    });

                    ui.add_space(10.0);

                    // ===== 2. Dual Independent L / R Speaker Cards =====
                    let mut left_vol_req: Option<(f32, bool)> = None;
                    let mut right_vol_req: Option<(f32, bool)> = None;

                    ui.columns(2, |cols| {
                        // Left Channel Card
                        let act_l = render_channel_card(
                            &mut cols[0],
                            "LEFT 左聲道設備",
                            COLOR_LEFT,
                            "left_dev_combo",
                            &mut self.config.left_device,
                            &self.render_devices,
                            &snap.left,
                            self.left_hw_vol,
                        );
                        if act_l.binding_changed {
                            config_changed = true;
                        }
                        if act_l.new_hw_vol.is_some() {
                            left_vol_req = act_l.new_hw_vol;
                        }

                        // Right Channel Card
                        let act_r = render_channel_card(
                            &mut cols[1],
                            "RIGHT 右聲道設備",
                            COLOR_RIGHT,
                            "right_dev_combo",
                            &mut self.config.right_device,
                            &self.render_devices,
                            &snap.right,
                            self.right_hw_vol,
                        );
                        if act_r.binding_changed {
                            config_changed = true;
                        }
                        if act_r.new_hw_vol.is_some() {
                            right_vol_req = act_r.new_hw_vol;
                        }
                    });

                    // Apply live hardware endpoint volume changes (only update cached UI value on Ok!)
                    if let Some((scalar, muted)) = left_vol_req {
                        match self.left_vol_cache.set(
                            &self.config.left_device.endpoint_id,
                            scalar,
                            muted,
                        ) {
                            Ok(()) => self.left_hw_vol = Some((scalar, muted)),
                            Err(e) => {
                                self.set_toast(format!("左聲道音量設定失敗: {e}"));
                                self.left_hw_vol = self.left_vol_cache.get(&self.config.left_device.endpoint_id);
                            }
                        }
                        if self.link_hw_volume {
                            match self.right_vol_cache.set(
                                &self.config.right_device.endpoint_id,
                                scalar,
                                muted,
                            ) {
                                Ok(()) => self.right_hw_vol = Some((scalar, muted)),
                                Err(e) => {
                                    self.set_toast(format!("右聲道音量設定失敗: {e}"));
                                    self.right_hw_vol = self.right_vol_cache.get(&self.config.right_device.endpoint_id);
                                }
                            }
                        }
                        self.last_vol_poll = Instant::now();
                    } else if let Some((scalar, muted)) = right_vol_req {
                        match self.right_vol_cache.set(
                            &self.config.right_device.endpoint_id,
                            scalar,
                            muted,
                        ) {
                            Ok(()) => self.right_hw_vol = Some((scalar, muted)),
                            Err(e) => {
                                self.set_toast(format!("右聲道音量設定失敗: {e}"));
                                self.right_hw_vol = self.right_vol_cache.get(&self.config.right_device.endpoint_id);
                            }
                        }
                        if self.link_hw_volume {
                            match self.left_vol_cache.set(
                                &self.config.left_device.endpoint_id,
                                scalar,
                                muted,
                            ) {
                                Ok(()) => self.left_hw_vol = Some((scalar, muted)),
                                Err(e) => {
                                    self.set_toast(format!("左聲道音量設定失敗: {e}"));
                                    self.left_hw_vol = self.left_vol_cache.get(&self.config.left_device.endpoint_id);
                                }
                            }
                        }
                        self.last_vol_poll = Instant::now();
                    }

                    ui.add_space(10.0);

                    // ===== 3. Quick Controls & Built-in L/R Verification =====
                    card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("2. 雙聲道模式與低延遲設定")
                                    .strong()
                                    .size(14.0)
                                    .color(Color32::WHITE),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .button("對齊左右硬體音量")
                                    .on_hover_text(
                                        "將右聲道硬體音量立即對齊至與左聲道相同的百分比並取消靜音（也可以直接在上方卡片拉動滑桿）。",
                                    )
                                    .clicked()
                                {
                                    let target = self
                                        .left_hw_vol
                                        .or(self.right_hw_vol)
                                        .map(|(v, _)| v)
                                        .unwrap_or(0.6);
                                    let r1 = self.left_vol_cache.set(
                                        &self.config.left_device.endpoint_id,
                                        target,
                                        false,
                                    );
                                    let r2 = self.right_vol_cache.set(
                                        &self.config.right_device.endpoint_id,
                                        target,
                                        false,
                                    );
                                    if r1.is_ok() {
                                        self.left_hw_vol = Some((target, false));
                                    }
                                    if r2.is_ok() {
                                        self.right_hw_vol = Some((target, false));
                                    }
                                    self.last_vol_poll = Instant::now();
                                    if r1.is_ok() && r2.is_ok() {
                                        self.set_toast(format!(
                                            "已將左右實體喇叭硬體音量對齊至 {:.0}%",
                                            target * 100.0
                                        ));
                                    } else {
                                        self.set_toast("部分設備尚未綁定或無法設定硬體音量");
                                    }
                                }

                                ui.checkbox(&mut self.link_hw_volume, "連動左右硬體音量")
                                    .on_hover_text(
                                        "勾選時，拖曳任一邊的硬體音量滑桿會同步調整左右兩顆喇叭；取消勾選即可各自獨立微調。",
                                    );
                            });
                        });

                        ui.add_space(6.0);

                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("聲道輸出:").color(COLOR_MUTED));
                            if ui
                                .selectable_value(
                                    &mut self.config.channel_mode,
                                    ChannelMapMode::DuplicateBoth,
                                    "單體喇叭最佳化 (L→L+R / R→L+R)",
                                )
                                .changed()
                            {
                                config_changed = true;
                            }
                            if ui
                                .selectable_value(
                                    &mut self.config.channel_mode,
                                    ChannelMapMode::StrictSingleSide,
                                    "嚴格單邊 (L→L / R→R)",
                                )
                                .changed()
                            {
                                config_changed = true;
                            }

                            ui.separator();

                            if ui
                                .checkbox(&mut self.config.swap_lr, "左右互換 (Swap L/R)")
                                .changed()
                            {
                                config_changed = true;
                            }
                        });

                        ui.add_space(6.0);

                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("延遲策略:").color(COLOR_MUTED));
                            if ui
                                .selectable_value(
                                    &mut self.config.latency_profile,
                                    LatencyProfile::UltraLow,
                                    "極致低延遲 (~6ms)",
                                )
                                .changed()
                            {
                                config_changed = true;
                            }
                            if ui
                                .selectable_value(
                                    &mut self.config.latency_profile,
                                    LatencyProfile::Balanced,
                                    "原生平衡 (~10ms 推薦)",
                                )
                                .changed()
                            {
                                config_changed = true;
                            }
                            if ui
                                .selectable_value(
                                    &mut self.config.latency_profile,
                                    LatencyProfile::Safe,
                                    "高餘裕穩定 (~20ms)",
                                )
                                .changed()
                            {
                                config_changed = true;
                            }

                            ui.separator();

                            if ui
                                .checkbox(
                                    &mut self.config.exclusive_mode,
                                    "WASAPI 獨佔超低延遲 (Bit-Perfect)",
                                )
                                .on_hover_text(
                                    "繞過 Windows 混音器直通 USB 驅動（3~5 ms 硬體週期），延遲可壓低近一半且音質無損直通；若裝置不支援則自動無縫回退至低延遲共享模式。",
                                )
                                .changed()
                            {
                                config_changed = true;
                            }
                        });
                    });

                    ui.add_space(10.0);

                    // ===== 4. Advanced Collapsible Section (Hidden by default for clean wired UX) =====
                    card_frame().show(ui, |ui| {
                        egui::CollapsingHeader::new(
                            RichText::new("進階微調與系統設定（手動延遲補償 / 增益平衡 / 開機自啟）")
                                .strong()
                                .color(Color32::from_rgb(203, 213, 225)),
                        )
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("雙 USB / 有線設備預設為 0.0 ms 即可；若未來改接藍牙或不同型號混搭，可在此以 0.1 ms 精度補償固定延遲差。")
                                    .size(11.5)
                                    .color(COLOR_MUTED),
                            );
                            ui.add_space(4.0);

                            egui::Grid::new("adv_grid")
                                .num_columns(3)
                                .spacing([12.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("左聲道手動延遲 (ms):");
                                    if ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.config.left_delay_ms,
                                                0.0..=250.0,
                                            )
                                            .step_by(0.1)
                                            .suffix(" ms"),
                                        )
                                        .changed()
                                    {
                                        slider_changed = true;
                                    }
                                    if ui.button("歸零").clicked() {
                                        self.config.left_delay_ms = 0.0;
                                        config_changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("右聲道手動延遲 (ms):");
                                    if ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.config.right_delay_ms,
                                                0.0..=250.0,
                                            )
                                            .step_by(0.1)
                                            .suffix(" ms"),
                                        )
                                        .changed()
                                    {
                                        slider_changed = true;
                                    }
                                    if ui.button("歸零").clicked() {
                                        self.config.right_delay_ms = 0.0;
                                        config_changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("主輸出增益 Trim (dB):");
                                    if ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.config.master_trim_db,
                                                -24.0..=6.0,
                                            )
                                            .step_by(0.5)
                                            .suffix(" dB"),
                                        )
                                        .changed()
                                    {
                                        slider_changed = true;
                                    }
                                    if ui.button("0 dB").clicked() {
                                        self.config.master_trim_db = 0.0;
                                        config_changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("左 / 右獨立平衡 Trim (dB):");
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(
                                                egui::DragValue::new(&mut self.config.left_trim_db)
                                                    .speed(0.1)
                                                    .range(-12.0..=12.0)
                                                    .prefix("L: ")
                                                    .suffix(" dB"),
                                            )
                                            .changed()
                                        {
                                            slider_changed = true;
                                        }
                                        if ui
                                            .add(
                                                egui::DragValue::new(&mut self.config.right_trim_db)
                                                    .speed(0.1)
                                                    .range(-12.0..=12.0)
                                                    .prefix("R: ")
                                                    .suffix(" dB"),
                                            )
                                            .changed()
                                        {
                                            slider_changed = true;
                                        }
                                    });
                                    if ui.button("重設").clicked() {
                                        self.config.left_trim_db = 0.0;
                                        self.config.right_trim_db = 0.0;
                                        config_changed = true;
                                    }
                                    ui.end_row();
                                });

                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .checkbox(&mut self.config.left_invert, "左聲道反相 (Invert L)")
                                    .changed()
                                {
                                    config_changed = true;
                                }
                                if ui
                                    .checkbox(&mut self.config.right_invert, "右聲道反相 (Invert R)")
                                    .changed()
                                {
                                    config_changed = true;
                                }
                                if ui
                                    .checkbox(
                                        &mut self.config.hide_bluetooth_hfp,
                                        "自動過濾藍牙免持 (HFP) 端點",
                                    )
                                    .changed()
                                {
                                    self.refresh_devices();
                                    config_changed = true;
                                }
                            });

                            ui.separator();

                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .checkbox(
                                        &mut self.config.start_with_windows,
                                        "隨 Windows 開機自動啟動（背景常駐）",
                                    )
                                    .changed()
                                {
                                    match set_windows_autostart(self.config.start_with_windows) {
                                        Ok(()) => {
                                            self.set_toast(if self.config.start_with_windows {
                                                "已啟用開機自動啟動"
                                            } else {
                                                "已關閉開機自動啟動"
                                            });
                                        }
                                        Err(e) => {
                                            self.set_toast(format!("設定開機自啟失敗: {e}"));
                                            self.config.start_with_windows =
                                                !self.config.start_with_windows;
                                        }
                                    }
                                    config_changed = true;
                                }

                                if ui
                                    .checkbox(&mut self.config.auto_start_engine, "開啟程式自動啟動引擎")
                                    .changed()
                                {
                                    config_changed = true;
                                }

                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("完全結束程式").clicked() {
                                        self.allow_quit.store(true, Ordering::Release);
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                });
                            });
                        });
                    });

                    ui.add_space(10.0);

                    // ===== 5. Dedicated Test & Stress-Testing Panel =====
                    card_frame().show(ui, |ui| {
                        egui::CollapsingHeader::new(
                            RichText::new("測試功能面板（聲道校驗 / 相位照妖鏡 / 模擬單邊卡頓與欠載壓測）")
                                .strong()
                                .color(COLOR_LEFT),
                        )
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("內建測試訊號:").color(COLOR_MUTED));
                                let mut tone = self.engine.test_tone();
                                let prev = tone;
                                ui.selectable_value(&mut tone, TestToneMode::Off, "關閉");
                                ui.selectable_value(&mut tone, TestToneMode::LeftOnly, "左耳 (440Hz)");
                                ui.selectable_value(&mut tone, TestToneMode::RightOnly, "右耳 (554Hz)");
                                ui.selectable_value(&mut tone, TestToneMode::Alternating, "左右輪流");
                                ui.selectable_value(
                                    &mut tone,
                                    TestToneMode::MonoPinkNoise,
                                    "單聲道粉紅噪音 (相位照妖鏡)",
                                );
                                if tone != prev {
                                    self.engine.set_test_tone(tone);
                                    if tone != TestToneMode::Off && !self.engine.is_running() {
                                        self.engine.set_running(true);
                                    }
                                }
                            });

                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(6.0);

                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("單邊壓測目標:").color(COLOR_MUTED));
                                ui.selectable_value(
                                    &mut self.stress_target_side,
                                    StereoSide::Right,
                                    "右聲道 (R)",
                                );
                                ui.selectable_value(
                                    &mut self.stress_target_side,
                                    StereoSide::Left,
                                    "左聲道 (L)",
                                );
                            });

                            ui.add_space(6.0);

                            let side_label = match self.stress_target_side {
                                StereoSide::Left => "左聲道",
                                StereoSide::Right => "右聲道",
                            };

                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .button("模擬單邊卡頓 (+10 ms)")
                                    .on_hover_text(
                                        "對單邊輸出執行緒注入一次 10 ms 排程卡頓（模擬 Apex / Easy Anti-Cheat 核心抖動），觀察 L/R 相位差自動拉回速度。",
                                    )
                                    .clicked()
                                {
                                    self.engine.inject_channel_stall(self.stress_target_side, 10);
                                    self.set_toast(format!(
                                        "已對{side_label}注入 +10 ms 卡頓，請觀察頂部 L/R 相位差自動收斂"
                                    ));
                                }

                                if ui
                                    .button("模擬重度卡頓 (+25 ms)")
                                    .on_hover_text(
                                        "對單邊注入一次 25 ms 重度核心卡頓，測試極端遊戲載入或驅動卡死時的恢復表現。",
                                    )
                                    .clicked()
                                {
                                    self.engine.inject_channel_stall(self.stress_target_side, 25);
                                    self.set_toast(format!(
                                        "已對{side_label}注入 +25 ms 重度卡頓，請觀察自動同步恢復"
                                    ));
                                }

                                if ui
                                    .button("強制觸發單邊欠載 (Starve)")
                                    .on_hover_text(
                                        "立即掏空單邊 Ring Buffer 觸發真實欠載，驗證零爆音淡入與 70% 安全水位重鎖。",
                                    )
                                    .clicked()
                                {
                                    self.engine.inject_channel_starve(self.stress_target_side);
                                    self.set_toast(format!(
                                        "已對{side_label}強制觸發單邊欠載，驗證無爆音重鎖與相位對齊"
                                    ));
                                }

                                if ui.button("欠載／自癒計數歸零").clicked() {
                                    self.engine.reset_counters();
                                    self.set_toast("已將左右欠載與自癒計數歸零");
                                }

                                if ui
                                    .button("開啟診斷紀錄")
                                    .on_hover_text("開啟 events.log 所在資料夾，方便排查隔夜自癒／欠載原因。")
                                    .clicked()
                                {
                                    match crate::audio::diag::log_dir() {
                                        Some(dir) => {
                                            let _ = std::fs::create_dir_all(&dir);
                                            match std::process::Command::new("explorer")
                                                .arg(&dir)
                                                .spawn()
                                            {
                                                Ok(_) => self.set_toast(format!(
                                                    "已開啟診斷紀錄資料夾：{}",
                                                    dir.display()
                                                )),
                                                Err(e) => self.set_toast(format!(
                                                    "無法開啟資料夾 ({e})：{}",
                                                    dir.display()
                                                )),
                                            }
                                        }
                                        None => self.set_toast("無法取得診斷紀錄資料夾路徑"),
                                    }
                                }
                            });

                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("小提示：播放音樂或開啟上方「單聲道粉紅噪音」後按下模擬按鈕，觀察頂部 L/R 相位差數值與中央人聲／噪音結像是否迅速無爆音歸位。")
                                    .size(11.5)
                                    .color(COLOR_MUTED),
                            );
                        });
                    });

                    if let Some((ref msg, ts)) = self.status_toast {
                        if ts.elapsed() < Duration::from_secs(4) {
                            ui.add_space(6.0);
                            ui.label(RichText::new(msg).color(COLOR_LEFT).size(12.0));
                        }
                    }
                });
            });

        if config_changed {
            self.sync_config_and_save();
        } else if slider_changed {
            self.sync_config_live();
        }
    }
}

struct ChannelCardAction {
    binding_changed: bool,
    new_hw_vol: Option<(f32, bool)>,
}

#[allow(clippy::too_many_arguments)]
fn render_channel_card(
    ui: &mut egui::Ui,
    title: &str,
    accent: Color32,
    combo_id: &str,
    binding: &mut DeviceBinding,
    devices: &[AudioDeviceInfo],
    snap: &ChannelSnapshot,
    hw_vol: Option<(f32, bool)>,
) -> ChannelCardAction {
    let mut binding_changed = false;
    let mut new_hw_vol: Option<(f32, bool)> = None;

    card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).strong().size(14.5).color(accent));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                state_pill(ui, snap.state);
            });
        });

        ui.add_space(6.0);

        let selected_label = if binding.is_empty() {
            "— 請選擇實體音訊設備 —".to_string()
        } else {
            binding.friendly_name.clone()
        };

        egui::ComboBox::from_id_salt(combo_id)
            .width(ui.available_width() - 8.0)
            .selected_text(selected_label)
            .show_ui(ui, |ui| {
                for dev in devices {
                    let is_sel = binding.endpoint_id == dev.endpoint_id;
                    if ui.selectable_label(is_sel, dev.display_label()).clicked() {
                        *binding = dev.to_binding();
                        binding_changed = true;
                    }
                }
            });

        ui.add_space(8.0);

        // Live VU Meter Bar
        let meter_val = snap.peak_level.clamp(0.0, 1.0);
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, Rounding::same(4.0), Color32::from_rgb(15, 23, 42));
        if meter_val > 0.002 {
            let mut fill_rect = rect;
            fill_rect.max.x = rect.min.x + rect.width() * meter_val;
            painter.rect_filled(fill_rect, Rounding::same(4.0), accent);
        }

        ui.add_space(8.0);

        // Live Telemetry Grid
        egui::Grid::new(format!("{combo_id}_stats"))
            .num_columns(2)
            .spacing([12.0, 3.0])
            .show(ui, |ui| {
                ui.label(RichText::new("介面 / 取樣率:").size(11.5).color(COLOR_MUTED));
                let mode_tag = if snap.exclusive_mode {
                    "獨佔超低延遲"
                } else if snap.low_latency_mode {
                    "低延遲"
                } else {
                    "標準共享"
                };
                let sr_str = if snap.sample_rate > 0 {
                    format!(
                        "{} • {} Hz ({})",
                        snap.transport.label(),
                        snap.sample_rate,
                        mode_tag
                    )
                } else {
                    "—".into()
                };
                ui.label(RichText::new(sr_str).size(11.5).color(if snap.exclusive_mode {
                    accent
                } else {
                    Color32::WHITE
                }));
                ui.end_row();

                ui.label(RichText::new("緩衝延遲:").size(11.5).color(COLOR_MUTED));
                ui.label(
                    RichText::new(format!("{:.1} ms (目標 {:.1} ms)", snap.buffer_ms, snap.target_ms))
                        .size(11.5)
                        .color(Color32::WHITE),
                );
                ui.end_row();

                ui.label(RichText::new("ASRC 時鐘補償:").size(11.5).color(COLOR_MUTED));
                ui.label(
                    RichText::new(format!("{:+.1} ppm", snap.drift_ppm))
                        .size(11.5)
                        .color(accent),
                );
                ui.end_row();

                ui.label(RichText::new("穩定度:").size(11.5).color(COLOR_MUTED));
                ui.label(
                    RichText::new(format!(
                        "欠載 {} • 瞬移修正 {} • 自癒 {}",
                        snap.underruns, snap.phase_snaps, snap.recoveries
                    ))
                    .size(11.5)
                    .color(if snap.underruns == 0 {
                        COLOR_OK
                    } else {
                        COLOR_WARN
                    }),
                );
                ui.end_row();
            });

        // Direct Hardware Endpoint Volume Slider & Mute Control
        if let Some((scalar, muted)) = hw_vol {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let mut pct = (scalar * 100.0).round().clamp(0.0, 100.0) as i32;
                let mute_label = if muted { "已靜音" } else { "硬體音量" };
                let mute_btn = egui::Button::new(
                    RichText::new(mute_label)
                        .size(11.5)
                        .color(if muted { COLOR_ERR } else { COLOR_MUTED }),
                )
                .min_size(Vec2::new(56.0, 20.0));
                if ui
                    .add(mute_btn)
                    .on_hover_text("點擊切換此設備靜音 / 取消靜音")
                    .clicked()
                {
                    new_hw_vol = Some((scalar, !muted));
                }

                ui.spacing_mut().slider_width = (ui.available_width() - 56.0).max(90.0);
                if ui
                    .add(egui::Slider::new(&mut pct, 0..=100).suffix("%"))
                    .changed()
                {
                    new_hw_vol = Some(((pct as f32) / 100.0, false));
                }
            });
        }

        if !snap.last_error.is_empty() && snap.state != WorkerState::Streaming {
            ui.add_space(4.0);
            ui.label(
                RichText::new(&snap.last_error)
                    .size(11.0)
                    .color(COLOR_WARN),
            );
        }
    });

    ChannelCardAction {
        binding_changed,
        new_hw_vol,
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(COLOR_BG_CARD)
        .stroke(Stroke::new(1.0_f32, COLOR_BORDER))
        .rounding(Rounding::same(10.0))
        .inner_margin(12.0)
}

fn badge(ui: &mut egui::Ui, text: String, color: Color32) {
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32);
    egui::Frame::none()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, color))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(color));
        });
}

fn state_pill(ui: &mut egui::Ui, st: WorkerState) {
    let color = match st {
        WorkerState::Streaming => COLOR_OK,
        WorkerState::Syncing | WorkerState::Initializing | WorkerState::Searching => COLOR_WARN,
        WorkerState::Recovering => COLOR_ERR,
        WorkerState::Idle => COLOR_MUTED,
    };
    badge(ui, st.label().to_string(), color);
}

fn configure_fonts_and_style(ctx: &egui::Context) {
    // Load native Windows Traditional Chinese font (Microsoft JhengHei)
    let mut fonts = FontDefinitions::default();
    let candidate_paths = [
        r"C:\Windows\Fonts\msjh.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\mingliu.ttc",
    ];
    for path in candidate_paths {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_cjk".to_owned(), FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "win_cjk".to_owned());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("win_cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(15, 19, 27);
    visuals.window_fill = Color32::from_rgb(15, 19, 27);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(33, 41, 56);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(46, 58, 79);
    visuals.widgets.active.bg_fill = Color32::from_rgb(56, 189, 248);
    ctx.set_visuals(visuals);
}

/// On fresh install, smartly auto-detect VB-Cable / "True Stereo" virtual endpoint
/// and "LEFT" / "RIGHT" named speakers (such as A1 LEFT & A1 RIGHT).
fn auto_suggest_initial_bindings(
    cfg: &mut AppConfig,
    renders: &[AudioDeviceInfo],
    captures: &[AudioDeviceInfo],
) {
    if cfg.input_device.is_empty() {
        if let Some(vc) = captures
            .iter()
            .find(|d| d.transport == TransportKind::Virtual)
        {
            cfg.capture_mode = CaptureMode::DirectCapture;
            cfg.input_device = vc.to_binding();
        } else if let Some(vr) = renders
            .iter()
            .find(|d| d.transport == TransportKind::Virtual)
        {
            cfg.capture_mode = CaptureMode::LoopbackRender;
            cfg.input_device = vr.to_binding();
        }
    }

    if cfg.left_device.is_empty() {
        if let Some(left) = renders.iter().find(|d| {
            let up = d.friendly_name.to_uppercase();
            d.transport != TransportKind::Virtual && (up.contains("LEFT") || up.contains("左"))
        }) {
            cfg.left_device = left.to_binding();
        }
    }

    if cfg.right_device.is_empty() {
        if let Some(right) = renders.iter().find(|d| {
            let up = d.friendly_name.to_uppercase();
            d.transport != TransportKind::Virtual && (up.contains("RIGHT") || up.contains("右"))
        }) {
            cfg.right_device = right.to_binding();
        }
    }
}
