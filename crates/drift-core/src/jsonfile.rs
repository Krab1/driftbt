//! Shared bits of the JSON file stores: BOM-tolerant reads, crash-safe writes, and never writing over a file that
//! couldn't be read.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;
use serde::Serialize;

/// One JSON file of the user's.
pub struct JsonFile {
    path: PathBuf,
    /// The file is there but couldn't be read, so what the owner holds are stand-in values: saving them would
    /// replace the user's real data.
    // ponytail: locked for over a second = this run works with empty data and saves nothing; the next start reads it.
    unreadable: AtomicBool,
}

impl JsonFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), unreadable: Default::default() }
    }

    /// `None` when there is nothing usable: no file, one that can't be read, or one `parse` refuses (which is then
    /// kept aside as `.json.bad`).
    pub fn load<T>(&self, parse: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
        // A file that is there but can't be read this instant (a virus scanner or the installer has it) is not "no
        // file yet": look again before giving up.
        let mut read = std::fs::read(&self.path);
        for _ in 0..10 {
            if !read.as_ref().is_err_and(|e| e.kind() != ErrorKind::NotFound) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            read = std::fs::read(&self.path);
        }
        self.unreadable.store(read.as_ref().is_err_and(|e| e.kind() != ErrorKind::NotFound), Ordering::Relaxed);
        let parsed = parse(strip_bom(&read.ok()?));
        // Keep a file that makes no sense for inspection; if it can't be moved aside, leave it alone.
        if parsed.is_none() && std::fs::rename(&self.path, self.path.with_extension("json.bad")).is_err() {
            self.unreadable.store(true, Ordering::Relaxed);
        }
        parsed
    }

    /// `load` for a plain serde type.
    pub fn load_json<T: DeserializeOwned>(&self) -> Option<T> {
        self.load(|b| serde_json::from_slice(b).ok())
    }

    pub fn readable(&self) -> bool {
        !self.unreadable.load(Ordering::Relaxed)
    }

    /// Refused while the file is one that couldn't be read.
    pub fn save(&self, value: &impl Serialize) -> std::io::Result<()> {
        if !self.readable() {
            return Err(std::io::Error::other(format!("{} couldn't be read when Drift started, so it is left as it is", self.path.display())));
        }
        write_atomic(&self.path, &serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?)
    }
}

/// Notepad and PowerShell 5 save UTF-8 with a BOM; serde_json rejects it.
pub fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// Write to a temp file, then rename, so a crash never leaves a half-written file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}
