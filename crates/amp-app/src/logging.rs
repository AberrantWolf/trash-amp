//! Bounded rolling file logger for desktop and iOS hosts.
//!
//! Retention policy (belt-and-suspenders):
//! - **Time limit:** log files older than 7 days are pruned on startup and rotation.
//! - **Per-file limit:** active log rotates once it exceeds 2 MiB (or on UTC day rollover).
//! - **Total size limit:** total size across all `trash-amp-*.log` files is capped at 20 MiB,
//!   evicting the oldest files first.
//!
//! Never call logging macros inside real-time audio render callbacks.

use anyhow::Result;
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const MAX_LOG_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 20 * 1024 * 1024;

const FILE_PREFIX: &str = "trash-amp-";
const FILE_SUFFIX: &str = ".log";

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub max_age: Duration,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_age: MAX_LOG_AGE,
            max_file_bytes: MAX_FILE_BYTES,
            max_total_bytes: MAX_TOTAL_BYTES,
        }
    }
}

/// Initialize the global rolling file logger under `dir`.
///
/// Safe to call more than once (subsequent calls are no-ops).
pub fn init(dir: &Path) -> Result<()> {
    let app_level = env_level().unwrap_or(LevelFilter::Info);
    let mirror_stderr = cfg!(debug_assertions)
        || std::env::var("TRASH_AMP_LOG_STDERR")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let writer = RollingWriter::open(dir.to_path_buf(), Policy::default(), SystemTime::now())?;
    let logger = AppLogger {
        app_level,
        mirror_stderr,
        writer: Mutex::new(writer),
    };
    let max_level = app_level.max(LevelFilter::Warn);
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(max_level);
    }
    Ok(())
}

fn env_level() -> Option<LevelFilter> {
    let raw = std::env::var("TRASH_AMP_LOG").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

fn is_app_target(target: &str) -> bool {
    target.starts_with("amp_") || target.starts_with("trash_amp")
}

struct AppLogger {
    app_level: LevelFilter,
    mirror_stderr: bool,
    writer: Mutex<RollingWriter>,
}

impl AppLogger {
    fn allows(&self, target: &str, level: Level) -> bool {
        let limit = if is_app_target(target) {
            self.app_level
        } else if self.app_level == LevelFilter::Trace {
            LevelFilter::Trace
        } else {
            LevelFilter::Warn.min(self.app_level)
        };
        level <= limit
    }
}

impl Log for AppLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.allows(metadata.target(), metadata.level())
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let now = SystemTime::now();
        let line = format!(
            "{} [{:5}] {}: {}\n",
            format_timestamp_utc(now),
            record.level(),
            record.target(),
            record.args()
        );
        if self.mirror_stderr {
            let _ = io::stderr().write_all(line.as_bytes());
        }
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_line(&line, now);
        }
    }

    fn flush(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.flush();
        }
    }
}

struct RollingWriter {
    dir: PathBuf,
    policy: Policy,
    day: u64,
    active_path: PathBuf,
    file: File,
    bytes: u64,
}

impl RollingWriter {
    fn open(dir: PathBuf, policy: Policy, now: SystemTime) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        let day = unix_day(now);
        let active_path = daily_path(&dir, day);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)?;
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let writer = Self {
            dir,
            policy,
            day,
            active_path,
            file,
            bytes,
        };
        writer.prune(now, 0);
        Ok(writer)
    }

    fn write_line(&mut self, line: &str, now: SystemTime) -> io::Result<()> {
        let day = unix_day(now);
        if day != self.day {
            self.switch_day(day, now, line.len() as u64)?;
        } else if self.bytes > 0 && self.bytes + line.len() as u64 > self.policy.max_file_bytes {
            self.rotate_same_day(now, line.len() as u64)?;
        }
        self.file.write_all(line.as_bytes())?;
        self.bytes += line.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }

    fn switch_day(&mut self, new_day: u64, now: SystemTime, incoming_bytes: u64) -> io::Result<()> {
        let _ = self.file.flush();
        let next_path = daily_path(&self.dir, new_day);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&next_path)?;
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.day = new_day;
        self.active_path = next_path;
        self.file = file;
        self.bytes = bytes;
        self.prune(now, incoming_bytes);
        Ok(())
    }

    fn rotate_same_day(&mut self, now: SystemTime, incoming_bytes: u64) -> io::Result<()> {
        let _ = self.file.flush();
        let archived = next_rotated_path(&self.dir, self.day);
        // Rename the filled active log out of the way and start a fresh daily file.
        // If renaming fails, keep appending to the existing file rather than truncating it.
        if self.active_path.exists() && fs::rename(&self.active_path, &archived).is_err() {
            self.prune(now, incoming_bytes);
            return Ok(());
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.active_path)?;
        self.file = file;
        self.bytes = 0;
        self.prune(now, incoming_bytes);
        Ok(())
    }

    fn prune(&self, now: SystemTime, incoming_bytes: u64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
        let mut active_len = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with(FILE_PREFIX) || !name.ends_with(FILE_SUFFIX) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            if path != self.active_path
                && now.duration_since(modified).unwrap_or_default() > self.policy.max_age
            {
                let _ = fs::remove_file(&path);
                continue;
            }
            let len = meta.len();
            if path == self.active_path {
                active_len = len;
            } else {
                files.push((path, modified, len));
            }
        }

        // Reserve room for the active file to grow up to `max_file_bytes` so total
        // disk usage stays within `max_total_bytes` between rotations as well.
        let active_budget = active_len
            .saturating_add(incoming_bytes)
            .max(self.policy.max_file_bytes.min(self.policy.max_total_bytes));
        let mut total: u64 = files
            .iter()
            .map(|(_, _, len)| *len)
            .sum::<u64>()
            .saturating_add(active_budget);
        if total <= self.policy.max_total_bytes {
            return;
        }
        // Evict oldest rotated files first; never delete the active file.
        files.sort_by_key(|(path, modified, _)| (*modified, path.clone()));
        for (path, _, len) in files {
            if total <= self.policy.max_total_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

fn unix_day(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
}

fn daily_path(dir: &Path, day: u64) -> PathBuf {
    let (year, month, dom) = civil_from_days(day as i64);
    dir.join(format!(
        "{FILE_PREFIX}{year:04}-{month:02}-{dom:02}{FILE_SUFFIX}"
    ))
}

fn next_rotated_path(dir: &Path, day: u64) -> PathBuf {
    let (year, month, dom) = civil_from_days(day as i64);
    let stem = format!("{FILE_PREFIX}{year:04}-{month:02}-{dom:02}");
    for index in 1u32.. {
        let candidate = dir.join(format!("{stem}.{index}{FILE_SUFFIX}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("rotated index space exhausted")
}

fn format_timestamp_utc(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> UTC Y-M-D).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(days: u64, secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(days * 86_400 + secs)
    }

    #[test]
    fn formats_utc_timestamps_and_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_513), (2026, 3, 1));
        assert_eq!(
            format_timestamp_utc(UNIX_EPOCH + Duration::from_millis(1_700_000_000_123)),
            "2023-11-14T22:13:20.123Z"
        );
    }

    #[test]
    fn rotates_on_size_and_enforces_total_budget() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy {
            max_age: MAX_LOG_AGE,
            max_file_bytes: 64,
            max_total_bytes: 160,
        };
        let now = ts(20_500, 100);
        let mut writer = RollingWriter::open(dir.path().to_path_buf(), policy, now).unwrap();
        for i in 0..10 {
            writer
                .write_line(
                    &format!("2026-02-16T00:01:40.000Z [INFO ] amp_audio: event {i:02}\n"),
                    now,
                )
                .unwrap();
        }
        writer.flush().unwrap();

        let files: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert!(files.len() >= 2, "expected rotation to create archived log");
        let total: u64 = files.iter().map(|e| e.metadata().unwrap().len()).sum();
        assert!(
            total <= policy.max_total_bytes,
            "total log bytes {total} exceeded budget {}",
            policy.max_total_bytes
        );
    }

    #[test]
    fn prunes_files_older_than_max_age_and_keeps_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let old_log = dir.path().join("trash-amp-2020-01-01.log");
        fs::write(&old_log, "stale\n").unwrap();
        let unrelated = dir.path().join("notes.txt");
        fs::write(&unrelated, "keep me\n").unwrap();

        // Advance `now` far beyond the file's real mtime so `old_log` exceeds `max_age`.
        let future = SystemTime::now() + Duration::from_secs(10 * 86_400);
        let _writer =
            RollingWriter::open(dir.path().to_path_buf(), Policy::default(), future).unwrap();

        assert!(!old_log.exists(), "expired log should be pruned");
        assert!(unrelated.exists(), "non-log file must not be touched");
    }

    #[test]
    fn filters_third_party_noise_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let writer = RollingWriter::open(
            dir.path().to_path_buf(),
            Policy::default(),
            SystemTime::now(),
        )
        .unwrap();
        let logger = AppLogger {
            app_level: LevelFilter::Info,
            mirror_stderr: false,
            writer: Mutex::new(writer),
        };
        assert!(logger.allows("amp_collector::playback", Level::Info));
        assert!(logger.allows("amp_audio::worker", Level::Info));
        assert!(!logger.allows("amp_audio::worker", Level::Debug));
        assert!(!logger.allows("hyper_util::client", Level::Info));
        assert!(logger.allows("hyper_util::client", Level::Warn));
    }
}
