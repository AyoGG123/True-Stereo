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
        let probe_opts = parse_probe_options(&args);
        run_live_engine_probe(exclusive, ultra_low, &probe_opts);
        return Ok(());
    }

    crate::audio::diag::log_event(
        "APP",
        format!("True Stereo v{} started", env!("CARGO_PKG_VERSION")),
    );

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeOptions {
    inject_stalls_ms: Vec<u32>,
    inject_side: crate::audio::dsp::StereoSide,
    duration_secs: Option<u32>,
}

fn parse_probe_options(args: &[String]) -> ProbeOptions {
    use crate::audio::dsp::StereoSide;

    let mut inject_stalls_ms = Vec::new();
    let mut inject_side = StereoSide::Right;
    let mut duration_secs = None;

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--inject-stall=") {
            push_stall_values(val, &mut inject_stalls_ms);
        } else if arg == "--inject-stall" {
            if let Some(next) = args.get(i + 1) {
                if !next.starts_with("--") {
                    push_stall_values(next, &mut inject_stalls_ms);
                    i += 1;
                } else {
                    inject_stalls_ms.push(10);
                }
            } else {
                inject_stalls_ms.push(10);
            }
        } else if let Some(val) = arg.strip_prefix("--inject-side=") {
            if let Some(side) = parse_side(val) {
                inject_side = side;
            }
        } else if arg == "--inject-side" {
            if let Some(next) = args.get(i + 1) {
                if let Some(side) = parse_side(next) {
                    inject_side = side;
                    i += 1;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--duration=") {
            if let Ok(sec) = val.parse::<u32>() {
                duration_secs = Some(sec.clamp(2, 120));
            }
        } else if arg == "--duration" {
            if let Some(next) = args.get(i + 1) {
                if let Ok(sec) = next.parse::<u32>() {
                    duration_secs = Some(sec.clamp(2, 120));
                    i += 1;
                }
            }
        }
        i += 1;
    }

    ProbeOptions {
        inject_stalls_ms,
        inject_side,
        duration_secs,
    }
}

fn push_stall_values(raw: &str, out: &mut Vec<u32>) {
    for part in raw.split(',') {
        if let Ok(ms) = part.trim().parse::<u32>() {
            if ms > 0 {
                out.push(ms.clamp(1, 250));
            }
        }
    }
}

fn parse_side(raw: &str) -> Option<crate::audio::dsp::StereoSide> {
    use crate::audio::dsp::StereoSide;
    match raw.trim().to_ascii_lowercase().as_str() {
        "l" | "left" => Some(StereoSide::Left),
        "r" | "right" => Some(StereoSide::Right),
        _ => None,
    }
}

fn run_live_engine_probe(exclusive: bool, ultra_low: bool, opts: &ProbeOptions) {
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
    if !opts.inject_stalls_ms.is_empty() {
        println!(
            "  Fault injection: {:?} stalls={:?} ms",
            opts.inject_side, opts.inject_stalls_ms
        );
    }

    // Schedule injected stalls at 3.0s (tick 6), 8.0s (tick 16), 13.0s (tick 26), ...
    let stall_schedule: Vec<(usize, u32)> = opts
        .inject_stalls_ms
        .iter()
        .enumerate()
        .map(|(idx, &ms)| (6 + idx * 10, ms))
        .collect();
    let min_ticks = stall_schedule
        .last()
        .map(|(tick, _)| tick + 10)
        .unwrap_or(16)
        .max(16);
    let total_ticks = opts
        .duration_secs
        .map(|s| (s as usize * 2).max(4))
        .unwrap_or(min_ticks);

    let engine = StereoEngine::new(&cfg);
    engine.set_running(true);
    for tick in 1..=total_ticks {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(&(_, ms)) = stall_schedule.iter().find(|&&(t, _)| t == tick) {
            println!(
                ">>> [{:>4.1}s] Injecting +{} ms stall on {:?}",
                tick as f32 * 0.5,
                ms,
                opts.inject_side
            );
            engine.inject_channel_stall(opts.inject_side, ms);
        }
        let snap = engine.snapshot();
        let diff_ms = snap.left.buffer_ms - snap.right.buffer_ms;
        println!(
            "[{:>4.1}s] Cap={:?}({}Hz) | L={:?} buf={:5.2}ms(tgt {:.1}) drift={:+6.1}ppm und={} rec={} sn={} | R={:?} buf={:5.2}ms(tgt {:.1}) drift={:+6.1}ppm und={} rec={} sn={} | d={:+.2}ms",
            tick as f32 * 0.5,
            snap.capture_state,
            snap.capture_sr,
            snap.left.state,
            snap.left.buffer_ms,
            snap.left.target_ms,
            snap.left.drift_ppm,
            snap.left.underruns,
            snap.left.recoveries,
            snap.left.phase_snaps,
            snap.right.state,
            snap.right.buffer_ms,
            snap.right.target_ms,
            snap.right.drift_ppm,
            snap.right.underruns,
            snap.right.recoveries,
            snap.right.phase_snaps,
            diff_ms,
        );
    }
    let snap = engine.snapshot();
    let l_base_ms = engine.params.left_excl_baseline_sec.load() * 1000.0;
    let r_base_ms = engine.params.right_excl_baseline_sec.load() * 1000.0;
    println!(
        "\nFinal: Memory Locked={} ({} KB) | L_excl={} L_low_lat={} L_sr={} L_rec={} L_snaps={} L_base={:.2}ms | R_excl={} R_low_lat={} R_sr={} R_rec={} R_snaps={} R_base={:.2}ms | cap_err='{}' L_err='{}' R_err='{}'",
        snap.all_memory_locked,
        snap.total_locked_bytes / 1024,
        snap.left.exclusive_mode,
        snap.left.low_latency_mode,
        snap.left.sample_rate,
        snap.left.recoveries,
        snap.left.phase_snaps,
        l_base_ms,
        snap.right.exclusive_mode,
        snap.right.low_latency_mode,
        snap.right.sample_rate,
        snap.right.recoveries,
        snap.right.phase_snaps,
        r_base_ms,
        snap.capture_error,
        snap.left.last_error,
        snap.right.last_error
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::dsp::StereoSide;

    #[test]
    fn parse_probe_options_supports_stall_side_and_duration_forms() {
        let args: Vec<String> = [
            "true-stereo",
            "--probe-engine",
            "--exclusive",
            "--inject-stall",
            "10",
            "--inject-stall=25,500",
            "--inject-side",
            "left",
            "--duration=15",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let opts = parse_probe_options(&args);
        assert_eq!(opts.inject_stalls_ms, vec![10, 25, 250]);
        assert_eq!(opts.inject_side, StereoSide::Left);
        assert_eq!(opts.duration_secs, Some(15));
    }

    #[test]
    fn parse_probe_options_defaults_cleanly() {
        let args: Vec<String> = ["true-stereo", "--probe-engine", "--inject-stall"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let opts = parse_probe_options(&args);
        assert_eq!(opts.inject_stalls_ms, vec![10]);
        assert_eq!(opts.inject_side, StereoSide::Right);
        assert_eq!(opts.duration_secs, None);
    }
}
