use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::OnceLock;
#[cfg(not(test))]
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(not(test))]
const MAX_LOG_BYTES: u64 = 512 * 1024;

pub fn log_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "TrueStereo", "TrueStereo")
        .and_then(|dirs| dirs.config_dir().parent().map(|p| p.join("logs")))
}

pub fn log_file_path() -> Option<PathBuf> {
    log_dir().map(|d| d.join("events.log"))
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

pub fn append_line_with_rotation(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= max_bytes {
            let mut backup_os = path.as_os_str().to_os_string();
            backup_os.push(".1");
            let backup = PathBuf::from(backup_os);
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(path, &backup);
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(not(test))]
fn event_sender() -> Option<&'static crossbeam_channel::Sender<String>> {
    static SENDER: OnceLock<Option<crossbeam_channel::Sender<String>>> = OnceLock::new();
    SENDER
        .get_or_init(|| {
            let path = log_file_path()?;
            let (tx, rx) = crossbeam_channel::bounded::<String>(256);
            std::thread::Builder::new()
                .name("true-stereo-diag".into())
                .spawn(move || {
                    while let Ok(line) = rx.recv() {
                        let _ = append_line_with_rotation(&path, &line, MAX_LOG_BYTES);
                    }
                })
                .ok()?;
            Some(tx)
        })
        .as_ref()
}

#[cfg(not(test))]
pub fn log_event(category: &str, message: impl AsRef<str>) {
    static START_INSTANT: OnceLock<Instant> = OnceLock::new();
    let start = START_INSTANT.get_or_init(Instant::now);
    let Some(tx) = event_sender() else {
        return;
    };
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let uptime_secs = start.elapsed().as_secs();
    let line = format_event_line(unix_ms, uptime_secs, category, message.as_ref());
    let _ = tx.try_send(line);
}

#[cfg(test)]
pub fn log_event(_category: &str, _message: impl AsRef<str>) {}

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
}
