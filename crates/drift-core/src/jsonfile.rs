//! Shared bits of the JSON file stores: BOM-tolerant reads, crash-safe writes, and never writing over a file that
//! couldn't be read.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::private_file;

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

    fn read(&self) -> std::io::Result<Vec<u8>> {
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
        if read.is_ok() {
            close_to_others(&self.path);
        }
        read
    }

    /// `None` when there is nothing usable: no file, one that can't be read, or one `parse` refuses (which is then
    /// kept aside as `.json.bad`).
    pub fn load<T>(&self, parse: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
        let parsed = parse(strip_bom(&self.read().ok()?));
        // Keep a file that makes no sense for inspection; if it can't be moved aside, leave it alone.
        if parsed.is_none() && std::fs::rename(&self.path, self.path.with_extension("json.bad")).is_err() {
            self.unreadable.store(true, Ordering::Relaxed);
        }
        parsed
    }

    /// For a file that must not be done without: `None` only when there is none. One that can't be read is an error, and so
    /// is one `parse` refuses (`InvalidData`), which stays where it is so that the next start doesn't take it for missing.
    pub fn load_or_refuse<T>(&self, parse: impl FnOnce(&[u8]) -> Option<T>) -> std::io::Result<Option<T>> {
        let bytes = match self.read() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            r => r?,
        };
        let parsed = parse(strip_bom(&bytes));
        self.unreadable.store(parsed.is_none(), Ordering::Relaxed);
        parsed.map(Some).ok_or_else(|| ErrorKind::InvalidData.into())
    }

    /// `load` for a plain serde type.
    pub fn load_json<T: DeserializeOwned>(&self) -> Option<T> {
        self.load(|b| serde_json::from_slice(b).ok())
    }

    pub fn path(&self) -> &Path {
        &self.path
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

#[cfg(test)]
thread_local! {
    /// How often this thread flushed a file to the disk.
    pub(crate) static SYNCS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Has the disk itself write the file down. Renaming a file into place before that can leave an empty one after a power cut.
pub(crate) fn sync(f: &std::fs::File) -> std::io::Result<()> {
    #[cfg(test)]
    SYNCS.set(SYNCS.get() + 1);
    f.sync_all()
}

/// For a file that an older Drift wrote: from now on only this account may read it. Says so when that isn't possible.
pub fn close_to_others(path: &Path) {
    if let Err(e) = private_file::restrict(path) {
        eprintln!("other accounts on this computer may be able to read {}: {e}", path.display());
    }
}

/// Write to a temp file, then rename, so a crash never leaves a half-written file. Only this account may read it.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = private_file::create(&tmp)?;
    f.write_all(bytes)?;
    sync(&f)?;
    drop(f);
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_file::tests::{is_private, open_folder};

    /// The proxy password, the keys and the access token are in such files, some of them written by an older Drift.
    #[test]
    fn other_accounts_can_not_read_the_files() {
        let dir = open_folder("json");
        let (new, old) = (dir.join("new.json"), dir.join("old.json"));
        write_atomic(&new, b"{}").unwrap();
        assert!(is_private(&new));
        write_atomic(&new, b"{ }").unwrap();
        assert!(is_private(&new), "also once replaced");
        std::fs::write(&old, "{}").unwrap();
        assert!(JsonFile::new(&old).load_json::<serde_json::Value>().is_some());
        assert!(is_private(&old), "closed when it is next read");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The rename is refused here (a folder has the name), so the flush that was counted came before it.
    #[test]
    fn a_file_is_flushed_before_it_replaces_the_old_one() {
        let dir = std::env::temp_dir().join(format!("drift-json-sync-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("x.json/taken")).unwrap();
        let before = SYNCS.get();
        assert!(write_atomic(&dir.join("x.json"), b"{}").is_err());
        assert_eq!(SYNCS.get(), before + 1);
        std::fs::remove_dir_all(dir).ok();
    }
}
