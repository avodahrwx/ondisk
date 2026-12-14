//! The real attribute source. All of ondisk's `unsafe` code lives in this file.

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_NAME_NORMALIZED,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, GetDriveTypeW, GetFileAttributesW, GetFinalPathNameByHandleW,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, QueryDosDeviceW, VOLUME_NAME_DOS, WIN32_FIND_DATAW,
};

use crate::source::{AttributeSource, DriveKind, Entry, REPARSE_POINT};

/// `GetDriveTypeW` result for a network drive (defined in another windows-sys feature).
const DRIVE_REMOTE: u32 = 4;
const SYNC_ROOT_MANAGER: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager";

pub struct Win32Source;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The `\\?\` form of a normalized absolute path, so paths past 260 characters work.
fn extended(path: &str) -> Vec<u16> {
    match path.strip_prefix(r"\\") {
        Some(unc) => wide(&format!(r"\\?\UNC\{unc}")),
        None => wide(&format!(r"\\?\{path}")),
    }
}

fn from_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

impl AttributeSource for Win32Source {
    fn attributes(&self, path: &str) -> Option<u32> {
        let path = extended(path);
        // SAFETY: `path` is a NUL-terminated UTF-16 string that outlives the call.
        let attrs = unsafe { GetFileAttributesW(path.as_ptr()) };
        (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
    }

    fn list(&self, folder: &str) -> io::Result<Vec<Entry>> {
        let pattern = if folder.ends_with('\\') {
            format!("{folder}*")
        } else {
            format!(r"{folder}\*")
        };
        let pattern = extended(&pattern);
        // SAFETY: WIN32_FIND_DATAW is plain old data; all zeros is a valid value.
        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        // SAFETY: `pattern` is NUL-terminated; `data` is the struct FindExInfoBasic fills.
        let handle = unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                (&raw mut data).cast(),
                FindExSearchNameMatch,
                ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut entries = Vec::new();
        loop {
            let name = from_wide(&data.cFileName);
            if name != "." && name != ".." {
                let attrs = data.dwFileAttributes;
                // `dwReserved0` holds the reparse tag when the entry is a reparse point.
                let reparse_tag = if attrs & REPARSE_POINT == 0 {
                    0
                } else {
                    data.dwReserved0
                };
                entries.push(Entry {
                    name,
                    attrs,
                    reparse_tag,
                });
            }
            // SAFETY: `handle` came from FindFirstFileExW and is still open.
            if unsafe { FindNextFileW(handle, &raw mut data) } == 0 {
                // Read the error before any other call can overwrite it.
                let error = io::Error::last_os_error();
                // SAFETY: closes the handle opened above, exactly once (the loop ends here).
                unsafe { FindClose(handle) };
                if error.raw_os_error() == i32::try_from(ERROR_NO_MORE_FILES).ok() {
                    break;
                }
                // Any other error means the listing is incomplete; never return it as complete.
                return Err(error);
            }
        }
        Ok(entries)
    }

    fn drive_kind(&self, root: &str) -> DriveKind {
        let root_wide = wide(root);
        // SAFETY: NUL-terminated string that outlives the call.
        if unsafe { GetDriveTypeW(root_wide.as_ptr()) } == DRIVE_REMOTE {
            return DriveKind::Remote;
        }
        let device = wide(root.trim_end_matches('\\'));
        let mut target = vec![0u16; 1024];
        // SAFETY: `device` is NUL-terminated; `target` holds 1024 u16s, the length passed.
        let written = unsafe { QueryDosDeviceW(device.as_ptr(), target.as_mut_ptr(), 1024) };
        // A failed lookup falls back to `Local`: the drive is treated as a plain local
        // volume, not a `subst` drive, so its paths are matched against sync roots as written.
        if written == 0 {
            return DriveKind::Local;
        }
        // A subst drive maps to `\??\C:\folder`; a real volume to `\Device\HarddiskVolumeN`.
        let mapped = from_wide(&target);
        match mapped.strip_prefix(r"\??\") {
            // A drive substituted onto a network path maps to `\??\UNC\server\share\dir`.
            Some(rest) => match rest.strip_prefix(r"UNC\") {
                Some(unc) => DriveKind::Subst(format!(r"\\{unc}")),
                None => DriveKind::Subst(rest.to_string()),
            },
            None => DriveKind::Local,
        }
    }

    fn final_path(&self, path: &str) -> Option<String> {
        let path = extended(path);
        // Attribute-only access with backup semantics opens a folder without reading data;
        // OPEN_NO_RECALL also tells cloud filter drivers not to recall anything on open.
        // SAFETY: `path` is NUL-terminated; null security attributes and template are allowed.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut buffer = vec![0u16; 32_768];
        // SAFETY: `handle` is open; `buffer` holds 32,768 u16s, the length passed.
        let written = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buffer.as_mut_ptr(),
                32_768,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        // SAFETY: closes the handle opened above, exactly once.
        unsafe { CloseHandle(handle) };
        (written != 0 && (written as usize) < buffer.len()).then(|| from_wide(&buffer))
    }
}

/// Folders registered with the Cloud Files API by any provider (`OneDrive`, iCloud,
/// Dropbox and others), for every user on the machine. Including other users' roots
/// costs nothing: their paths never match this user's files.
///
/// Registry errors (missing key, access denied) yield no roots by design: ondisk still
/// works on the roots given with `--sync-root`.
pub fn registered_sync_roots() -> Vec<String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    let Ok(manager) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(SYNC_ROOT_MANAGER) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for provider in manager.enum_keys().flatten() {
        let Ok(users) = manager.open_subkey(format!(r"{provider}\UserSyncRoots")) else {
            continue;
        };
        for (name, _) in users.enum_values().flatten() {
            if let Ok(path) = users.get_value::<String, _>(&name)
                && !path.is_empty()
            {
                roots.push(path);
            }
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::normalize;
    use crate::source::{IO_REPARSE_TAG_MOUNT_POINT, OFFLINE};
    use std::process::{Command, Stdio};

    fn set_offline(path: &std::path::Path) {
        assert!(
            Command::new("attrib")
                .arg("+O")
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn lists_entries_with_their_attributes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        std::fs::write(dir.path().join("b.txt"), "x").unwrap();
        set_offline(&dir.path().join("b.txt"));
        let folder = dir.path().to_str().unwrap();

        let mut entries = Win32Source.list(folder).unwrap();
        entries.sort();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].attrs & OFFLINE, 0);
        assert_eq!(entries[0].reparse_tag, 0);
        assert_eq!(entries[1].name, "b.txt");
        assert_ne!(entries[1].attrs & OFFLINE, 0);

        assert_ne!(
            Win32Source.attributes(&format!(r"{folder}\b.txt")).unwrap() & OFFLINE,
            0
        );
        assert_eq!(Win32Source.attributes(&format!(r"{folder}\nope.txt")), None);
        assert!(Win32Source.list(&format!(r"{folder}\nope")).is_err());
    }

    fn junction(link: &std::path::Path, target: &std::path::Path) {
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
    }

    #[test]
    fn listing_carries_the_reparse_tag_of_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        junction(&dir.path().join("link"), &dir.path().join("target"));

        let entries = Win32Source.list(dir.path().to_str().unwrap()).unwrap();
        let link = entries.iter().find(|entry| entry.name == "link").unwrap();
        assert_eq!(link.reparse_tag, IO_REPARSE_TAG_MOUNT_POINT);
        assert!(link.is_link());
        let target = entries.iter().find(|entry| entry.name == "target").unwrap();
        assert_eq!(target.reparse_tag, 0);
    }

    #[test]
    fn resolves_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::create_dir(&target).unwrap();
        junction(&link, &target);

        let resolved = Win32Source.final_path(link.to_str().unwrap()).unwrap();
        let expected = std::fs::canonicalize(&target).unwrap();
        let expected = normalize(expected.to_str().unwrap(), r"C:\").unwrap();
        assert_eq!(
            normalize(&resolved, r"C:\").unwrap().to_lowercase(),
            expected.to_lowercase()
        );
    }

    #[test]
    fn system_drive_is_local() {
        assert_eq!(Win32Source.drive_kind(r"C:\"), DriveKind::Local);
    }

    #[test]
    fn registry_roots_are_readable() {
        // The machine may have none; this only checks the lookup doesn't fail or panic.
        let roots = registered_sync_roots();
        assert!(roots.iter().all(|root| !root.is_empty()));
    }
}
