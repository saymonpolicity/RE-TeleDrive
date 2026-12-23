//! Rotating diagnostic log writer and panic hook for desktop launches.
//!
//! Writes unbuffered timestamped lines to
//! `%LOCALAPPDATA%\RE-TeleDrive Native\logs\re-teledrive.log`, rotating to
//! `re-teledrive.prev.log` once the active file exceeds [`MAX_BYTES`].
//! Never log credentials, window titles, user file names, or raw Telegram errors.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Active log file name inside the log directory.
pub const LOG_FILE_NAME: &str = "re-teledrive.log";

/// Previous rotated log file name inside the log directory.
pub const PREV_LOG_FILE_NAME: &str = "re-teledrive.prev.log";

/// Rotate the active log file once it reaches 4 MiB.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

const MAX_PANIC_DETAIL_CHARS: usize = 240;

struct RotatingFile {
    path: PathBuf,
    prev_path: PathBuf,
    file: Option<File>,
    len: u64,
    max_bytes: u64,
}

impl RotatingFile {
    fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let prev_path = path
            .parent()
            .map(|p| p.join(PREV_LOG_FILE_NAME))
            .unwrap_or_else(|| PathBuf::from(PREV_LOG_FILE_NAME));
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let len = file.metadata().map_or(0, |meta| meta.len());
        Ok(Self {
            path: path.to_path_buf(),
            prev_path,
            file: Some(file),
            len,
            max_bytes,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut old) = self.file.take() {
            let _ = old.flush();
            drop(old);
        }
        let _ = fs::remove_file(&self.prev_path);
        let _ = fs::rename(&self.path, &self.prev_path);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.file = Some(file);
        self.len = 0;
        Ok(())
    }

    fn write_entry(&mut self, level: &str, target: &str, fields: &str) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let mut line = String::with_capacity(fields.len() + 64);
        let _ = write!(line, "{now_ms} {level} {target} ");
        for ch in fields.chars() {
            if matches!(ch, '\r' | '\n') {
                line.push(' ');
            } else if ch.is_control() {
                line.push('?');
            } else {
                line.push(ch);
            }
        }
        line.push('\n');

        let bytes = line.as_bytes();
        if self.len > 0 && self.len.saturating_add(bytes.len() as u64) > self.max_bytes {
            let _ = self.rotate();
        }
        if self.file.is_none()
            && let Ok(file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
        {
            self.len = file.metadata().map_or(0, |meta| meta.len());
            self.file = Some(file);
        }
        if let Some(file) = self.file.as_mut()
            && file.write_all(bytes).is_ok()
        {
            let _ = file.flush();
            self.len = self.len.saturating_add(bytes.len() as u64);
        }
    }
}

struct LoggerState {
    path: PathBuf,
    writer: Mutex<RotatingFile>,
}

static LOGGER: OnceLock<LoggerState> = OnceLock::new();

/// Default diagnostic log path outside `<profile>` under `%LOCALAPPDATA%`.
pub fn default_log_path() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    if !root.is_absolute() {
        return None;
    }
    Some(
        root.join("RE-TeleDrive Native")
            .join("logs")
            .join(LOG_FILE_NAME),
    )
}

/// Path to the currently active diagnostic log file, if initialized.
pub fn log_path() -> Option<PathBuf> {
    LOGGER.get().map(|state| state.path.clone())
}

/// Initialize the rotating diagnostic logger, install the core facade sink,
/// and chain a crash-safe panic hook.
///
/// Repeated calls are no-ops and return `Ok(())`.
pub fn init(path: &Path) -> io::Result<()> {
    if LOGGER.get().is_some() {
        return Ok(());
    }
    let writer = RotatingFile::open(path, MAX_BYTES)?;
    let state = LoggerState {
        path: path.to_path_buf(),
        writer: Mutex::new(writer),
    };
    if LOGGER.set(state).is_err() {
        return Ok(());
    }
    let _ = re_teledrive::diag::install(Arc::new(|level, target, fields| {
        write_line(level, target, fields);
    }));
    install_panic_hook();
    Ok(())
}

/// Write a single structured line if the logger has been initialized.
pub fn write_line(level: &str, target: &str, fields: &str) {
    let Some(state) = LOGGER.get() else {
        return;
    };
    if let Ok(mut guard) = state.writer.lock() {
        guard.write_entry(level, target, fields);
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_panic(info);
        previous(info);
    }));
}

fn log_panic(info: &PanicHookInfo<'_>) {
    let Some(state) = LOGGER.get() else {
        return;
    };
    let current_thread = std::thread::current();
    let thread_name = current_thread.name().unwrap_or("unnamed");
    let mut fields = String::with_capacity(256);
    let _ = write!(fields, "event=panic thread={thread_name}");
    if let Some(loc) = info.location() {
        let file = loc
            .file()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("unknown");
        let _ = write!(fields, " location={file}:{}", loc.line());
    }
    let raw = if let Some(s) = info.payload().downcast_ref::<&str>() {
        *s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "non-string-payload"
    };
    let detail = sanitize_detail(raw);
    let _ = write!(fields, " detail=\"{detail}\"");
    if let Ok(mut guard) = state.writer.try_lock() {
        guard.write_entry("ERROR", "panic", &fields);
    }
}

/// Strip control characters, newlines, and Windows drive paths from a panic
/// payload, truncating to an ASCII-safe bounded preview.
pub(crate) fn sanitize_detail(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_PANIC_DETAIL_CHARS));
    let mut count = 0usize;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && count < MAX_PANIC_DETAIL_CHARS {
        // Redact Windows absolute paths like `C:\Users\...`.
        if i + 2 < bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
        {
            out.push_str("<path>");
            count = count.saturating_add(6);
            i += 3;
            while i < bytes.len()
                && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']')
            {
                i += 1;
            }
            continue;
        }
        let ch = raw[i..].chars().next().unwrap_or('?');
        let width = ch.len_utf8();
        i += width;
        if ch.is_control() || matches!(ch, '\r' | '\n' | '"') {
            out.push(' ');
        } else if ch.is_ascii() {
            out.push(ch);
        } else {
            out.push('?');
        }
        count = count.saturating_add(1);
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_file_rolls_over_when_size_exceeded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(LOG_FILE_NAME);
        let prev = dir.path().join(PREV_LOG_FILE_NAME);
        let mut rf = RotatingFile::open(&path, 120).expect("open rotating file");
        rf.write_entry("INFO", "test", "event=first payload=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        rf.write_entry("INFO", "test", "event=second payload=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert!(prev.exists(), "expected rotated prev log file");
        let active_text = fs::read_to_string(&path).expect("read active");
        let prev_text = fs::read_to_string(&prev).expect("read prev");
        assert!(prev_text.contains("event=first"));
        assert!(active_text.contains("event=second"));
    }

    #[test]
    fn sanitize_detail_strips_paths_controls_and_truncates() {
        let raw = "failed at C:\\Users\\Secret\\file.dat\nline2\t\"quoted\"";
        let clean = sanitize_detail(raw);
        assert!(clean.contains("<path>"));
        assert!(!clean.contains("Secret"));
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\t'));
        assert!(!clean.contains('"'));

        let long = "x".repeat(500);
        assert!(sanitize_detail(&long).len() <= MAX_PANIC_DETAIL_CHARS);
    }
}
