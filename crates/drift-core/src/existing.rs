//! A torrent is added to a folder that has files under its names already: are they this torrent's? Only then may it use
//! them, because it writes over whatever doesn't match. Only reads.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// One file of the torrent, in its order.
pub struct Wanted {
    pub path: PathBuf,
    pub len: u64,
    /// Filler that is never on disk and reads as zeros.
    pub padding: bool,
}

#[derive(Debug)]
pub enum Refused {
    /// This file (its path in the torrent) is somebody else's, or can't be told from it.
    Taken(PathBuf),
    Io(PathBuf, std::io::Error),
}

/// Peers send pieces in blocks of this size, so an interrupted download has whole blocks missing.
const BLOCK: usize = 16 << 10;

struct Present {
    file: File,
    len: u64,
    /// A piece with a whole block of this file, not all zeros, is right.
    proven: bool,
    /// It has bytes in a piece that is not finished.
    unsure: bool,
}

/// `true` if files are there and all are the torrent's, finished or partly downloaded; `false` if there are none.
///
/// Every piece they touch is read. In one that doesn't match, each file with data must itself look unfinished: it stops short
/// there, or a whole block of it is zeros; and it must have a right piece elsewhere, with a whole block of it. Less than that can
/// be known or guessed by whoever made the torrent (a first byte after a piece of filler), so a file too small to have a whole
/// block in one piece is only used where all its pieces are right. That another file of the piece is missing
/// proves nothing: this one could have been edited, and would be written over. So a set with a file missing is refused, unless
/// the pieces next to the gap hold nothing of the others.
// ponytail: a change the user made inside a piece in which the file also has an empty block passes for unfinished, and is
// downloaded over; only setting such pieces aside would save it. And the engine reads everything once more after this.
pub fn belongs(folder: &Path, files: &[Wanted], piece_len: u64, matches: impl Fn(u32, &[u8]) -> bool) -> Result<bool, Refused> {
    let taken = |f: &Wanted| Refused::Taken(f.path.clone());
    let mut there: Vec<Option<Present>> = Vec::with_capacity(files.len());
    for f in files {
        there.push(None);
        if f.padding {
            continue;
        }
        let path = folder.join(&f.path);
        let io = |e| Refused::Io(f.path.clone(), e);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(io(e)),
        };
        if !meta.is_file() || meta.len() > f.len {
            return Err(taken(f));
        }
        let file = File::open(&path).map_err(io)?;
        there.pop();
        there.push(Some(Present { file, len: meta.len(), proven: false, unsure: false }));
    }
    if there.iter().all(Option::is_none) {
        return Ok(false);
    }
    let total: u64 = files.iter().map(|f| f.len).sum();
    let mut starts = Vec::with_capacity(files.len());
    let mut at = 0;
    for f in files {
        starts.push(at);
        at += f.len;
    }
    let mut buf = vec![0u8; piece_len.min(total) as usize];
    let pieces = if piece_len == 0 { 0 } else { total.div_ceil(piece_len) };
    let mut first = 0;
    for piece in 0..pieces {
        let (from, to) = (piece * piece_len, ((piece + 1) * piece_len).min(total));
        while starts[first] + files[first].len <= from {
            first += 1;
        }
        let touched = || (first..files.len()).take_while(|&i| starts[i] < to).filter(|&i| files[i].len > 0);
        if !touched().any(|i| there[i].as_ref().is_some_and(|p| starts[i] + p.len > from)) {
            continue;
        }
        let buf = &mut buf[..(to - from) as usize];
        buf.fill(0);
        // Files with anything but zeros in this piece, whether they look unfinished in it, and whether it can prove them.
        let mut with_data = Vec::new();
        for i in touched() {
            let Some(p) = &mut there[i] else { continue };
            let stops_here = p.len < files[i].len && (from..to).contains(&(starts[i] + p.len));
            let (a, b) = (starts[i].max(from), (starts[i] + p.len).min(to));
            if a >= b {
                continue;
            }
            let part = &mut buf[(a - from) as usize..(b - from) as usize];
            p.file.seek(SeekFrom::Start(a - starts[i])).and_then(|_| p.file.read_exact(part)).map_err(|e| Refused::Io(files[i].path.clone(), e))?;
            if part.iter().any(|&b| b != 0) {
                // Blocks count from the start of the piece.
                let skip = ((a - from) as usize).next_multiple_of(BLOCK) - (a - from) as usize;
                let empty_block = part.get(skip..).is_some_and(|p| p.as_chunks::<BLOCK>().0.iter().any(|b| b.iter().all(|&b| b == 0)));
                let whole_block = part.as_chunks::<BLOCK>().0.iter().any(|b| b.iter().any(|&b| b != 0));
                with_data.push((i, stops_here || empty_block, whole_block));
            }
        }
        let right = matches(piece as u32, buf);
        for (i, unfinished, whole_block) in with_data {
            if !right && !unfinished {
                return Err(taken(&files[i]));
            }
            let p = there[i].as_mut().expect("it was read");
            p.proven |= right && whole_block;
            p.unsure |= !right;
        }
    }
    match there.iter().position(|p| p.as_ref().is_some_and(|p| p.unsure && !p.proven)) {
        Some(i) => Err(taken(&files[i])),
        None => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIECE: usize = 64 << 10;

    /// What the torrent holds: `big` is five pieces and a bit, `small` lies within the last piece, `none` is empty.
    fn content() -> Vec<(&'static str, Vec<u8>)> {
        let bytes = |n: usize, k: usize| (0..n).map(|i| (i * k % 251) as u8 | 1).collect::<Vec<u8>>();
        vec![("big", bytes(5 * PIECE + 1000, 7)), ("small", bytes(500, 13)), ("none", vec![])]
    }

    fn check(name: &str, on_disk: &[(&str, Vec<u8>)]) -> Result<bool, Refused> {
        let dir = std::env::temp_dir().join(format!("drift-existing-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (n, b) in on_disk {
            std::fs::write(dir.join(n), b).unwrap();
        }
        let content = content();
        let files: Vec<Wanted> = content.iter().map(|(n, b)| Wanted { path: n.into(), len: b.len() as u64, padding: false }).collect();
        let whole: Vec<u8> = content.into_iter().flat_map(|(_, b)| b).collect();
        let r = belongs(&dir, &files, PIECE as u64, |p, data| whole.chunks(PIECE).nth(p as usize) == Some(data));
        for (n, b) in on_disk {
            assert_eq!(&std::fs::read(dir.join(n)).unwrap(), b, "only looked at");
        }
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    #[test]
    fn the_torrents_own_files_are_known_whole_or_in_part() {
        let c = content();
        let (big, small) = (c[0].1.clone(), c[1].1.clone());
        let yes = |name: &str, d: &[(&str, Vec<u8>)]| assert!(matches!(check(name, d), Ok(true)), "{name}");
        assert!(matches!(check("nothing", &[]), Ok(false)));
        yes("whole", &c);
        yes("cut short", &[("big", big[..3 * PIECE + 40_000].to_vec())]);
        yes("cut within a block", &[("big", big[..4 * PIECE - 3].to_vec())]);
        let mut holes = big.clone();
        holes[PIECE..PIECE + BLOCK].fill(0);
        holes[3 * PIECE..4 * PIECE].fill(0);
        yes("holes", &[("big", holes), ("small", small)]);
        yes("only room made", &[("big", vec![0; big.len()])]);
        yes("empty", &[("big", vec![]), ("none", vec![])]);
    }

    #[test]
    fn anything_else_is_refused() {
        let c = content();
        let (big, small) = (c[0].1.clone(), c[1].1.clone());
        let no = |name: &str, d: &[(&str, Vec<u8>)], which: &str| match check(name, d) {
            Err(Refused::Taken(p)) => assert_eq!(p, Path::new(which), "{name}"),
            r => panic!("{name}: {r:?}"),
        };
        no("short and foreign", &[("big", b"my own data".to_vec())], "big");
        let mut longer = big.clone();
        longer.push(1);
        no("longer", &[("big", longer)], "big");
        let mut edited = big.clone();
        edited[2 * PIECE + 5] ^= 0xff;
        no("edited", &[("big", edited), ("small", small.clone())], "big");
        let mut other = small.clone();
        other[3] ^= 0xff;
        no("small edited", &[("big", big.clone()), ("small", other.clone())], "big");
        no("small that can't be proven", &[("small", other)], "small");
        // Like tags written at the end of a song whose neighbour is missing, or has only been started.
        let mut tagged = big.clone();
        *tagged.last_mut().unwrap() ^= 0xff;
        no("edited next to a gap", &[("big", tagged.clone())], "big");
        no("edited next to a started file", &[("big", tagged), ("small", small[..10].to_vec())], "big");
        no("something in an empty file", &[("big", big), ("none", b"x".to_vec())], "none");
    }

    /// A torrent made to hit a file of which only the name and the first byte are known: that byte ends a piece of filler, and
    /// the rest is one byte longer than the file, so it seems to stop short.
    #[test]
    fn a_right_piece_with_little_of_a_file_proves_nothing() {
        let dir = std::env::temp_dir().join(format!("drift-existing-crafted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mine: Vec<u8> = (0..40_000).map(|i| (i * 11 % 251) as u8 | 1).collect();
        std::fs::write(dir.join("mine.txt"), &mine).unwrap();
        // Up to the last byte short of a block.
        for known in [1, 500, BLOCK - 1] {
            let len = mine.len() + 1;
            let mut whole = vec![0; PIECE - known];
            whole.extend(&mine[..known]);
            whole.resize(PIECE - known + len, 7);
            let files = [Wanted { path: "filler".into(), len: (PIECE - known) as u64, padding: true }, Wanted { path: "mine.txt".into(), len: len as u64, padding: false }];
            let r = belongs(&dir, &files, PIECE as u64, |p, data| whole.chunks(PIECE).nth(p as usize) == Some(data));
            assert!(matches!(&r, Err(Refused::Taken(p)) if p == Path::new("mine.txt")), "{known}: {r:?}");
        }
        assert_eq!(std::fs::read(dir.join("mine.txt")).unwrap(), mine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_with_a_files_name_is_refused() {
        let dir = std::env::temp_dir().join(format!("drift-existing-dir-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("big")).unwrap();
        let r = belongs(&dir, &[Wanted { path: "big".into(), len: 5, padding: false }], 16, |_, _| true);
        assert!(matches!(r, Err(Refused::Taken(_))), "{r:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
