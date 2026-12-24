use crate::audio::wasapi::{create_device_enumerator, ComGuard};
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::core::{implement, w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl, DEVICE_STATE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_CLOSE, WM_POWERBROADCAST, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_OVERLAPPED,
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
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        let _ = self.tx.send(SystemAudioEvent::DeviceStateChanged(id));
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        let _ = self.tx.send(SystemAudioEvent::DeviceAdded(id));
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        let _ = self.tx.send(SystemAudioEvent::DeviceRemoved(id));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(SystemAudioEvent::DefaultDeviceChanged);
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        let id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        let _ = self.tx.send(SystemAudioEvent::PropertyChanged(id));
        Ok(())
    }
}

static POWER_EVENT_TX: parking_lot::Mutex<Option<Sender<SystemAudioEvent>>> =
    parking_lot::Mutex::new(None);

unsafe extern "system" fn power_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_POWERBROADCAST => {
            let code = wparam.0 as u32;
            if let Some(ref tx) = *POWER_EVENT_TX.lock() {
                if code == PBT_APMSUSPEND {
                    let _ = tx.send(SystemAudioEvent::SystemSuspend);
                } else if code == PBT_APMRESUMEAUTOMATIC || code == PBT_APMRESUMESUSPEND {
                    let _ = tx.send(SystemAudioEvent::SystemResume);
                }
            }
            LRESULT(1)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Background monitor listening to Windows Core Audio hot-plug notifications (`IMMNotificationClient`)
/// and ACPI sleep/wake power events (`WM_POWERBROADCAST`).
pub struct HotplugMonitor {
    rx: Receiver<SystemAudioEvent>,
    stop: Arc<AtomicBool>,
    hwnd_raw: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl HotplugMonitor {
    pub fn start() -> Self {
        let (tx, rx) = unbounded();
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

                *POWER_EVENT_TX.lock() = Some(tx_clone);

                // Invisible top-level window (never in Taskbar/Alt-Tab) so WM_POWERBROADCAST
                // broadcast sleep/wake notifications are actually delivered by Windows.
                unsafe {
                    let hinstance = GetModuleHandleW(None).unwrap_or_default();
                    let class_name = w!("TrueStereoPowerMonitor");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(power_wnd_proc),
                        hInstance: hinstance.into(),
                        lpszClassName: class_name,
                        ..Default::default()
                    };
                    let _ = RegisterClassW(&wc);

                    let hwnd = CreateWindowExW(
                        WS_EX_TOOLWINDOW,
                        class_name,
                        w!("TrueStereoPowerMonitor"),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        hinstance,
                        None,
                    );

                    if let Ok(hwnd) = hwnd {
                        hwnd_clone.store(hwnd.0 as isize, Ordering::Release);
                        let mut msg = MSG::default();
                        while !stop_clone.load(Ordering::Acquire) {
                            let ret = GetMessageW(&mut msg, None, 0, 0);
                            if ret.0 <= 0 {
                                break;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    } else {
                        while !stop_clone.load(Ordering::Acquire) {
                            thread::sleep(std::time::Duration::from_millis(200));
                        }
                    }
                }

                *POWER_EVENT_TX.lock() = None;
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
