use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Frozen daemon log filename under `<data_dir>` (see `docs/design/EPOCH1.md` & `ssh_contract`).
pub const DAEMON_LOG_FILENAME: &str = tmate_protocol::ssh_contract::LOG_FILENAME;
/// Maximum size in bytes of `<data_dir>/tmated.log` before rotating to `tmated.log.1`.
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Number of rotated backup files retained (`tmated.log.1` .. `tmated.log.3`).
pub const MAX_LOG_BACKUPS: usize = 3;

struct RotatingState {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    file: Option<File>,
    current_bytes: u64,
    at_line_boundary: bool,
}

impl RotatingState {
    fn new(path: PathBuf, max_bytes: u64, max_backups: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut state = Self {
            path,
            max_bytes: max_bytes.max(1),
            max_backups,
            file: None,
            current_bytes: 0,
            at_line_boundary: true,
        };
        state.open_or_rotate_if_needed(0)?;
        Ok(state)
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        let mut os = self.path.as_os_str().to_os_string();
        os.push(format!(".{index}"));
        PathBuf::from(os)
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        if self.max_backups == 0 {
            let _ = std::fs::remove_file(&self.path);
        } else {
            let oldest = self.backup_path(self.max_backups);
            let _ = std::fs::remove_file(&oldest);
            for i in (1..self.max_backups).rev() {
                let src = self.backup_path(i);
                let dst = self.backup_path(i + 1);
                if src.exists() {
                    let _ = std::fs::rename(&src, &dst);
                }
            }
            if self.path.exists() {
                let _ = std::fs::rename(&self.path, self.backup_path(1));
            }
        }
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.file = Some(f);
        self.current_bytes = 0;
        self.at_line_boundary = true;
        Ok(())
    }

    fn open_or_rotate_if_needed(&mut self, incoming: u64) -> io::Result<()> {
        if self.file.is_none() {
            let existing_len = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
            if existing_len >= self.max_bytes {
                return self.rotate();
            }
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.file = Some(f);
            self.current_bytes = existing_len;
            self.at_line_boundary = true;
        }
        if self.at_line_boundary
            && self.current_bytes > 0
            && (self.current_bytes >= self.max_bytes
                || self.current_bytes.saturating_add(incoming) > self.max_bytes)
        {
            self.rotate()?;
        }
        Ok(())
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.open_or_rotate_if_needed(buf.len() as u64)?;
        let Some(ref mut f) = self.file else {
            return Ok(buf.len());
        };
        let n = f.write(buf)?;
        self.current_bytes = self.current_bytes.saturating_add(n as u64);
        if n > 0 {
            self.at_line_boundary = buf[n - 1] == b'\n';
        }
        Ok(n)
    }

    fn flush_file(&mut self) -> io::Result<()> {
        if let Some(ref mut f) = self.file {
            f.flush()?;
        }
        Ok(())
    }
}

/// Thread-safe size-rotating file writer for `tracing_subscriber`.
#[derive(Clone)]
pub struct RotatingFileWriter {
    state: Arc<Mutex<RotatingState>>,
    tee_stderr: bool,
}

impl RotatingFileWriter {
    pub fn new(
        path: PathBuf,
        max_bytes: u64,
        max_backups: usize,
        tee_stderr: bool,
    ) -> io::Result<Self> {
        Ok(Self {
            state: Arc::new(Mutex::new(RotatingState::new(
                path,
                max_bytes,
                max_backups,
            )?)),
            tee_stderr,
        })
    }
}

pub struct RotatingGuard {
    state: Arc<Mutex<RotatingState>>,
    tee_stderr: bool,
}

impl Write for RotatingGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.tee_stderr {
            let _ = io::stderr().write_all(buf);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.write_bytes(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.tee_stderr {
            let _ = io::stderr().flush();
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.flush_file()
    }
}

impl<'a> MakeWriter<'a> for RotatingFileWriter {
    type Writer = RotatingGuard;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingGuard {
            state: Arc::clone(&self.state),
            tee_stderr: self.tee_stderr,
        }
    }
}

/// Return the canonical daemon log path (`<data_dir>/tmated.log`).
pub fn daemon_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DAEMON_LOG_FILENAME)
}

/// Open `<data_dir>/tmated.log` in append mode for detached child `stdout` / `stderr`.
/// Never falls back to `Stdio::null()` so early startup/panic diagnostics are preserved.
pub fn open_daemon_log_stdio(data_dir: &Path) -> (Stdio, Stdio) {
    let _ = std::fs::create_dir_all(data_dir);
    let path = daemon_log_path(data_dir);
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path)
        && let Ok(dup) = file.try_clone()
    {
        return (Stdio::from(file), Stdio::from(dup));
    }
    (Stdio::inherit(), Stdio::inherit())
}

/// Initialize rotating file logging to `<data_dir>/tmated.log` (5 MiB × 3 backups) and install
/// a panic hook that appends panic details to the same log file.
///
/// When `stderr` is an interactive terminal (foreground debugging), log lines are also teed to
/// `stderr`; when detached or already redirected (e.g. SSH bootstrap `>> tmated.log 2>&1`),
/// `tracing` writes strictly to the rotating file writer so lines are never duplicated.
pub fn init_daemon_logging(data_dir: &Path) -> PathBuf {
    let log_path = daemon_log_path(data_dir);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let tee_stderr = io::stderr().is_terminal();

    match RotatingFileWriter::new(
        log_path.clone(),
        MAX_LOG_FILE_BYTES,
        MAX_LOG_BACKUPS,
        tee_stderr,
    ) {
        Ok(writer) => {
            let panic_writer = writer.clone();
            let prev_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let ts = chrono::Utc::now().to_rfc3339();
                let line = format!("{ts} ERROR tmated panic: {info}\n");
                let mut guard = panic_writer.make_writer();
                let _ = guard.write_all(line.as_bytes());
                let _ = guard.flush();
                prev_hook(info);
            }));

            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(writer)
                .try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .try_init();
        }
    }

    log_path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_file_writer_rotates_and_caps_backup_count() {
        let dir = std::env::temp_dir().join(format!(
            "tmate-log-rotate-{}",
            std::process::id()
                ^ std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let log_path = dir.join(DAEMON_LOG_FILENAME);

        let writer = RotatingFileWriter::new(log_path.clone(), 64, 3, false).unwrap();
        for i in 0..20 {
            let mut g = writer.make_writer();
            let line = format!("line-{i:02}-0123456789abcdef0123456789\n");
            g.write_all(line.as_bytes()).unwrap();
            g.flush().unwrap();
        }

        assert!(log_path.is_file(), "active tmated.log must exist");
        assert!(
            dir.join("tmated.log.1").is_file(),
            "first rotated backup must exist"
        );
        assert!(
            dir.join("tmated.log.2").is_file(),
            "second rotated backup must exist"
        );
        assert!(
            dir.join("tmated.log.3").is_file(),
            "third rotated backup must exist"
        );
        assert!(
            !dir.join("tmated.log.4").exists(),
            "backups beyond MAX_LOG_BACKUPS must not be retained"
        );
        let active_len = std::fs::metadata(&log_path).unwrap().len();
        assert!(
            active_len <= 64,
            "active log file must remain bounded by max_bytes (got {active_len})"
        );
        let active_text = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            active_text.contains("line-19"),
            "latest written line must be in active tmated.log"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
