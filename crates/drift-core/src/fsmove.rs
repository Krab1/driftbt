//! Moving a torrent's files to another folder: same-drive moves are renames, cross-drive moves copy then delete,
//! and a failure part-way puts everything back so the torrent is never left split across two places. Originals of copied
//! files are only deleted after the caller has noted that the move is done, so `settle` can always tell which side counts.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct MoveFailed {
    pub error: io::Error,
    /// Everything is back in the old folder. If not, `settle(.., false)` finishes that later.
    pub restored: bool,
}

/// Whose files count when a move is brought to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The move was not committed: everything goes back.
    Old,
    /// It was, and nothing has used the files since.
    New,
    /// It was, and the torrent runs in the new folder: only originals that couldn't be deleted are left to do.
    InUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    Done,
    /// Every file is where it counts, but an original that was copied can't be deleted now.
    SpareLeft,
}

/// A file to move, relative to the torrent's folder, and its length before the move.
pub type Item = (PathBuf, u64);

/// Those of `rels` that are in `from`. A file the torrent hasn't created yet (unselected, not downloaded) isn't there to
/// move; with the drive or share of `from` away nobody can tell, and that is an error.
pub fn present(from: &Path, rels: &[PathBuf]) -> io::Result<Vec<Item>> {
    let mut found = Vec::new();
    for r in rels {
        match std::fs::metadata(from.join(r)) {
            Ok(m) => found.push((r.clone(), m.len())),
            Err(e) if e.kind() == io::ErrorKind::NotFound && reachable(from) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

/// An error if any of `files` is in `folder` but can't be read now (another program has it locked). Checking the torrent then
/// would count its pieces as missing.
pub fn check_readable(folder: &Path, files: &[Item]) -> io::Result<()> {
    for (r, _) in files {
        match File::open(folder.join(r)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io::Error::new(e.kind(), format!("{} can't be read: {e}", r.display()))),
            _ => {}
        }
    }
    Ok(())
}

/// An error if any of `rels` is already in `to`: a move never overwrites.
pub fn check_free(to: &Path, rels: &[PathBuf]) -> io::Result<()> {
    rels.iter().try_for_each(|r| not_there(to, r))
}

fn not_there(to: &Path, rel: &Path) -> io::Result<()> {
    if to.join(rel).try_exists()? {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} already exists in the destination folder", rel.display())));
    }
    Ok(())
}

/// Moves each file (see `present`) from `from/<rel>` to `to/<rel>`. Refuses to overwrite anything. `commit` is called when every
/// file is whole in `to` and before any original that had to be copied is deleted; if it fails, so does the move.
/// On error nothing has moved (files already moved are moved back).
pub fn move_files(from: &Path, to: &Path, files: &[Item], commit: impl FnOnce() -> io::Result<()>) -> Result<Settled, MoveFailed> {
    let mut started: Vec<Item> = Vec::new();
    let result = files.iter().try_for_each(|(r, _)| not_there(to, r)).and_then(|()| {
        for (r, len) in files {
            // Asked again: a long copy leaves time for something else to appear there, and that must not be undone below.
            not_there(to, r)?;
            started.push((r.clone(), *len));
            bring(&from.join(r), &to.join(r))?;
        }
        commit()
    });
    if let Err(error) = result {
        let undone = settle(from, to, &started, Side::Old, false);
        if let Err(e) = &undone {
            eprintln!("couldn't put all files back after a failed move: {e}");
        }
        return Err(MoveFailed { error, restored: undone.is_ok() });
    }
    // The move is done: at worst an original that was copied is left behind.
    Ok(settle(from, to, files, Side::New, false).unwrap_or(Settled::SpareLeft))
}

/// Ends a move that stopped part way, on the side that counts. Doing it again does no harm. It renames (or, between drives,
/// copies) and deletes; a file that is whole on both sides is only read when a move is undone or the torrent has been running since, to tell a copy from
/// somebody else's file (if it can't be read, both stay). With `quick` no file is read or copied: what needs that is an
/// error, or a spare that is left, for a later call. An error means a file is still on the wrong side, or on neither while the
/// drive of one is away; the others are done. A file that is on neither although both drives are there is gone for good, and
/// not an error. A copy that can't be deleted while undoing is only logged.
pub fn settle(from: &Path, to: &Path, files: &[Item], side: Side, quick: bool) -> io::Result<Settled> {
    let len = |p: &Path| std::fs::metadata(p).ok().map(|m| m.len());
    let later = |p: &Path| Err(io::Error::new(io::ErrorKind::WouldBlock, format!("{} takes longer", p.display())));
    let one = |(r, original): &Item| -> io::Result<Settled> {
        let (src, dst) = (from.join(r), to.join(r));
        if side == Side::InUse {
            return Ok(tidy_original(&src, &dst, reachable(from), quick));
        }
        if side == Side::New {
            if !dst.try_exists()? {
                // It was there when the move was noted as done: a power cut has taken the rename back.
                // The original first: a copy of it that was cut short can have the full length already.
                if len(&src) == Some(*original) {
                    if quick {
                        return later(&src);
                    }
                    bring(&src, &dst)?;
                    if part(&dst).exists() {
                        delete_spare(&part(&dst));
                    }
                } else if len(&part(&dst)) == Some(*original) {
                    if !reachable(from) {
                        return Err(io::Error::new(io::ErrorKind::NotFound, format!("the drive of {} is away", src.display())));
                    }
                    // Originals only go once their copies are whole.
                    std::fs::rename(part(&dst), &dst)?;
                    flush_name(&dst)?;
                } else if !reachable(to) {
                    return Err(io::Error::new(io::ErrorKind::NotFound, format!("the drive of {} is away", dst.display())));
                }
            }
            let spare = len(&src).is_some() && len(&src) == len(&dst);
            return Ok(if spare && !delete_spare(&src) { Settled::SpareLeft } else { Settled::Done });
        }
        // An error is not "isn't there": that would put half a copy over the original.
        let empty_stand_in = if src.try_exists()? {
            if part(&dst).exists() {
                delete_spare(&part(&dst));
            }
            if len(&dst).is_none() {
                return Ok(Settled::Done);
            }
            if len(&src) == len(&dst) {
                // The same length is no proof: the move may not have got to this file, and this one was always here.
                // ponytail: read again on every retry while another file of the move is stuck; remember it if that is ever slow.
                if quick {
                    return later(&src);
                }
                match same_bytes(&src, &dst) {
                    Ok(true) => drop(delete_spare(&dst)),
                    Ok(false) => {}
                    // The old folder has its file, which is all the torrent needs: not worth keeping it away for.
                    Err(e) if src.try_exists()? => eprintln!("couldn't compare {} with {}, keeping both: {e}", src.display(), dst.display()),
                    Err(e) => return Err(e),
                }
                return Ok(Settled::Done);
            }
            if len(&dst) != Some(*original) {
                // Not ours: a copy only gets its real name when it is whole. Somebody put it there since.
                return Ok(Settled::Done);
            }
            // The whole file is in `to`, and something else has taken its old place.
            if len(&src) != Some(0) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("another file is at {}", src.display())));
            }
            true
        } else {
            false
        };
        if !empty_stand_in && !dst.try_exists()? {
            // Looked for once more after the drives are known to be there: one may have come back since the first look.
            if reachable(from) && reachable(to) && !src.try_exists()? && !dst.try_exists()? {
                // Really gone. Waiting for it would keep the torrent away for good; back in the list it can fetch it again.
                eprintln!("{} is in neither folder any more", r.display());
                return Ok(Settled::Done);
            }
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} is in neither folder", r.display())));
        }
        if let Some(p) = src.parent() {
            std::fs::create_dir_all(p)?;
        }
        if std::fs::rename(&dst, &src).is_ok() {
            return Ok(Settled::Done);
        }
        // Another drive: the original was deleted after its copy was noted as done, and a power cut took the note back.
        if quick {
            return later(&dst);
        }
        if empty_stand_in && len(&src) == Some(0) {
            std::fs::remove_file(&src)?;
        }
        bring(&dst, &src)?;
        delete_spare(&dst);
        Ok(Settled::Done)
    };
    let mut result = Ok(Settled::Done);
    for f in files {
        result = match (result, one(f)) {
            (Err(e), _) | (_, Err(e)) => Err(e),
            (Ok(Settled::Done), r) => r,
            (left, _) => left,
        };
    }
    let left = if side == Side::Old { to } else { from };
    for (r, _) in files {
        // Tidy up folders the move emptied, never the folder the torrent was saved in.
        let mut dir = left.join(r);
        while dir.pop() && dir != left && dir.starts_with(left) {
            if std::fs::remove_dir(&dir).is_err() {
                break;
            }
        }
    }
    result
}

/// Deletes the original `src` of a copy that has been in use at `dst` since. By now either can be another file, so it only goes
/// if they are still the same.
fn tidy_original(src: &Path, dst: &Path, drive_there: bool, quick: bool) -> Settled {
    let (old, new) = (std::fs::metadata(src).map(|m| m.len()), std::fs::metadata(dst).map(|m| m.len()));
    let Ok(old) = old else {
        return if drive_there && !src.exists() { Settled::Done } else { Settled::SpareLeft };
    };
    // The torrent can have come back to where the original was: then this is no original but its only file.
    if std::fs::canonicalize(src).is_ok_and(|a| std::fs::canonicalize(dst).is_ok_and(|b| a == b)) {
        return Settled::Done;
    }
    // Renaming it to its own name changes nothing, and is refused for as long as it can't be deleted either: there is no
    // point in reading it before that.
    if quick || std::fs::rename(src, src).is_err() {
        return Settled::SpareLeft;
    }
    match new.and_then(|new| Ok(old == new && same_bytes(src, dst)?)) {
        // A program that is running gets this far.
        Ok(true) if !delete_spare(src) => return Settled::SpareLeft,
        Ok(true) => {}
        Ok(false) => eprintln!("{} is not the same as {} any more, leaving it", src.display(), dst.display()),
        Err(e) => eprintln!("couldn't compare {} with {}, leaving it: {e}", src.display(), dst.display()),
    }
    Settled::Done
}

/// Whether the drive or share of `folder` is there. The folder itself may not be: a move makes it, and undoing one tidies it.
// ponytail: only drive letters and network shares. A disk mounted in a folder (Linux, or NTFS mount points) looks like an
// empty folder when it is away, so a file on it counts as gone; compare volume ids in the note if that matters.
fn reachable(folder: &Path) -> bool {
    folder.ancestors().any(|a| std::fs::metadata(a).is_ok())
}

fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    // A virus scanner can have one of them for a moment.
    let open = |p: &Path| {
        for wait in [100, 300] {
            if let Ok(f) = File::open(p) {
                return Ok(f);
            }
            std::thread::sleep(std::time::Duration::from_millis(wait));
        }
        File::open(p)
    };
    let (mut a, mut b) = (open(a)?, open(b)?);
    let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        match b.read_exact(&mut y[..n]) {
            Ok(()) if x[..n] == y[..n] => {}
            Err(e) if e.kind() != io::ErrorKind::UnexpectedEof => return Err(e),
            _ => return Ok(false),
        }
    }
}

/// The name a copy has until it is whole, so that half a copy is never taken for a file, nor somebody's file for a copy.
fn part(dst: &Path) -> PathBuf {
    let mut name = dst.as_os_str().to_owned();
    name.push(".drift-part");
    name.into()
}

/// Whether it is gone. A virus scanner often has a file that was just written, for a moment.
fn delete_spare(p: &Path) -> bool {
    for wait in [100, 300, 0] {
        match std::fs::remove_file(p) {
            Err(e) if wait == 0 => eprintln!("couldn't delete the spare copy {}: {e}", p.display()),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(wait)),
            Ok(()) => return true,
        }
    }
    false
}

/// Puts `src` at `dst`: a rename, or a copy that leaves the original where it is.
fn bring(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p)?;
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    // Different drive (or a rename the OS refused).
    let part = part(dst);
    if part.exists() {
        std::fs::remove_file(&part)?;
    }
    if copy_file(src, &part)? != std::fs::metadata(src)?.len() {
        return Err(io::Error::other("the copy came out a different size"));
    }
    flush(&part)?;
    for wait in [100, 300, 0] {
        match dst.try_exists()? {
            true => return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} already exists", dst.display()))),
            false => match std::fs::rename(&part, dst) {
                Err(e) if wait == 0 => return Err(e),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(wait)),
                Ok(()) => break,
            },
        }
    }
    flush_name(dst)
}

/// Gets the rename that made `p` onto the disk: the original may be deleted right after.
pub(crate) fn flush_name(p: &Path) -> io::Result<()> {
    // Windows writes the name down with the file, elsewhere it belongs to the folder.
    flush(if cfg!(windows) { p } else { p.parent().unwrap_or(p) })
}

/// Gets a finished copy onto the disk itself. Windows only does that for a file opened for writing, which a read-only one
/// (copies keep that) refuses.
fn flush(p: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let locked = {
        let perms = std::fs::metadata(p)?.permissions();
        perms.readonly().then_some(perms)
    };
    #[cfg(windows)]
    if let Some(perms) = &locked {
        let mut open = perms.clone();
        #[allow(clippy::permissions_set_readonly_false)] // Windows: only clears the read-only mark
        open.set_readonly(false);
        std::fs::set_permissions(p, open)?;
    }
    let sync = || File::options().read(true).write(cfg!(windows)).open(p).and_then(|f| crate::jsonfile::sync(&f));
    let mut result = sync();
    for wait in [100, 300] {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(wait));
        result = sync();
    }
    #[cfg(windows)]
    if let Some(perms) = locked {
        std::fs::set_permissions(p, perms)?;
    }
    result
}

/// A plain copy, except that a sparse file stays sparse. The engine only writes the parts of a skipped file that share a
/// download piece with a file you picked, so such a file is mostly empty space; Windows' own copy would write all of
/// that out as zeros and a 600 MB skipped file would take 600 MB.
fn copy_file(src: &Path, dst: &Path) -> io::Result<u64> {
    #[cfg(windows)]
    if let Some(len) = sparse::copy(src, dst)? {
        return Ok(len);
    }
    std::fs::copy(src, dst)
}

#[cfg(windows)]
pub(crate) mod sparse {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE};

    pub fn mark_sparse(f: &File) -> io::Result<()> {
        let mut returned = 0u32;
        // SAFETY: a valid open handle, no input or output buffers.
        let ok = unsafe { DeviceIoControl(f.as_raw_handle(), FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut()) };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// The (offset, length) pieces of `f` that hold data, from `start` on, at most 64 at a time.
    fn allocated(f: &File, start: u64, len: u64) -> io::Result<(Vec<(u64, u64)>, bool)> {
        let query = FILE_ALLOCATED_RANGE_BUFFER { FileOffset: start as i64, Length: (len - start) as i64 };
        let mut out = [FILE_ALLOCATED_RANGE_BUFFER { FileOffset: 0, Length: 0 }; 64];
        let mut returned = 0u32;
        // SAFETY: the buffers are the sizes passed; the handle is open.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                FSCTL_QUERY_ALLOCATED_RANGES,
                (&raw const query).cast(),
                size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as u32,
                out.as_mut_ptr().cast(),
                size_of_val(&out) as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let more = ok == 0;
        if more && io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA as i32) {
            return Err(io::Error::last_os_error());
        }
        let n = returned as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
        Ok((out[..n].iter().map(|r| (r.FileOffset as u64, r.Length as u64)).collect(), more))
    }

    /// `Ok(None)` when `src` isn't sparse and the caller should copy it normally.
    pub fn copy(src: &Path, dst: &Path) -> io::Result<Option<u64>> {
        let meta = fs::metadata(src)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE == 0 {
            return Ok(None);
        }
        let len = meta.len();
        let mut from = File::open(src)?;
        let mut to = OpenOptions::new().write(true).create_new(true).open(dst)?;
        let result = (|| {
            // exFAT, FAT32 and many network shares can't hold sparse files: the copy is then a normal one whose
            // holes read back as zeros, which is still correct.
            let _ = mark_sparse(&to);
            to.set_len(len)?;
            let (mut pos, mut buf) = (0u64, vec![0u8; 1 << 20]);
            while pos < len {
                let (ranges, more) = allocated(&from, pos, len)?;
                if ranges.is_empty() {
                    break;
                }
                for (off, n) in ranges {
                    let (mut at, end) = (off, (off + n).min(len));
                    while at < end {
                        let take = ((end - at) as usize).min(buf.len());
                        from.seek(SeekFrom::Start(at))?;
                        from.read_exact(&mut buf[..take])?;
                        // Zeros inside a data range stay holes in the copy too.
                        if buf[..take].iter().any(|&b| b != 0) {
                            to.seek(SeekFrom::Start(at))?;
                            to.write_all(&buf[..take])?;
                        }
                        at += take as u64;
                    }
                    pos = end;
                }
                if !more {
                    break;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            drop(to);
            let _ = fs::remove_file(dst);
            return Err(e);
        }
        Ok(Some(len))
    }

    /// Bytes a file really takes on disk (a sparse file takes less than its length).
    pub fn allocated_bytes(p: &Path) -> u64 {
        use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
        let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(p.as_os_str()).chain(Some(0)).collect();
        let mut hi = 0u32;
        // SAFETY: a NUL-terminated path.
        let lo = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut hi) };
        (u64::from(hi) << 32) | u64::from(lo)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("drift-mv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The root of a drive letter that nothing uses.
    #[cfg(windows)]
    pub(crate) fn absent_drive() -> PathBuf {
        ('E'..='Z').rev().map(|l| PathBuf::from(format!("{l}:\\"))).find(|p| std::fs::metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)).expect("a free drive letter")
    }

    fn put(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn files_move_with_their_folders_and_the_empty_source_folders_go() {
        let root = scratch("ok");
        let (from, to) = (root.join("from"), root.join("to"));
        put(&from.join("album/cd1/a.bin"), "a");
        put(&from.join("album/b.bin"), "b");
        let rels = [PathBuf::from("album/cd1/a.bin"), PathBuf::from("album/b.bin"), PathBuf::from("album/never-downloaded.bin")];
        move_files(&from, &to, &present(&from, &rels).unwrap(), || Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("album/cd1/a.bin")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(to.join("album/b.bin")).unwrap(), "b");
        assert!(!from.join("album").exists(), "emptied folders are removed");
        assert!(from.exists(), "the save folder itself stays");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn nothing_is_overwritten_and_nothing_moves_when_a_file_is_in_the_way() {
        let root = scratch("clash");
        let (from, to) = (root.join("from"), root.join("to"));
        put(&from.join("a.bin"), "new");
        put(&from.join("b.bin"), "new");
        put(&to.join("b.bin"), "mine");
        let e = move_files(&from, &to, &[("a.bin".into(), 3), ("b.bin".into(), 3)], || Ok(())).unwrap_err();
        assert_eq!(e.error.kind(), io::ErrorKind::AlreadyExists);
        assert!(from.join("a.bin").exists() && !to.join("a.bin").exists());
        assert_eq!(std::fs::read_to_string(to.join("b.bin")).unwrap(), "mine");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_failure_part_way_moves_the_first_files_back() {
        let root = scratch("undo");
        let (from, to) = (root.join("from"), root.join("to"));
        put(&from.join("a.bin"), "a");
        put(&from.join("sub/b.bin"), "b");
        // A file named "sub" in the destination makes the second move fail after the first has succeeded.
        put(&to.join("sub"), "i am a file, not a folder");
        let rels = [PathBuf::from("a.bin"), PathBuf::from("sub/b.bin")];
        assert!(move_files(&from, &to, &present(&from, &rels).unwrap(), || Ok(())).unwrap_err().restored);
        assert_eq!(std::fs::read_to_string(from.join("a.bin")).unwrap(), "a", "the first file is back");
        assert!(!to.join("a.bin").exists());
        std::fs::remove_dir_all(root).ok();
    }

    /// Undoing never deletes the only whole copy, nor a file that somebody else put in the new folder.
    #[test]
    fn undoing_a_move_only_deletes_what_the_move_made() {
        let root = scratch("whose");
        let (from, to) = (root.join("from"), root.join("to"));
        let files: Vec<Item> = ["emptied", "replaced", "foreign", "lookalike", "half", "copied"].iter().map(|n| (PathBuf::from(n), 5)).collect();
        for (name, old, new) in [("emptied", "", "whole"), ("replaced", "new", "whole"), ("foreign", "whole", "somebody's"), ("lookalike", "whole", "other"), ("half", "whole", ""), ("copied", "whole", "whole")] {
            put(&from.join(name), old);
            put(&if name == "half" { part(&to.join(name)) } else { to.join(name) }, new);
        }
        assert!(settle(&from, &to, &files, Side::Old, false).is_err(), "one can't be put back over another file");
        let read = |p: PathBuf| std::fs::read_to_string(p).ok();
        for (name, old, new) in [("emptied", "whole", None), ("replaced", "new", Some("whole")), ("foreign", "whole", Some("somebody's")), ("lookalike", "whole", Some("other")), ("half", "whole", None), ("copied", "whole", None)] {
            assert_eq!((read(from.join(name)).as_deref(), read(to.join(name)).as_deref()), (Some(old), new), "{name}");
        }
        assert!(!part(&to.join("half")).exists());
        std::fs::remove_dir_all(root).ok();
    }

    /// A power cut can take back a rename the move had already counted on. The bytes are there, under the old name.
    #[test]
    fn a_finished_move_whose_last_renames_were_lost_is_completed() {
        let root = scratch("lost-rename");
        let (from, to) = (root.join("from"), root.join("to"));
        let files: Vec<Item> = ["copied", "tidied", "renamed", "half", "gone"].iter().map(|n| (Path::new("sub").join(n), 5)).collect();
        let (old, new) = (from.join("sub"), to.join("sub"));
        put(&old.join("copied"), "whole");
        // A second copy that was cut short: it has the full length from the start when the file is sparse.
        put(&part(&new.join("copied")), "who\0\0");
        put(&part(&new.join("tidied")), "whole");
        put(&old.join("renamed"), "whole");
        put(&part(&new.join("half")), "ha");
        settle(&from, &to, &files, Side::New, false).unwrap();
        for name in ["copied", "tidied", "renamed"] {
            assert_eq!(std::fs::read_to_string(new.join(name)).ok().as_deref(), Some("whole"), "{name}");
            assert!(!part(&new.join(name)).exists(), "{name}");
        }
        assert!(!new.join("half").exists(), "half a copy never gets the name");
        assert!(!old.exists(), "one copy only");
        std::fs::remove_dir_all(root).ok();
    }

    /// Which of the two is ours can't be told when one can't be read. Both stay, and the torrent is not kept waiting for it.
    #[cfg(windows)]
    #[test]
    fn a_file_that_cannot_be_read_does_not_hold_up_undoing_a_move() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("unreadable");
        let (from, to) = (root.join("from"), root.join("to"));
        put(&from.join("a.bin"), "a");
        put(&to.join("a.bin"), "a");
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(to.join("a.bin")).unwrap();
        settle(&from, &to, &[("a.bin".into(), 1)], Side::Old, false).unwrap();
        drop(held);
        assert!(from.join("a.bin").exists() && to.join("a.bin").exists());
        std::fs::remove_dir_all(root).ok();
    }

    /// Between two drives a file can't be renamed back (here because it is held open): it is copied, but not while Drift starts.
    #[cfg(windows)]
    #[test]
    fn a_file_that_cannot_be_renamed_back_is_copied_back() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("copy-back");
        let (from, to) = (root.join("from"), root.join("to"));
        let files: [Item; 2] = [("sub/a.bin".into(), 5), ("emptied".into(), 5)];
        put(&to.join("sub/a.bin"), "whole");
        put(&to.join("emptied"), "whole");
        put(&from.join("emptied"), "");
        let hold = |p: &str| std::fs::OpenOptions::new().read(true).share_mode(1).open(to.join(p)).unwrap();
        let held = [hold("sub/a.bin"), hold("emptied")];
        assert_eq!(settle(&from, &to, &files, Side::Old, true).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert!(!from.join("sub/a.bin").exists());
        settle(&from, &to, &files, Side::Old, false).unwrap();
        let read = |p: &str| std::fs::read_to_string(from.join(p)).unwrap();
        assert_eq!((read("sub/a.bin"), read("emptied")), ("whole".into(), "whole".into()));
        drop(held);
        settle(&from, &to, &files, Side::Old, false).unwrap();
        assert!(!to.join("sub").exists() && !to.join("emptied").exists(), "one copy only");
        assert_eq!((read("sub/a.bin"), read("emptied")), ("whole".into(), "whole".into()));
        std::fs::remove_dir_all(root).ok();
    }

    /// Long after the move, a file at the old place only goes if it is still the original of the copy, and not in a hurry.
    #[test]
    fn an_original_left_behind_is_only_deleted_while_it_is_the_same_file() {
        let root = scratch("in-use");
        let (from, to) = (root.join("from"), root.join("to"));
        let files: Vec<Item> = ["same", "other", "longer", "alone", "gone"].iter().map(|n| (PathBuf::from(n), 5)).collect();
        for (name, old, new) in [("same", "whole", "whole"), ("other", "whole", "wh0le"), ("longer", "whole", "whole+")] {
            put(&from.join(name), old);
            put(&to.join(name), new);
        }
        put(&from.join("alone"), "whole");
        assert_eq!(settle(&from, &to, &files, Side::InUse, true).unwrap(), Settled::SpareLeft);
        assert!(from.join("same").exists(), "not read yet");
        assert_eq!(settle(&from, &to, &files, Side::InUse, false).unwrap(), Settled::Done);
        assert!(!from.join("same").exists() && to.join("same").exists());
        assert!(["other", "longer", "alone"].iter().all(|n| from.join(n).exists()));
        assert!(!to.join("alone").exists(), "a file deleted from the torrent's folder does not come back");
        assert_eq!(settle(&to.join("../to"), &to, &files, Side::InUse, false).unwrap(), Settled::Done);
        assert!(to.join("same").exists(), "it is the torrent's file itself");
        std::fs::remove_dir_all(root).ok();
    }

    /// A program that runs can be renamed and read, but not deleted.
    #[cfg(windows)]
    #[test]
    fn an_original_that_is_running_is_deleted_when_it_has_ended() {
        let root = scratch("running");
        let (from, to) = (root.join("from"), root.join("to"));
        for d in [&from, &to] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::copy(r"C:\Windows\System32\PING.EXE", d.join("game.exe")).unwrap();
        }
        let files: [Item; 1] = [("game.exe".into(), std::fs::metadata(to.join("game.exe")).unwrap().len())];
        let mut game = std::process::Command::new(from.join("game.exe")).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let running = settle(&from, &to, &files, Side::InUse, false);
        game.kill().unwrap();
        game.wait().unwrap();
        assert_eq!(running.unwrap(), Settled::SpareLeft);
        assert_eq!(settle(&from, &to, &files, Side::InUse, false).unwrap(), Settled::Done);
        assert!(!from.join("game.exe").exists() && to.join("game.exe").exists());
        std::fs::remove_dir_all(root).ok();
    }

    /// Both folders can be looked at (or could be made) and the file is in neither: it is gone, and waiting won't help.
    #[test]
    fn a_file_that_is_really_gone_does_not_hold_up_undoing_a_move() {
        let root = scratch("neither");
        let (from, to) = (root.join("from"), root.join("to"));
        let gone: Item = ("album/cd1/gone.bin".into(), 5);
        settle(&from, &to, std::slice::from_ref(&gone), Side::Old, false).expect("neither folder is there yet, but the drive is");
        put(&to.join("album/b.bin"), "b");
        settle(&from, &to, &[gone, ("album/b.bin".into(), 1)], Side::Old, false).unwrap();
        assert!(from.join("album/b.bin").exists(), "the others are still put back");
        std::fs::remove_dir_all(root).ok();
    }

    /// Files that can't be looked at are not files that were never made: such a move would "succeed" with nothing moved.
    #[cfg(windows)]
    #[test]
    fn with_the_source_drive_away_there_is_nothing_to_list() {
        assert!(present(&absent_drive().join("x"), &["a.bin".into()]).is_err());
        let root = scratch("listed");
        assert!(present(&root.join("not made yet"), &["a.bin".into()]).unwrap().is_empty());
        std::fs::remove_dir_all(root).ok();
    }

    /// With the drive of either folder away the file may well be on it, so whoever asked must keep asking.
    #[cfg(windows)]
    #[test]
    fn a_file_that_may_be_on_a_drive_that_is_away_is_waited_for() {
        let root = scratch("away");
        let away = absent_drive().join("x");
        let files: [Item; 2] = [("gone.bin".into(), 5), ("b.bin".into(), 1)];
        for (from, to) in [(&root, &away), (&away, &root)] {
            assert_eq!(settle(from, to, &files[..1], Side::Old, false).unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        put(&root.join("b.bin"), "b");
        assert!(settle(&root, &away, &files, Side::Old, false).is_err());
        assert!(root.join("b.bin").exists());
        std::fs::remove_dir_all(root).ok();
    }

    /// A copy is on the disk before it gets its real name. The rename here is refused, so what was flushed came before it.
    #[cfg(windows)]
    #[test]
    fn a_copy_is_flushed_before_it_gets_its_name() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("flush");
        let (src, dst) = (root.join("a.bin"), root.join("to/a.bin"));
        put(&src, "a");
        put(&dst, "in the way");
        // Read-only files are copied as read-only, which must not stop the flush.
        let mut p = std::fs::metadata(&src).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&src, p.clone()).unwrap();
        const FILE_SHARE_READ: u32 = 1;
        let _held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&src).unwrap();
        let before = crate::jsonfile::SYNCS.get();
        assert_eq!(bring(&src, &dst).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(crate::jsonfile::SYNCS.get(), before + 1);
        assert!(std::fs::metadata(part(&dst)).unwrap().permissions().readonly(), "the copy is read-only like the original");
    }

    /// The name is on the disk too before the original may go, not only the bytes.
    #[cfg(windows)]
    #[test]
    fn the_name_of_a_copy_is_flushed_as_well() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("flush-name");
        let (src, dst) = (root.join("a.bin"), root.join("to/a.bin"));
        put(&src, "a");
        let _held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&src).unwrap();
        let before = crate::jsonfile::SYNCS.get();
        bring(&src, &dst).unwrap();
        assert!(src.exists() && dst.exists(), "copied, not renamed");
        assert_eq!(crate::jsonfile::SYNCS.get(), before + 2);
        drop(_held);
        std::fs::remove_dir_all(root).ok();
    }

    /// `b.bin` can't be renamed (as when moving to another drive), so it is copied: the original stays until the commit, and
    /// goes only if that worked.
    #[cfg(windows)]
    #[test]
    fn originals_stay_until_the_commit_and_a_failed_commit_restores_everything() {
        use std::os::windows::fs::OpenOptionsExt;
        for ok in [false, true] {
            let root = scratch(if ok { "commit-ok" } else { "commit-fails" });
            let (from, to) = (root.join("from"), root.join("to"));
            put(&from.join("a.bin"), "a");
            put(&from.join("sub/b.bin"), "b");
            const FILE_SHARE_READ: u32 = 1;
            let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(from.join("sub/b.bin")).unwrap();
            let r = move_files(&from, &to, &[("a.bin".into(), 1), ("sub/b.bin".into(), 1)], || {
                assert!(from.join("sub/b.bin").exists() && to.join("sub/b.bin").exists() && to.join("a.bin").exists());
                drop(held);
                if ok { Ok(()) } else { Err(io::Error::other("no")) }
            });
            let (here, gone) = if ok { (&to, &from) } else { (&from, &to) };
            assert_eq!(r.is_ok(), ok);
            assert!(r.is_ok() || r.unwrap_err().restored);
            assert_eq!(std::fs::read_to_string(here.join("a.bin")).unwrap() + &std::fs::read_to_string(here.join("sub/b.bin")).unwrap(), "ab");
            assert!(!gone.join("a.bin").exists() && !gone.join("sub").exists());
            std::fs::remove_dir_all(root).ok();
        }
    }

    /// A mostly-empty (sparse) file keeps its length and its data when it moves, and does not grow on disk.
    #[cfg(windows)]
    #[test]
    fn a_sparse_file_stays_sparse_when_copied() {
        use std::io::{Seek, SeekFrom, Write};
        let root = scratch("sparse");
        let (src, dst) = (root.join("skipped.bin"), root.join("moved.bin"));
        let len = 200u64 << 20;
        let tail: Vec<u8> = (0..300_000u32).map(|i| (i % 251 + 1) as u8).collect();
        {
            let mut f = std::fs::File::create(&src).unwrap();
            sparse::mark_sparse(&f).unwrap();
            f.set_len(len).unwrap();
            f.seek(SeekFrom::Start(len - tail.len() as u64)).unwrap();
            f.write_all(&tail).unwrap();
        }
        assert!(sparse::allocated_bytes(&src) < 2 << 20, "the test file must start out sparse");
        assert_eq!(copy_file(&src, &dst).unwrap(), len);
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), len);
        assert!(sparse::allocated_bytes(&dst) < 2 << 20, "{} bytes allocated: the copy filled in the holes", sparse::allocated_bytes(&dst));
        let moved = std::fs::read(&dst).unwrap();
        assert_eq!(&moved[moved.len() - tail.len()..], &tail[..]);
        assert!(moved[..moved.len() - tail.len()].iter().all(|&b| b == 0));
        // A normal file still copies as before.
        put(&root.join("plain.txt"), "hello");
        assert_eq!(copy_file(&root.join("plain.txt"), &root.join("plain2.txt")).unwrap(), 5);
        std::fs::remove_dir_all(root).ok();
    }
}
