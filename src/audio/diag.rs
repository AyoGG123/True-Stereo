use std::fs::{self, File, OpenOptions};
use std::io::Write;
#[cfg(not(test))]
use std::io::BufWriter;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(test))]
use std::sync::OnceLock;
#[cfg(not(test))]
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(not(test))]
const MAX_LOG_BYTES: u64 = 512 * 1024;

static FILE_OP_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
#[cfg(not(test))]
static DROPPED_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Zero-allocation, `Copy` event payloads emitted safely from real-time audio threads.
/// All timestamping and string formatting run strictly on the background writer thread.
#[derive(Debug, Clone, Copy)]
pub enum RtDiagEvent {
    CaptureOriginSnapped {
        delta_ms_x100: i32,
        discont: bool,
        batch_frames: u32,
        max_pkt_frames: u32,
    },
    CaptureInterrupted {
        reason: &'static str,
    },
    ExclusiveBaselineLocked {
        side: u8,
        base_ms_x100: i32,
        buf_ms_x100: i32,
        sr: u32,
    },
    ExclusiveBaselineLow {
        side: u8,
        base_ms_x100: i32,
        buf_ms_x100: i32,
        retry: u8,
        escalated: bool,
    },
    ExclusivePeerLagRetry {
        side: u8,
        base_ms_x100: i32,
        retry: u8,
    },
    ExclusiveDiscontinuity {
        side: u8,
        reason: &'static str,
        played_ms: u64,
        prev_ms: u64,
        sub_ms: u64,
        q_ms_x100: i32,
        base_ms_x100: i32,
        pre_dma: bool,
    },
    ExclusiveTimeout {
        side: u8,
        synced: bool,
    },
    SharedEndpointFrozen {
        side: u8,
    },
    WatchdogSlip {
        side: u8,
        during_syncing: bool,
        actual_sr: u32,
        expected_sr: u32,
    },
    SyncRingCleared {
        side: u8,
        avail_ring: u32,
        overruns: u64,
    },
    Underrun {
        side: u8,
        count: u64,
        avail_ring: u32,
        target_ms_x10: u32,
        headroom_ms_x10: u32,
    },
    AdaptiveHeadroomChanged {
        new_ms_x10: u32,
        increased: bool,
    },
    ModeDowngrade {
        side: u8,
        tier: u8,
        severe: bool,
        dma_storm: bool,
    },
}

#[cfg(not(test))]
enum LogItem {
    Rt(RtDiagEvent),
    Text(&'static str, String),
}

pub fn log_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "TrueStereo", "TrueStereo")
        .and_then(|dirs| dirs.config_dir().parent().map(|p| p.join("logs")))
}

pub fn log_file_path() -> Option<PathBuf> {
    log_dir().map(|d| d.join("events.log"))
}

#[cfg(not(test))]
pub fn dropped_count() -> u64 {
    DROPPED_EVENTS.load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn dropped_count() -> u64 {
    0
}

#[cfg(not(test))]
fn side_label(side: u8) -> &'static str {
    if side == 0 {
        "Left"
    } else {
        "Right"
    }
}

#[cfg(not(test))]
fn format_rt_event(ev: RtDiagEvent) -> (&'static str, String) {
    match ev {
        RtDiagEvent::CaptureOriginSnapped {
            delta_ms_x100,
            discont,
            batch_frames,
            max_pkt_frames,
        } => (
            "CAPTURE",
            format!(
                "capture_origin snapped {:+.2} ms (discont={discont}, batch={batch_frames}f, max_pkt={max_pkt_frames}f)",
                (delta_ms_x100 as f64) * 0.01
            ),
        ),
        RtDiagEvent::CaptureInterrupted { reason } => (
            "CAPTURE",
            format!("Capture stream interrupted: {reason}; auto-recovering"),
        ),
        RtDiagEvent::ExclusiveBaselineLocked {
            side,
            base_ms_x100,
            buf_ms_x100,
            sr,
        } => (
            "CLOCK",
            format!(
                "{} Exclusive baseline locked: {:.2} ms (buf={:.2} ms, sr={sr} Hz)",
                side_label(side),
                (base_ms_x100 as f64) * 0.01,
                (buf_ms_x100 as f64) * 0.01
            ),
        ),
        RtDiagEvent::ExclusiveBaselineLow {
            side,
            base_ms_x100,
            buf_ms_x100,
            retry,
            escalated,
        } => (
            "CLOCK",
            if escalated {
                format!(
                    "{} Exclusive baseline stayed too low ({:.2} ms / {:.2} ms); escalating health fault",
                    side_label(side),
                    (base_ms_x100 as f64) * 0.01,
                    (buf_ms_x100 as f64) * 0.01
                )
            } else {
                format!(
                    "{} Exclusive baseline too low ({:.2} ms / {:.2} ms); rebuilding cleanly (retry {retry}/3)",
                    side_label(side),
                    (base_ms_x100 as f64) * 0.01,
                    (buf_ms_x100 as f64) * 0.01
                )
            },
        ),
        RtDiagEvent::ExclusivePeerLagRetry {
            side,
            base_ms_x100,
            retry,
        } => (
            "CLOCK",
            format!(
                "{} Exclusive baseline ({:.2} ms) lagged 1 period behind identical peer; rebuilding cleanly (retry {retry}/3)",
                side_label(side),
                (base_ms_x100 as f64) * 0.01
            ),
        ),
        RtDiagEvent::ExclusiveDiscontinuity {
            side,
            reason,
            played_ms,
            prev_ms,
            sub_ms,
            q_ms_x100,
            base_ms_x100,
            pre_dma,
        } => (
            "CLOCK",
            format!(
                "{} HardwareDiscontinuity: {reason} | played={:.3}s prev={:.3}s sub={:.3}s q={:.2}ms base={:.2}ms pre_dma={pre_dma}",
                side_label(side),
                (played_ms as f64) * 0.001,
                (prev_ms as f64) * 0.001,
                (sub_ms as f64) * 0.001,
                (q_ms_x100 as f64) * 0.01,
                (base_ms_x100 as f64) * 0.01
            ),
        ),
        RtDiagEvent::ExclusiveTimeout { side, synced } => (
            "RENDER",
            if synced {
                format!(
                    "{} Exclusive event timed out during streaming (80 ms hitch); rebuilding stream cleanly",
                    side_label(side)
                )
            } else {
                format!(
                    "{} Exclusive event timed out before stream synced; rebuilding",
                    side_label(side)
                )
            },
        ),
        RtDiagEvent::SharedEndpointFrozen { side } => (
            "RENDER",
            format!(
                "{} Shared endpoint stalled (timeout with 0 writable frames); auto-recovering",
                side_label(side)
            ),
        ),
        RtDiagEvent::WatchdogSlip {
            side,
            during_syncing,
            actual_sr,
            expected_sr,
        } => (
            "WATCHDOG",
            format!(
                "{} Exclusive hardware cadence slipped{} ({actual_sr} Hz vs expected {expected_sr} Hz); auto-recovering",
                side_label(side),
                if during_syncing { " during Syncing" } else { "" }
            ),
        ),
        RtDiagEvent::SyncRingCleared {
            side,
            avail_ring,
            overruns,
        } => (
            "SYNC",
            format!(
                "{} cleared stale ring (avail_ring={avail_ring}f, overruns={overruns})",
                side_label(side)
            ),
        ),
        RtDiagEvent::Underrun {
            side,
            count,
            avail_ring,
            target_ms_x10,
            headroom_ms_x10,
        } => (
            "UNDERRUN",
            format!(
                "{} underrun #{count} (avail_ring={avail_ring}f, target={:.1}ms, headroom=+{:.1}ms)",
                side_label(side),
                (target_ms_x10 as f64) * 0.1,
                (headroom_ms_x10 as f64) * 0.1
            ),
        ),
        RtDiagEvent::AdaptiveHeadroomChanged {
            new_ms_x10,
            increased,
        } => (
            "SYNC",
            format!(
                "Adaptive headroom {} to +{:.1} ms",
                if increased { "increased" } else { "decayed" },
                (new_ms_x10 as f64) * 0.1
            ),
        ),
        RtDiagEvent::ModeDowngrade {
            side,
            tier,
            severe,
            dma_storm,
        } => (
            "MODE",
            format!(
                "{} OutputModeTier downgraded to tier={tier} (severe={severe}, dma_storm={dma_storm})",
                side_label(side)
            ),
        ),
    }
}

/// Howard Hinnant's civil-from-days algorithm: converts days since 1970-01-01 to `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

pub fn format_event_line(unix_ms: u128, uptime_secs: u64, category: &str, message: &str) -> String {
    let total_secs = (unix_ms / 1000) as i64;
    let millis = (unix_ms % 1000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u64;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;

    let up_h = uptime_secs / 3600;
    let up_m = (uptime_secs % 3600) / 60;
    let up_s = uptime_secs % 60;

    format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}.{millis:03}Z (+{up_h:02}:{up_m:02}:{up_s:02}) [{category}] {message}"
    )
}

fn rotate_or_truncate(path: &Path) -> std::io::Result<File> {
    let mut backup_os = path.as_os_str().to_os_string();
    backup_os.push(".1");
    let backup = PathBuf::from(backup_os);
    let _ = fs::remove_file(&backup);
    if fs::rename(path, &backup).is_ok() {
        OpenOptions::new().create(true).append(true).open(path)
    } else {
        // If backup `.1` is locked by another process, truncate active log to enforce strict size cap.
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
    }
}

pub fn append_line_with_rotation(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    let _guard = FILE_OP_LOCK.lock();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = if fs::metadata(path).map(|m| m.len()).unwrap_or(0) >= max_bytes {
        rotate_or_truncate(path)?
    } else {
        OpenOptions::new().create(true).append(true).open(path)?
    };
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(not(test))]
fn start_instant() -> &'static Instant {
    static START_INSTANT: OnceLock<Instant> = OnceLock::new();
    START_INSTANT.get_or_init(Instant::now)
}

#[cfg(not(test))]
fn open_batched_writer(path: &Path) -> Option<(BufWriter<File>, u64)> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    Some((BufWriter::with_capacity(16 * 1024, file), len))
}

#[cfg(not(test))]
fn event_sender() -> Option<&'static crossbeam_channel::Sender<LogItem>> {
    static SENDER: OnceLock<Option<crossbeam_channel::Sender<LogItem>>> = OnceLock::new();
    SENDER
        .get_or_init(|| {
            let _ = start_instant();
            let path = log_file_path()?;
            let (tx, rx) = crossbeam_channel::bounded::<LogItem>(1024);
            std::thread::Builder::new()
                .name("true-stereo-diag".into())
                .spawn(move || {
                    let mut writer_state = open_batched_writer(&path);
                    while let Ok(first) = rx.recv() {
                        let start = start_instant();
                        let _guard = FILE_OP_LOCK.lock();
                        if writer_state.is_none() {
                            writer_state = open_batched_writer(&path);
                        }
                        let mut item_opt = Some(first);
                        while let Some(item) = item_opt {
                            let unix_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis())
                                .unwrap_or(0);
                            let uptime_secs = start.elapsed().as_secs();
                            let (cat, msg) = match item {
                                LogItem::Rt(ev) => format_rt_event(ev),
                                LogItem::Text(cat, msg) => (cat, msg),
                            };
                            let line = format_event_line(unix_ms, uptime_secs, cat, &msg);
                            let line_bytes = (line.len() + 1) as u64;

                            if let Some((ref mut bw, ref mut cur_len)) = writer_state {
                                if *cur_len >= MAX_LOG_BYTES {
                                    let _ = bw.flush();
                                    writer_state = None;
                                    if let Ok(new_file) = rotate_or_truncate(&path) {
                                        writer_state =
                                            Some((BufWriter::with_capacity(16 * 1024, new_file), 0));
                                    }
                                }
                            }
                            if let Some((ref mut bw, ref mut cur_len)) = writer_state {
                                if bw.write_all(line.as_bytes()).is_ok()
                                    && bw.write_all(b"\n").is_ok()
                                {
                                    *cur_len = cur_len.saturating_add(line_bytes);
                                }
                            }
                            item_opt = rx.try_recv().ok();
                        }
                        if let Some((ref mut bw, _)) = writer_state {
                            let _ = bw.flush();
                        }
                    }
                })
                .ok()?;
            Some(tx)
        })
        .as_ref()
}

/// Eagerly initialize the diagnostic logger thread before starting real-time audio workers.
#[cfg(not(test))]
pub fn init() {
    let _ = event_sender();
}

#[cfg(test)]
pub fn init() {}

/// Non-blocking, zero-allocation log emitter safe for MMCSS `AVRT_PRIORITY_CRITICAL` audio threads.
#[cfg(not(test))]
pub fn log_rt_event(ev: RtDiagEvent) {
    let Some(tx) = event_sender() else {
        return;
    };
    if tx.try_send(LogItem::Rt(ev)).is_err() {
        DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub fn log_rt_event(_ev: RtDiagEvent) {}

/// Non-RT diagnostic event logger (for startup, shutdown, power, and UI events).
#[cfg(not(test))]
pub fn log_event(category: &'static str, message: impl AsRef<str>) {
    let Some(tx) = event_sender() else {
        return;
    };
    if tx
        .try_send(LogItem::Text(category, message.as_ref().to_owned()))
        .is_err()
    {
        DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub fn log_event(_category: &'static str, _message: impl AsRef<str>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_event_line_produces_utc_and_uptime() {
        assert_eq!(
            format_event_line(0, 0, "APP", "boot"),
            "1970-01-01 00:00:00.000Z (+00:00:00) [APP] boot"
        );
        // 2024-02-29 12:34:56.789Z (leap day): days = 19782
        let leap_ms = (19_782_u128 * 86_400 + 12 * 3600 + 34 * 60 + 56) * 1000 + 789;
        assert_eq!(
            format_event_line(leap_ms, 3723, "SYNC", "test"),
            "2024-02-29 12:34:56.789Z (+01:02:03) [SYNC] test"
        );
        // 2026-12-25 00:00:00.001Z: days = 20812
        let xmas_ms = (20_812_u128 * 86_400) * 1000 + 1;
        assert_eq!(
            format_event_line(xmas_ms, 86_405, "CAPTURE", "ok"),
            "2026-12-25 00:00:00.001Z (+24:00:05) [CAPTURE] ok"
        );
    }

    #[test]
    fn append_line_with_rotation_rolls_over_at_limit() {
        let unique = format!(
            "true_stereo_diag_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(unique);
        let log_path = dir.join("events.log");
        let backup_path = dir.join("events.log.1");

        let line1 = "a".repeat(80);
        let line2 = "b".repeat(80);
        let line3 = "c".repeat(80);
        let line4 = "d".repeat(80);

        append_line_with_rotation(&log_path, &line1, 128).expect("write line1");
        append_line_with_rotation(&log_path, &line2, 128).expect("write line2");
        assert!(!backup_path.exists());

        // File is now 162 bytes (>= 128), so line3 rotates events.log -> events.log.1
        append_line_with_rotation(&log_path, &line3, 128).expect("write line3");
        assert!(backup_path.exists());
        let b1 = fs::read_to_string(&backup_path).expect("read backup 1");
        assert!(b1.contains(&line1) && b1.contains(&line2));
        let cur1 = fs::read_to_string(&log_path).expect("read cur 1");
        assert_eq!(cur1.trim(), line3);

        // Write line4 (now cur is 162 bytes), then line5 must overwrite existing events.log.1 cleanly
        let line5 = "e".repeat(80);
        append_line_with_rotation(&log_path, &line4, 128).expect("write line4");
        append_line_with_rotation(&log_path, &line5, 128).expect("write line5");
        let b2 = fs::read_to_string(&backup_path).expect("read backup 2");
        assert!(b2.contains(&line3) && b2.contains(&line4));
        let cur2 = fs::read_to_string(&log_path).expect("read cur 2");
        assert_eq!(cur2.trim(), line5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_line_with_rotation_is_thread_safe_and_no_malformed_lines() {
        use std::sync::Arc;
        use std::thread;

        let unique = format!(
            "true_stereo_diag_mt_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = Arc::new(std::env::temp_dir().join(unique));
        let log_path = Arc::new(dir.join("events.log"));
        let mut handles = Vec::new();
        for tid in 0..4 {
            let p = Arc::clone(&log_path);
            handles.push(thread::spawn(move || {
                for i in 0..25 {
                    let msg = format!("T{tid:02}_I{i:02}_PAYLOAD_XXXXXXXXXXXX");
                    append_line_with_rotation(&p, &msg, 1024).expect("mt append");
                }
            }));
        }
        for h in handles {
            h.join().expect("diag mt thread");
        }
        for path in [log_path.as_path(), &dir.join("events.log.1")] {
            if let Ok(content) = fs::read_to_string(path) {
                for line in content.lines() {
                    assert_eq!(
                        line.len(),
                        "T00_I00_PAYLOAD_XXXXXXXXXXXX".len(),
                        "Malformed interleaved line detected: {line:?}"
                    );
                }
            }
        }
        let _ = fs::remove_dir_all(dir.as_ref());
    }
}
