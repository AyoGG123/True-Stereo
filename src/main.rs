#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod ui;

use crate::ui::tray::generate_app_icon_rgba;
use crate::ui::window::TrueStereoApp;
use egui::IconData;

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--list-devices") {
        print_devices_cli();
        return Ok(());
    }
    if args.iter().any(|a| a == "--probe-engine") {
        let exclusive = args.iter().any(|a| a == "--exclusive");
        let ultra_low = args.iter().any(|a| a == "--ultra-low");
        run_live_engine_probe(exclusive, ultra_low);
        return Ok(());
    }

    let start_minimized = args.iter().any(|a| a == "--minimized");

    let (rgba, width, height) = generate_app_icon_rgba();
    let icon = IconData {
        rgba,
        width,
        height,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("True Stereo — 雙設備原生級立體聲聚合引擎")
            .with_inner_size([780.0, 650.0])
            .with_min_inner_size([680.0, 540.0])
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(
        "True Stereo",
        options,
        Box::new(move |cc| Ok(Box::new(TrueStereoApp::new(cc, start_minimized)))),
    )
}

fn print_devices_cli() {
    use crate::audio::wasapi::{list_active_devices, DeviceFlow};
    println!("=== Active Render (Output) Devices ===");
    match list_active_devices(DeviceFlow::Render, false) {
        Ok(list) => {
            for d in list {
                println!(
                    "  {} | hfp={} | id={}",
                    d.display_label(),
                    d.is_bluetooth_hfp,
                    d.endpoint_id
                );
            }
        }
        Err(e) => eprintln!("Error enumerating render devices: {e}"),
    }

    println!("\n=== Active Capture (Input) Devices ===");
    match list_active_devices(DeviceFlow::Capture, false) {
        Ok(list) => {
            for d in list {
                println!(
                    "  {} | hfp={} | id={}",
                    d.display_label(),
                    d.is_bluetooth_hfp,
                    d.endpoint_id
                );
            }
        }
        Err(e) => eprintln!("Error enumerating capture devices: {e}"),
    }
}

fn run_live_engine_probe(exclusive: bool, ultra_low: bool) {
    use crate::audio::engine::StereoEngine;
    use crate::audio::wasapi::{list_active_devices, DeviceFlow, TransportKind};
    use crate::config::{AppConfig, CaptureMode, LatencyProfile};
    use std::time::Duration;

    let renders = list_active_devices(DeviceFlow::Render, true).unwrap_or_default();
    let captures = list_active_devices(DeviceFlow::Capture, true).unwrap_or_default();

    let mut cfg = AppConfig::default();
    cfg.exclusive_mode = exclusive;
    if ultra_low {
        cfg.latency_profile = LatencyProfile::UltraLow;
    }
    if let Some(vc) = captures.iter().find(|d| d.transport == TransportKind::Virtual) {
        cfg.capture_mode = CaptureMode::DirectCapture;
        cfg.input_device = vc.to_binding();
    } else if let Some(vr) = renders.iter().find(|d| d.transport == TransportKind::Virtual) {
        cfg.capture_mode = CaptureMode::LoopbackRender;
        cfg.input_device = vr.to_binding();
    }
    if let Some(l) = renders.iter().find(|d| d.friendly_name.to_uppercase().contains("LEFT")) {
        cfg.left_device = l.to_binding();
    }
    if let Some(r) = renders.iter().find(|d| d.friendly_name.to_uppercase().contains("RIGHT")) {
        cfg.right_device = r.to_binding();
    }

    println!("Probe bindings:");
    println!("  Input ({:?}): {}", cfg.capture_mode, cfg.input_device.friendly_name);
    println!("  Left:  {}", cfg.left_device.friendly_name);
    println!("  Right: {}", cfg.right_device.friendly_name);

    let engine = StereoEngine::new(&cfg);
    engine.set_running(true);
    for tick in 1..=16 {
        std::thread::sleep(Duration::from_millis(500));
        let snap = engine.snapshot();
        println!(
            "[{:>3.1}s] Cap={:?}({}Hz) | L={:?} buf={:5.2}ms(tgt {:.1}) drift={:+6.1}ppm und={} sn={} | R={:?} buf={:5.2}ms(tgt {:.1}) drift={:+6.1}ppm und={} sn={}",
            tick as f32 * 0.5,
            snap.capture_state,
            snap.capture_sr,
            snap.left.state,
            snap.left.buffer_ms,
            snap.left.target_ms,
            snap.left.drift_ppm,
            snap.left.underruns,
            snap.left.phase_snaps,
            snap.right.state,
            snap.right.buffer_ms,
            snap.right.target_ms,
            snap.right.drift_ppm,
            snap.right.underruns,
            snap.right.phase_snaps,
        );
    }
    let snap = engine.snapshot();
    println!(
        "\nFinal: Memory Locked={} ({} KB) | L_excl={} L_low_lat={} L_sr={} snaps={} | R_excl={} R_low_lat={} R_sr={} snaps={} | cap_err='{}' L_err='{}' R_err='{}'",
        snap.all_memory_locked,
        snap.total_locked_bytes / 1024,
        snap.left.exclusive_mode,
        snap.left.low_latency_mode,
        snap.left.sample_rate,
        snap.left.phase_snaps,
        snap.right.exclusive_mode,
        snap.right.low_latency_mode,
        snap.right.sample_rate,
        snap.right.phase_snaps,
        snap.capture_error,
        snap.left.last_error,
        snap.right.last_error
    );
}
