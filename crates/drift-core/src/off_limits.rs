//! The folders no torrent may be saved in, whoever asks: Drift's own data (settings, session, plugins), the plugins it
//! brings along, and the folders whose programs Windows runs at sign-in. A file put there would run or be trusted later.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct OffLimits {
    /// No exceptions in these.
    closed: Vec<PathBuf>,
    data: Option<PathBuf>,
    /// Inside the data folder, but for downloads: the default folder of the headless server, and the save folders that were
    /// already set when the program started.
    open: Vec<PathBuf>,
}

/// Volume and number of a folder.
type Id = (u64, u64);

impl OffLimits {
    /// `bundled`: where the plugins that come with the program are, if anywhere. `in_use`: the save folders in the settings at
    /// start. One in the data folder may still be used, unless it is, or holds, the data folder itself.
    pub fn new<'a>(data_dir: &Path, bundled: Option<&Path>, in_use: impl IntoIterator<Item = &'a PathBuf>) -> Self {
        let mut closed: Vec<PathBuf> = ["plugins", "session", "ipfilter"].map(|d| data_dir.join(d)).into();
        closed.extend(bundled.map(Path::to_path_buf));
        closed.extend(startup_folders());
        let mut open = vec![data_dir.join("downloads")];
        open.extend(in_use.into_iter().filter(|f| !saves_inside(data_dir, &[], f)).cloned());
        Self { closed, data: Some(data_dir.to_path_buf()), open }
    }

    /// Whether `folder` is one of them, or inside one.
    pub fn holds(&self, folder: &Path) -> bool {
        self.hold_any(folder, &[])
    }

    /// Whether `folder`, or any of the folders that `files` need in it, would be.
    pub fn hold_any(&self, folder: &Path, files: &[&Path]) -> bool {
        any_inside(folder, files, &self.closed, &[]) || any_inside(folder, files, self.data.as_slice(), &self.open)
    }
}

/// Whether any of `files` in `folder` would be in `own`.
pub fn saves_inside(folder: &Path, files: &[&Path], own: &Path) -> bool {
    any_inside(folder, files, &[own.to_path_buf()], &[])
}

/// A folder as it is compared: its real name, and which one on the disk it is if it exists.
struct Place {
    name: PathBuf,
    id: Option<Id>,
}

impl Place {
    fn of(p: &Path) -> Option<Self> {
        let (path, exists) = real(p)?;
        Some(Self { name: name(&path), id: (path == exists).then(|| identity(&path)).flatten() })
    }

    /// `ids`: of every folder on the way to the one called `name`.
    fn contains(&self, name: &Path, ids: &[Id]) -> bool {
        // The same disk by way of a network share has other names, but the folders are the same ones.
        name.starts_with(&self.name) || self.id.is_some_and(|id| ids.contains(&id))
    }
}

/// Whether `folder`, or a folder that `files` need in it, is one of `own` or inside one, and not in one of `but`. However any of them
/// is written and whether it exists yet or not; what can't be told counts as inside.
fn any_inside(folder: &Path, files: &[&Path], own: &[PathBuf], but: &[PathBuf]) -> bool {
    if own.is_empty() {
        return false;
    }
    let folders: HashSet<PathBuf> = files.iter().filter_map(|f| folder.join(f).parent().map(Path::to_path_buf)).chain([folder.to_path_buf()]).collect();
    let Some(own) = own.iter().map(|o| Place::of(o)).collect::<Option<Vec<_>>>() else { return true };
    let but: Vec<Place> = but.iter().filter_map(|b| Place::of(b)).collect();
    // A torrent can have thousands of folders; most of them are yet to be made in the same one.
    let mut known: HashMap<PathBuf, Vec<Id>> = HashMap::new();
    folders.iter().any(|f| {
        let Some((path, exists)) = real(f) else { return true };
        let name = name(&path);
        let ids = known.entry(exists).or_insert_with_key(|e| e.ancestors().filter_map(identity).collect());
        own.iter().any(|o| o.contains(&name, ids)) && !but.iter().any(|b| b.contains(&name, ids))
    })
}

/// The path without links, short names and `..`, and the part of it that exists. `None` when that can't be told.
fn real(p: &Path) -> Option<(PathBuf, PathBuf)> {
    let p = std::path::absolute(p).ok()?;
    let (exists, rest) = p.ancestors().find_map(|a| Some((std::fs::canonicalize(a).ok()?, p.strip_prefix(a).ok()?))).unwrap_or_else(|| (PathBuf::new(), &p));
    // After a folder that doesn't exist yet; Windows has resolved them all by now.
    if rest.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    Some((exists.join(rest), exists))
}

fn name(p: &Path) -> PathBuf {
    if cfg!(windows) { p.to_string_lossy().to_lowercase().into() } else { p.to_path_buf() }
}

#[cfg(windows)]
fn identity(folder: &Path) -> Option<Id> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS};
    let f = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(folder).ok()?;
    // SAFETY: plain old data, for which all zeros is a valid value.
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the whole call and `i` is writable.
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) } != 0;
    ok.then_some((i.dwVolumeSerialNumber.into(), u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow)))
}

#[cfg(unix)]
fn identity(folder: &Path) -> Option<Id> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(folder).ok().map(|m| (m.dev(), m.ino()))
}

/// This user's and everybody's, asked of Windows because they can be moved.
// ponytail: not the Startup folders of other users, nor what Linux desktops start; the guide says what a token is worth.
#[cfg(windows)]
fn startup_folders() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_CommonStartup, FOLDERID_Startup, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY};
    [FOLDERID_Startup, FOLDERID_CommonStartup]
        .iter()
        .filter_map(|id| {
            let mut p = std::ptr::null_mut();
            // SAFETY: `id` and `p` outlive the call; on success `p` is a NUL-terminated string, freed below in either case.
            unsafe {
                let ok = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut p) == 0;
                let path = ok.then(|| {
                    let len = (0..).take_while(|&i| *p.add(i) != 0).count();
                    PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, len)))
                });
                CoTaskMemFree(p.cast());
                path
            }
        })
        .collect()
}

#[cfg(not(windows))]
fn startup_folders() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drifts_own_folders_are_off_limits_however_they_are_written() {
        let root = std::env::temp_dir().join(format!("drift-off-limits-{}", std::process::id()));
        let (data, bundled) = (root.join("data"), root.join("app/bundled-plugins"));
        std::fs::create_dir_all(data.join("plugins")).unwrap();
        let off = OffLimits::new(&data, Some(&bundled), []);
        for bad in [data.clone(), data.join("plugins/evil"), data.join("session"), data.join("downloads/../plugins"), root.join("new/../data/plugins"), bundled.clone(), bundled.join("x")] {
            assert!(off.holds(&bad), "{}", bad.display());
        }
        for good in [root.clone(), root.join("data2"), data.join("downloads"), data.join("downloads/Linux"), root.join("app")] {
            assert!(!off.holds(&good), "{}", good.display());
        }
        // A harmless folder, but the torrent brings the rest of the way.
        assert!(off.hold_any(&root, &[Path::new("ok.txt"), Path::new("data/plugins/evil/plugin.json")]));
        assert!(!off.hold_any(&root, &[Path::new("ok.txt"), Path::new("data/downloads/a")]));
        assert!(!OffLimits::default().holds(&data));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_save_folder_in_the_data_folder_that_was_set_before_stays_usable() {
        let root = std::env::temp_dir().join(format!("drift-off-limits-set-{}", std::process::id()));
        let data = root.join("data");
        std::fs::create_dir_all(data.join("saves")).unwrap();
        let off = |set: &[PathBuf]| OffLimits::new(&data, None, set);
        let some = off(&[data.join("saves"), data.join("films/new")]);
        for good in ["saves", "saves/Linux", "films/new"] {
            assert!(!some.holds(&data.join(good)), "{good}");
        }
        assert!(!some.hold_any(&data.join("saves"), &[Path::new("a/b")]));
        assert!(some.hold_any(&data.join("saves"), &[Path::new("../plugins/x")]));
        for bad in ["", "films", "other", "plugins", "session"] {
            assert!(some.holds(&data.join(bad)), "{bad}");
        }
        // The data folder itself, one around it, and those with programs or lists in them: set or not, they stay closed.
        for set in [data.clone(), data.join("saves/.."), root.clone(), data.join("plugins"), data.join("session/x"), data.join("ipfilter")] {
            let off = off(std::slice::from_ref(&set));
            for bad in [data.clone(), data.join("other"), data.join("plugins/x"), data.join("session/x"), data.join("ipfilter")] {
                assert!(off.holds(&bad), "{} with {} set", bad.display(), set.display());
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Only asks: nothing is written to these folders.
    #[cfg(windows)]
    #[test]
    fn the_windows_startup_folders_are_off_limits() {
        let off = OffLimits::new(&std::env::temp_dir().join("drift-no-such-data"), None, []);
        let mine = PathBuf::from(std::env::var_os("APPDATA").unwrap()).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        let all = PathBuf::from(std::env::var_os("ProgramData").unwrap()).join(r"microsoft\windows\start menu\programs\STARTUP\");
        assert!(off.holds(&mine) && off.holds(&mine.join("x")) && off.holds(&all), "{off:?}");
        assert!(off.holds(Path::new(&format!(r"\\?\{}", mine.display()))));
        assert!(!off.holds(mine.parent().unwrap()));
        assert!(off.hold_any(mine.parent().unwrap(), &[Path::new("Startup/x.exe")]));
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_or_a_share_of_the_same_disk_leads_there_too() {
        let root = std::env::temp_dir().join(format!("drift-off-limits-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data/plugins")).unwrap();
        let off = OffLimits::new(&root.join("data"), None, []);
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(root.join("way")).arg(root.join("data")).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(off.holds(&root.join("way/plugins/new")));
        // The administrative share, where this account may use it.
        let text = root.to_string_lossy().into_owned();
        let share = PathBuf::from(format!(r"\\localhost\{}${}", &text[..1], &text[2..]));
        if share.join("data").exists() {
            assert!(off.holds(&share.join("data/plugins/new")));
            assert!(!off.holds(&share.join("other")));
        } else {
            eprintln!("no access to {}: the share was not tried", share.display());
        }
        std::fs::remove_dir(root.join("way")).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
