//! `tracing` to a size-bounded log file, plus a panic hook and a crash filter that log.
//!
//! Each process mode writes its own file (`background.log`, `settings.log`) so two processes never
//! rotate the same file. When a file would exceed [`MAX_BYTES`] it is renamed to `*.old.log`
//! (replacing the previous one), so each mode uses at most `2 * MAX_BYTES` of disk.
//!
//! A rotation that fails (the old file is open in an editor, say) does not stop logging: the
//! current file keeps growing and the rotation is tried again every [`RETRY_DIVISOR`]th of the
//! limit, until the file reaches [`HARD_CAP_FACTOR`] times the limit and is emptied instead.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::filter::LevelFilter;

pub const MAX_BYTES: u64 = 1024 * 1024;
/// After a failed rotation the next attempt is made once the file grew by `max / RETRY_DIVISOR`.
const RETRY_DIVISOR: u64 = 4;
/// A file that could not be rotated is emptied when it reaches `max * HARD_CAP_FACTOR`.
const HARD_CAP_FACTOR: u64 = 4;

/// A file writer that rotates once it reaches a size limit.
#[derive(Debug)]
pub struct RollingFile {
    path: PathBuf,
    /// `None` only while the file could not be opened; every write tries again.
    file: Option<File>,
    len: u64,
    max: u64,
    /// The length at which the next rotation is attempted: `max`, or further out after a
    /// rotation failed.
    rotate_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reopen {
    /// Keep what is in the file and continue at its end.
    Append,
    /// Start again with an empty file.
    Empty,
}

impl RollingFile {
    pub fn open(path: PathBuf, max: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut this = Self {
            path,
            file: None,
            len: 0,
            max,
            rotate_at: max,
        };
        this.reopen(Reopen::Append)?;
        Ok(this)
    }

    fn old_path(path: &Path) -> PathBuf {
        path.with_extension("old.log")
    }

    fn reopen(&mut self, how: Reopen) -> io::Result<()> {
        self.file = None;
        let mut options = OpenOptions::new();
        match how {
            Reopen::Append => options.create(true).append(true),
            Reopen::Empty => options.create(true).write(true).truncate(true),
        };
        let file = options.open(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    /// Moves the current file to `*.old.log` and starts a new one. If the move is refused the
    /// current file stays in use, up to the hard cap. An error means only that the current
    /// file could not be opened again; the next write retries.
    fn rotate(&mut self) -> io::Result<()> {
        self.file = None; // close before renaming
        let how = match fs::rename(&self.path, Self::old_path(&self.path)) {
            Ok(()) => Reopen::Append,
            Err(_) if self.len >= self.max.saturating_mul(HARD_CAP_FACTOR) => Reopen::Empty,
            Err(_) => {
                self.rotate_at = self.len.saturating_add((self.max / RETRY_DIVISOR).max(1));
                return self.reopen(Reopen::Append);
            }
        };
        self.rotate_at = self.max;
        self.reopen(how)
    }
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.file.is_none() {
            self.reopen(Reopen::Append)?;
        }
        if self.len > 0 && self.len.saturating_add(incoming) > self.rotate_at {
            self.rotate()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file closed"))?;
        let n = file.write(buf)?;
        self.len = self
            .len
            .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), Write::flush)
    }
}

/// Installs the global subscriber writing to `<dir>/<name>.log` and the panic hook.
/// `RC_LOG=debug` (or `trace`) raises the level; the default is `info`.
pub fn init(dir: &Path, name: &str) -> anyhow::Result<()> {
    let writer = RollingFile::open(dir.join(format!("{name}.log")), MAX_BYTES)?;
    let level = match std::env::var("RC_LOG").as_deref() {
        Ok("trace") => LevelFilter::TRACE,
        Ok("debug") => LevelFilter::DEBUG,
        Ok("warn") => LevelFilter::WARN,
        _ => LevelFilter::INFO,
    };
    tracing_subscriber::fmt()
        .with_writer(Mutex::new(writer))
        .with_ansi(false)
        .with_max_level(level)
        .with_thread_names(true)
        .try_init()
        .map_err(|e| anyhow::anyhow!("installing tracing subscriber: {e}"))?;
    install_panic_hook();
    crate::crash::install(dir);
    Ok(())
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(%location, %backtrace, "panic: {payload}");
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_at_the_limit_and_keeps_one_old_file() {
        let dir = std::env::temp_dir().join(format!("rc-app-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("t.log");
        let mut w = RollingFile::open(path.clone(), 100).unwrap();
        for _ in 0..25 {
            w.write_all(b"0123456789").unwrap();
        }
        w.flush().unwrap();
        let cur = fs::metadata(&path).unwrap().len();
        let old = fs::metadata(dir.join("t.old.log")).unwrap().len();
        assert!(cur <= 100 && old <= 100, "cur={cur} old={old}");
        assert_eq!(cur + old, 150); // 250 written, the first 100 rotated away twice
        drop(w);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_rotation_keeps_logging_and_is_retried() {
        let dir = std::env::temp_dir().join(format!("rc-app-log-stuck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("t.log");
        // A non-empty folder where the old file belongs makes the rename fail.
        let blocker = dir.join("t.old.log");
        fs::create_dir_all(&blocker).unwrap();
        fs::write(blocker.join("in-the-way"), b"x").unwrap();

        let mut w = RollingFile::open(path.clone(), 100).unwrap();
        for _ in 0..15 {
            w.write_all(b"0123456789").unwrap();
        }
        w.flush().unwrap();
        // Nothing was lost and the file is past its limit, because it could not be rotated.
        assert_eq!(fs::metadata(&path).unwrap().len(), 150);

        // Still refused at the hard cap: the file is emptied instead of growing for ever.
        for _ in 0..40 {
            w.write_all(b"0123456789").unwrap();
        }
        w.flush().unwrap();
        let capped = fs::metadata(&path).unwrap().len();
        assert!(capped <= 100 * HARD_CAP_FACTOR, "capped={capped}");
        assert!(capped < 550, "the file was never emptied");

        // Once the obstacle is gone the next attempt rotates normally.
        fs::remove_dir_all(&blocker).unwrap();
        for _ in 0..40 {
            w.write_all(b"0123456789").unwrap();
        }
        w.flush().unwrap();
        assert!(blocker.is_file(), "rotation did not resume");
        assert!(fs::metadata(&path).unwrap().len() <= 100);
        drop(w);
        fs::remove_dir_all(&dir).unwrap();
    }
}
