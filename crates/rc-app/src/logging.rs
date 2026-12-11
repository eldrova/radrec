//! `tracing` to a size-bounded log file, plus a panic hook and a crash filter that log.
//!
//! Each process mode writes its own file (`background.log`, `settings.log`) so two processes never
//! rotate the same file. When a file would exceed [`MAX_BYTES`] it is renamed to `*.old.log`
//! (replacing the previous one), so each mode uses at most `2 * MAX_BYTES` of disk.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::filter::LevelFilter;

pub const MAX_BYTES: u64 = 1024 * 1024;

/// A file writer that rotates once it reaches a size limit.
#[derive(Debug)]
pub struct RollingFile {
    path: PathBuf,
    file: Option<File>,
    len: u64,
    max: u64,
}

impl RollingFile {
    pub fn open(path: PathBuf, max: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path,
            file: Some(file),
            len,
            max,
        })
    }

    fn old_path(path: &Path) -> PathBuf {
        path.with_extension("old.log")
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None; // close before renaming
        fs::rename(&self.path, Self::old_path(&self.path))?;
        self.file = Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .truncate(false)
                .open(&self.path)?,
        );
        self.len = 0;
        Ok(())
    }
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.len > 0 && self.len.saturating_add(incoming) > self.max {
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
    crate::crash::install();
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
}
