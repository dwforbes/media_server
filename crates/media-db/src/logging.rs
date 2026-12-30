//! Where the services' log goes: printed, for the system's own journal to
//! keep, or appended to a file on one that keeps no output of background
//! programs (Windows).

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use tracing_subscriber::EnvFilter;

/// A log this big at startup is put aside as "<name>.old" first.
const ROTATE_AT: u64 = 5 * 1024 * 1024;

pub fn init(file: Option<&Path>) -> Result<()> {
    let log = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()));
    let Some(path) = file else {
        log.init();
        return Ok(());
    };
    if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_AT) {
        let _ = std::fs::rename(path, path.with_extension("old"));
    }
    log.with_ansi(false).with_writer(Mutex::new(append(path)?)).init();
    Ok(())
}

pub fn append(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}
