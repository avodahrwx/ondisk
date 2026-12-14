//! A link's target, read from its `REPARSE_DATA_BUFFER`. Pure byte parsing: sys.rs reads
//! the buffer with `FSCTL_GET_REPARSE_POINT`, without following the link.

use crate::path::{drive_root, is_drive_absolute, split_parent, strip_prefix_ignore_case};
use crate::source::{IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK};

/// `Flags` bit of a symbolic link whose substitute name is relative to the link's folder.
const SYMLINK_FLAG_RELATIVE: u32 = 1;
/// The header before the tag-specific data: `ReparseTag` (u32), `ReparseDataLength` (u16),
/// `Reserved` (u16).
const HEADER: usize = 8;

/// Where the link at `link` (a normalized absolute path) leads, from its reparse buffer.
/// `None` for a tag other than a symbolic link or junction, and for a short or malformed
/// buffer. Every offset is bounds-checked against the buffer.
///
/// An absolute target comes back as a Win32 path (`\??\C:\x` gives `C:\x`, `\??\UNC\s\h`
/// gives `\\s\h`); any other `\??\` target, such as a volume GUID, comes back as a `\\?\`
/// device path, which `normalize` refuses. A relative symbolic link is joined to the link's
/// folder, and still needs `normalize` for `..`.
pub fn link_target(link: &str, buffer: &[u8]) -> Option<String> {
    let tag = read_u32(buffer, 0)?;
    let data_len = usize::from(read_u16(buffer, 4)?);
    let data = buffer.get(HEADER..HEADER.checked_add(data_len)?)?;
    // In `data`: SubstituteNameOffset, SubstituteNameLength, PrintNameOffset, PrintNameLength
    // (u16 each), then for a symbolic link a u32 `Flags`, then the path buffer.
    let (path_buffer, relative) = match tag {
        IO_REPARSE_TAG_SYMLINK => (12, read_u32(data, 8)? & SYMLINK_FLAG_RELATIVE != 0),
        IO_REPARSE_TAG_MOUNT_POINT => (8, false),
        _ => return None,
    };
    let offset = usize::from(read_u16(data, 0)?);
    let length = usize::from(read_u16(data, 2)?);
    if length == 0 || length % 2 != 0 {
        return None;
    }
    let start = path_buffer + offset;
    let name = data.get(start..start + length)?;
    let units: Vec<u16> = name
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let name = String::from_utf16(&units).ok()?;
    Some(if relative {
        join_relative(link, &name)
    } else {
        win32_path(&name)
    })
}

fn win32_path(name: &str) -> String {
    let Some(rest) = name.strip_prefix(r"\??\") else {
        return name.to_string();
    };
    if let Some(unc) = strip_prefix_ignore_case(rest, r"UNC\") {
        format!(r"\\{unc}")
    } else if is_drive_absolute(rest) {
        rest.to_string()
    } else {
        format!(r"\\?\{rest}")
    }
}

fn join_relative(link: &str, name: &str) -> String {
    let folder = split_parent(link).map_or(link, |(folder, _)| folder);
    if name.starts_with('\\') {
        // Rooted: relative to the drive of the link.
        format!("{}{name}", drive_root(folder).trim_end_matches('\\'))
    } else {
        format!(r"{}\{name}", folder.trim_end_matches('\\'))
    }
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let pair = bytes.get(at..at + 2)?;
    Some(u16::from_le_bytes([pair[0], pair[1]]))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let quad = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// A buffer as Windows lays it out: substitute name first, then print name.
    fn buffer(tag: u32, substitute: &str, flags: Option<u32>) -> Vec<u8> {
        let substitute = utf16(substitute);
        let print = utf16("shown");
        let mut data = Vec::new();
        let sub_len = u16::try_from(substitute.len()).unwrap();
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&sub_len.to_le_bytes());
        data.extend_from_slice(&sub_len.to_le_bytes());
        data.extend_from_slice(&u16::try_from(print.len()).unwrap().to_le_bytes());
        if let Some(flags) = flags {
            data.extend_from_slice(&flags.to_le_bytes());
        }
        data.extend_from_slice(&substitute);
        data.extend_from_slice(&print);
        let mut out = tag.to_le_bytes().to_vec();
        out.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    const LINK: &str = r"C:\Users\me\OneDrive\link";

    #[test]
    fn absolute_symlink() {
        let buf = buffer(IO_REPARSE_TAG_SYMLINK, r"\??\D:\data\f.txt", Some(0));
        assert_eq!(link_target(LINK, &buf).as_deref(), Some(r"D:\data\f.txt"));
    }

    #[test]
    fn symlink_to_a_unc_path() {
        let buf = buffer(IO_REPARSE_TAG_SYMLINK, r"\??\UNC\srv\share\x", Some(0));
        assert_eq!(link_target(LINK, &buf).as_deref(), Some(r"\\srv\share\x"));
    }

    #[test]
    fn relative_symlinks_resolve_against_the_link_folder() {
        let buf = buffer(IO_REPARSE_TAG_SYMLINK, r"..\other\f.txt", Some(1));
        assert_eq!(
            link_target(LINK, &buf).as_deref(),
            Some(r"C:\Users\me\OneDrive\..\other\f.txt")
        );
        let buf = buffer(IO_REPARSE_TAG_SYMLINK, r"\top\f.txt", Some(1));
        assert_eq!(link_target(LINK, &buf).as_deref(), Some(r"C:\top\f.txt"));
    }

    #[test]
    fn mount_point() {
        let buf = buffer(IO_REPARSE_TAG_MOUNT_POINT, r"\??\C:\target\", None);
        assert_eq!(link_target(LINK, &buf).as_deref(), Some(r"C:\target\"));
    }

    #[test]
    fn volume_mount_point_stays_a_device_path() {
        let buf = buffer(IO_REPARSE_TAG_MOUNT_POINT, r"\??\Volume{0000}\", None);
        assert_eq!(
            link_target(LINK, &buf).as_deref(),
            Some(r"\\?\Volume{0000}\")
        );
    }

    #[test]
    fn other_tags_and_bad_buffers_give_none() {
        let good = buffer(IO_REPARSE_TAG_SYMLINK, r"\??\D:\x", Some(0));
        assert!(link_target(LINK, &buffer(0x9000_001A, r"\??\D:\x", Some(0))).is_none());
        for cut in [0, 3, 7, 9, 19, good.len() - 12] {
            assert!(link_target(LINK, &good[..cut]).is_none(), "cut at {cut}");
        }
        // Substitute name pointing past the end of the data.
        let mut bad = good.clone();
        bad[8..10].copy_from_slice(&0xFFF0u16.to_le_bytes());
        assert!(link_target(LINK, &bad).is_none());
        // An odd byte length, and an empty name.
        let mut odd = good.clone();
        odd[10..12].copy_from_slice(&3u16.to_le_bytes());
        assert!(link_target(LINK, &odd).is_none());
        let lone = buffer(IO_REPARSE_TAG_SYMLINK, "", Some(0));
        assert!(link_target(LINK, &lone).is_none());
        let mut garbage = vec![0xA5u8; 64];
        garbage[..4].copy_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        assert!(link_target(LINK, &garbage).is_none());
    }
}
