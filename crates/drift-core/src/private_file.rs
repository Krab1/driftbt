//! Files that only the account Drift runs as may read: the settings hold the proxy password, others the access token and keys.
//! Not relying on the folder: one made at the root of a Windows drive is open to every account, and so is 0755 on Unix.
//! On Windows the system and its administrators keep access, as in a user's own profile.

use std::fs::File;
use std::io;
use std::path::Path;

/// An empty file to write to. Nobody else could open it at any moment. On a disk without permissions (FAT) it is an
/// ordinary file.
pub fn create(path: &Path) -> io::Result<File> {
    // What a crash left behind may be open to others.
    let _ = std::fs::remove_file(path);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Not shared until it is closed, so there is no moment before the permissions are set.
        o.access_mode(GENERIC_WRITE | WRITE_DAC | READ_CONTROL).share_mode(0);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o.open(path)?;
    #[cfg(windows)]
    let _ = owner_only(&f, path);
    Ok(f)
}

/// The same for a file that is there already. An error means that it is as open as its folder.
pub fn restrict(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        owner_only(&std::fs::OpenOptions::new().access_mode(WRITE_DAC | READ_CONTROL).open(path)?, path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
}

#[cfg(windows)]
use windows_sys::Win32::{Foundation::GENERIC_WRITE, Storage::FileSystem::{READ_CONTROL, WRITE_DAC}};

/// Replaces the permissions, inherited ones included, by full access for this account, the system and administrators.
#[cfg(windows)]
fn owner_only(f: &File, path: &Path) -> io::Result<()> {
    // The account by name and not "the owner": what an elevated Drift makes belongs to the administrators.
    close_unless_shut_out(f, path, &format!("D:P(A;;FA;;;{})(A;;FA;;;SY)(A;;FA;;;BA)", account()?))
}

/// Sets the permissions `sddl`, and goes back to those of the folder if Drift can't open its own file then: a file server may
/// know this account by another SID.
#[cfg(windows)]
fn close_unless_shut_out(f: &File, path: &Path, sddl: &str) -> io::Result<()> {
    use windows_sys::Win32::Security::{PROTECTED_DACL_SECURITY_INFORMATION, UNPROTECTED_DACL_SECURITY_INFORMATION};
    set_permissions(f, sddl, PROTECTED_DACL_SECURITY_INFORMATION)?;
    match File::open(path) {
        // Not "in use", which is what a file that is still being made says: permissions are looked at first.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // An empty list of its own, so only what the folder hands down.
            set_permissions(f, "D:", UNPROTECTED_DACL_SECURITY_INFORMATION)?;
            Err(e)
        }
        _ => Ok(()),
    }
}

#[cfg(windows)]
fn set_permissions(f: &File, sddl: &str, inherit: u32) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION};
    let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut sd = std::ptr::null_mut();
    // SAFETY: `text` ends in a NUL; `sd` receives memory that is freed below, after the last use of `dacl`, which points into it.
    // The handle is open for the whole call.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let (mut present, mut dacl, mut default) = (0, std::ptr::null_mut(), 0);
        let r = if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut default) == 0 || dacl.is_null() {
            // Never pass on "no list", which means access for everybody.
            Err(io::Error::last_os_error())
        } else {
            match SetSecurityInfo(f.as_raw_handle(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | inherit, std::ptr::null_mut(), std::ptr::null_mut(), dacl, std::ptr::null()) {
                0 => Ok(()),
                code => Err(io::Error::from_raw_os_error(code as i32)),
            }
        };
        LocalFree(sd);
        r
    }
}

/// The SID of the account this program runs as, as text.
#[cfg(windows)]
fn account() -> io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // u64s for the alignment of TOKEN_USER; with the longest SID (68 bytes) it takes less than half.
    let mut buf = [0u64; 32];
    let mut sid = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local; the size passed is that of `buf`; after success it holds a TOKEN_USER whose SID is
    // in `buf` too; `sid` is then a NUL-terminated string that is freed once read.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size_of_val(&buf) as u32, &mut len) != 0
            && ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid) != 0;
        let failed = io::Error::last_os_error();
        CloseHandle(token);
        if !ok {
            return Err(failed);
        }
        let n = (0..).take_while(|&i| *sid.add(i) != 0).count();
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, n));
        LocalFree(sid.cast());
        Ok(text)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Whether accounts other than this one (and on Windows the system and administrators) are kept out.
    pub(crate) fn is_private(path: &Path) -> bool {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("icacls").arg(path).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            // Three entries, none of them inherited from the folder.
            text.matches(":(").count() == 3 && !text.contains("(I)")
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o077 == 0
        }
    }

    /// A folder whose files everybody may read, as the ones at the root of a drive are.
    pub(crate) fn open_folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("drift-private-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("icacls").arg(&dir).args(["/grant", "*S-1-1-0:(OI)(CI)R"]).output().unwrap().status.success());
        dir
    }

    #[test]
    fn new_and_old_files_are_closed_to_others() {
        let dir = open_folder("files");
        let (new, old) = (dir.join("new"), dir.join("old"));
        std::fs::write(&old, "secret").unwrap();
        assert!(!is_private(&old), "or this test shows nothing");
        restrict(&old).unwrap();
        assert!(is_private(&old));
        assert_eq!(std::fs::read(&old).unwrap(), b"secret", "still ours to read");

        std::fs::write(&new, "left by a crash").unwrap();
        io::Write::write_all(&mut create(&new).unwrap(), b"x").unwrap();
        assert!(is_private(&new));
        assert_eq!(std::fs::read(&new).unwrap(), b"x");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// As on a share whose server knows this account by another SID.
    #[cfg(windows)]
    #[test]
    fn a_file_that_would_shut_us_out_stays_as_open_as_its_folder() {
        use std::os::windows::fs::OpenOptionsExt;
        const SOMEBODY_ELSE: &str = "D:P(A;;FA;;;S-1-5-21-1-2-3-1001)";
        let dir = open_folder("shut-out");
        // In use by nobody else (a new file) and shared (one that is there already).
        for (name, share) in [("new", 0), ("old", 7)] {
            let path = dir.join(name);
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).access_mode(GENERIC_WRITE | WRITE_DAC | READ_CONTROL).share_mode(share).open(&path).unwrap();
            io::Write::write_all(&mut f, b"x").unwrap();
            set_permissions(&f, SOMEBODY_ELSE, windows_sys::Win32::Security::PROTECTED_DACL_SECURITY_INFORMATION).unwrap();
            assert_eq!(File::open(&path).unwrap_err().kind(), io::ErrorKind::PermissionDenied, "or this test shows nothing");
            assert_eq!(close_unless_shut_out(&f, &path, SOMEBODY_ELSE).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            drop(f);
            assert_eq!(std::fs::read(&path).unwrap(), b"x");
            assert!(!is_private(&path));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
