use crate::audio::wasapi::{create_device_enumerator, ComGuard};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl, DEVICE_STATE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
    TranslateMessage, UnregisterClassW, CREATESTRUCTW, DEVICE_NOTIFY_WINDOW_HANDLE,
    GWLP_USERDATA, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_CLOSE,
    WM_DESTROY, WM_NCCREATE, WM_NCDESTROY, WM_POWERBROADCAST, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};

#[derive(Debug, Clone)]
pub enum SystemAudioEvent {
    DeviceStateChanged(String),
    DeviceAdded(String),
    DeviceRemoved(String),
    DefaultDeviceChanged,
    PropertyChanged(String),
    SystemSuspend,
    SystemResume,
}

#[inline]
unsafe fn safe_pcwstr(p: &PCWSTR) -> String {
    if p.0.is_null() {
        String::new()
    } else {
        p.to_string().unwrap_or_default()
    }
}

#[implement(IMMNotificationClient)]
struct NotificationClient {
    tx: Sender<SystemAudioEvent>,
}

impl IMMNotificationClient_Impl for NotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        let id = unsafe { safe_pcwstr(pwstrdeviceid) };
        let _ = self.tx.try_send(SystemAudioEvent::DeviceStateChanged(id));
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let id = unsafe { safe_pcwstr(pwstrdeviceid) };
        let _ = self.tx.try_send(SystemAudioEvent::DeviceAdded(id));
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let id = unsafe { safe_pcwstr(pwstrdeviceid) };
        let _ = self.tx.try_send(SystemAudioEvent::DeviceRemoved(id));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        let _ = self.tx.try_send(SystemAudioEvent::DefaultDeviceChanged);
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        let id = unsafe { safe_pcwstr(pwstrdeviceid) };
        let _ = self.tx.try_send(SystemAudioEvent::PropertyChanged(id));
        Ok(())
    }
}

struct PowerWndState {
    tx: Sender<SystemAudioEvent>,
    last_resume: Option<Instant>,
}

static NEXT_CLASS_ID: AtomicU64 = AtomicU64::new(1);

unsafe extern "system" fn power_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_POWERBROADCAST => {
            let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PowerWndState;
            if !state_ptr.is_null() {
                let state = &mut *state_ptr;
                let code = wparam.0 as u32;
                if code == PBT_APMSUSPEND {
                    state.last_resume = None;
                    let _ = state.tx.try_send(SystemAudioEvent::SystemSuspend);
                } else if code == PBT_APMRESUMEAUTOMATIC || code == PBT_APMRESUMESUSPEND {
                    // Deduplicate paired PBT_APMRESUMEAUTOMATIC + PBT_APMRESUMESUSPEND events
                    let should_emit = state
                        .last_resume
                        .map(|t| t.elapsed() >= Duration::from_secs(2))
                        .unwrap_or(true);
                    if should_emit {
                        state.last_resume = Some(Instant::now());
                        let _ = state.tx.try_send(SystemAudioEvent::SystemResume);
                    }
                }
            }
            LRESULT(1)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PowerWndState;
            if !state_ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state_ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Background monitor listening to Windows Core Audio hot-plug notifications (`IMMNotificationClient`)
/// and ACPI / Modern Standby (S0ix) sleep/wake events (`WM_POWERBROADCAST`).
pub struct HotplugMonitor {
    rx: Receiver<SystemAudioEvent>,
    stop: Arc<AtomicBool>,
    hwnd_raw: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl HotplugMonitor {
    pub fn start() -> Self {
        let (tx, rx) = bounded(256);
        let stop = Arc::new(AtomicBool::new(false));
        let hwnd_raw = Arc::new(AtomicIsize::new(0));

        let stop_clone = Arc::clone(&stop);
        let hwnd_clone = Arc::clone(&hwnd_raw);
        let tx_clone = tx.clone();

        let thread = thread::Builder::new()
            .name("true-stereo-hotplug".into())
            .spawn(move || {
                let _com = ComGuard::init_mta();

                let enumerator = create_device_enumerator().ok();
                let client: Option<IMMNotificationClient> = enumerator.as_ref().and_then(|e| {
                    let c: IMMNotificationClient = NotificationClient { tx: tx_clone.clone() }.into();
                    unsafe {
                        if e.RegisterEndpointNotificationCallback(&c).is_ok() {
                            Some(c)
                        } else {
                            log::warn!("RegisterEndpointNotificationCallback failed");
                            None
                        }
                    }
                });

                // Invisible top-level window with unique class name & per-window user state
                // so overlapping HotplugMonitors never clobber each other or leak WNDCLASSW.
                unsafe {
                    let hinstance = GetModuleHandleW(None).unwrap_or_default();
                    let class_id = NEXT_CLASS_ID.fetch_add(1, Ordering::Relaxed);
                    let class_str = format!("TrueStereoPowerMonitor_{class_id}\0");
                    let class_wide: Vec<u16> = class_str.encode_utf16().collect();
                    let class_name = PCWSTR(class_wide.as_ptr());

                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(power_wnd_proc),
                        hInstance: hinstance.into(),
                        lpszClassName: class_name,
                        ..Default::default()
                    };
                    let registered = RegisterClassW(&wc) != 0;

                    let state_ptr = Box::into_raw(Box::new(PowerWndState {
                        tx: tx_clone,
                        last_resume: None,
                    }));

                    let hwnd = CreateWindowExW(
                        WS_EX_TOOLWINDOW,
                        class_name,
                        class_name,
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        hinstance,
                        Some(state_ptr as *const _),
                    );

                    if let Ok(hwnd) = hwnd {
                        hwnd_clone.store(hwnd.0 as isize, Ordering::Release);
                        let power_reg = RegisterSuspendResumeNotification(
                            HANDLE(hwnd.0),
                            DEVICE_NOTIFY_WINDOW_HANDLE,
                        )
                        .ok();

                        let mut msg = MSG::default();
                        while !stop_clone.load(Ordering::Acquire) {
                            let ret = GetMessageW(&mut msg, None, 0, 0);
                            if ret.0 <= 0 {
                                break;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }

                        if let Some(reg) = power_reg {
                            let _ = UnregisterSuspendResumeNotification(reg);
                        }
                        hwnd_clone.store(0, Ordering::Release);
                    } else {
                        drop(Box::from_raw(state_ptr));
                        while !stop_clone.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }

                    if registered {
                        let _ = UnregisterClassW(class_name, hinstance);
                    }
                }

                if let (Some(e), Some(c)) = (enumerator, client) {
                    unsafe {
                        let _ = e.UnregisterEndpointNotificationCallback(&c);
                    }
                }
            })
            .ok();

        Self {
            rx,
            stop,
            hwnd_raw,
            thread,
        }
    }

    pub fn receiver(&self) -> &Receiver<SystemAudioEvent> {
        &self.rx
    }
}

impl Drop for HotplugMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_client_handles_null_pcwstr_safely() {
        let (tx, rx) = bounded(4);
        let client: IMMNotificationClient = NotificationClient { tx }.into();
        let null_ptr = PCWSTR::null();
        unsafe {
            assert!(client.OnDeviceStateChanged(null_ptr, DEVICE_STATE(1)).is_ok());
            assert!(client.OnDeviceAdded(null_ptr).is_ok());
            assert!(client.OnDeviceRemoved(null_ptr).is_ok());
            assert!(client.OnPropertyValueChanged(null_ptr, PROPERTYKEY::default()).is_ok());
        }
        assert!(matches!(rx.try_recv(), Ok(SystemAudioEvent::DeviceStateChanged(s)) if s.is_empty()));
        assert!(matches!(rx.try_recv(), Ok(SystemAudioEvent::DeviceAdded(s)) if s.is_empty()));
        assert!(matches!(rx.try_recv(), Ok(SystemAudioEvent::DeviceRemoved(s)) if s.is_empty()));
        assert!(matches!(rx.try_recv(), Ok(SystemAudioEvent::PropertyChanged(s)) if s.is_empty()));
    }
}
