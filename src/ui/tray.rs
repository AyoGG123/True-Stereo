use crate::audio::engine::LiveParams;
use crossbeam_channel::{unbounded, Receiver, Sender};
use egui::Context;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, PostMessageW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW, WM_CLOSE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    ToggleRunning,
    ToggleSwapLr,
    Quit,
}

pub struct TrayController {
    _tray_icon: TrayIcon,
    rx: Receiver<TrayCommand>,
}

/// Immediately restore and focus the Win32 main window from any thread (bypasses hidden egui loop).
pub fn restore_win32_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Generate a crisp 32x32 RGBA stereo icon (dual cyan/emerald speaker bars on dark badge).
pub fn generate_app_icon_rgba() -> (Vec<u8>, u32, u32) {
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];

    let cx = 15.5_f32;
    let cy = 15.5_f32;

    for y in 0..size {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();

            // Dark circular badge background
            if dist <= 15.0 {
                let mut r = 20u8;
                let mut g = 24u8;
                let mut b = 33u8;
                let mut a = 255u8;

                // Subtle rim ring
                if dist >= 13.6 {
                    r = 68;
                    g = 84;
                    b = 110;
                    if dist > 14.3 {
                        a = ((15.0 - dist) / 0.7 * 255.0).clamp(0.0, 255.0) as u8;
                    }
                }

                // Left speaker bar (vibrant cyan)
                if (7..=13).contains(&x) && (8..=23).contains(&y) {
                    r = 56;
                    g = 189;
                    b = 248;
                }
                // Inner speaker cone dot on Left
                if (9..=11).contains(&x) && (14..=17).contains(&y) {
                    r = 15;
                    g = 23;
                    b = 42;
                }

                // Right speaker bar (vibrant emerald)
                if (18..=24).contains(&x) && (8..=23).contains(&y) {
                    r = 52;
                    g = 211;
                    b = 153;
                }
                // Inner speaker cone dot on Right
                if (20..=22).contains(&x) && (14..=17).contains(&y) {
                    r = 15;
                    g = 23;
                    b = 42;
                }

                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = a;
            }
        }
    }

    (rgba, size, size)
}

impl TrayController {
    pub fn new(
        egui_ctx: Context,
        hwnd_raw: isize,
        params: Arc<LiveParams>,
        allow_quit: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let (rgba, w, h) = generate_app_icon_rgba();
        let icon = Icon::from_rgba(rgba, w, h).map_err(|e| format!("Tray icon error: {e}"))?;

        let show_item = MenuItem::new("顯示主視窗 (Show True Stereo)", true, None);
        let toggle_item = MenuItem::new("啟動 / 暫停音訊引擎", true, None);
        let swap_item = MenuItem::new("左右聲道互換 (Swap L/R)", true, None);
        let quit_item = MenuItem::new("完全結束 True Stereo", true, None);

        let show_id: MenuId = show_item.id().clone();
        let toggle_id: MenuId = toggle_item.id().clone();
        let swap_id: MenuId = swap_item.id().clone();
        let quit_id: MenuId = quit_item.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&toggle_item);
        let _ = menu.append(&swap_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("True Stereo — 原生級雙設備立體聲聚合引擎")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("TrayIconBuilder failed: {e}"))?;

        let (tx, rx): (Sender<TrayCommand>, Receiver<TrayCommand>) = unbounded();

        // Menu click handler (uses native Win32 HWND APIs so it works 100% even when hidden!)
        let tx_menu = tx.clone();
        let ctx_menu = egui_ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == show_id {
                restore_win32_window(hwnd_raw);
                ctx_menu.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx_menu.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx_menu.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx_menu.request_repaint();
                let _ = tx_menu.send(TrayCommand::ShowWindow);
            } else if event.id == toggle_id {
                // Apply immediately in background even while hidden
                let cur = params.running.load(Ordering::Acquire);
                if cur {
                    params.test_tone.store(0, Ordering::Relaxed);
                    params.reset_output_mode_tier();
                    params.reset_adaptive_headroom();
                    params.run_epoch.fetch_add(1, Ordering::Release);
                }
                params.running.store(!cur, Ordering::Release);
                ctx_menu.request_repaint();
                let _ = tx_menu.send(TrayCommand::ToggleRunning);
            } else if event.id == swap_id {
                let next = !params.swap_lr.load(Ordering::Relaxed);
                params.swap_lr.store(next, Ordering::Relaxed);
                // Persist immediately in background even when UI window is SW_HIDE
                let _ = std::thread::Builder::new()
                    .name("true-stereo-save".into())
                    .spawn(move || {
                        let mut cfg = crate::config::AppConfig::load();
                        cfg.swap_lr = next;
                        let _ = cfg.save();
                    });
                ctx_menu.request_repaint();
                let _ = tx_menu.send(TrayCommand::ToggleSwapLr);
            } else if event.id == quit_id {
                allow_quit.store(true, Ordering::Release);
                // Post WM_CLOSE directly without showing/flashing a hidden window
                if hwnd_raw != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            HWND(hwnd_raw as *mut _),
                            WM_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                ctx_menu.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx_menu.request_repaint();
                let _ = tx_menu.send(TrayCommand::Quit);
            }
        }));

        // Tray icon left-click / double-click handler
        let tx_icon = tx;
        let ctx_icon = egui_ctx;
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let should_show = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if should_show {
                restore_win32_window(hwnd_raw);
                ctx_icon.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx_icon.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx_icon.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx_icon.request_repaint();
                let _ = tx_icon.send(TrayCommand::ShowWindow);
            }
        }));

        Ok(Self {
            _tray_icon: tray_icon,
            rx,
        })
    }

    pub fn try_recv(&self) -> Option<TrayCommand> {
        self.rx.try_recv().ok()
    }
}
