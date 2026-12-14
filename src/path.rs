//! Lexical path handling. Nothing here touches the file system.

/// Normalizes `raw` to an absolute path with `\` separators, no `.` or `..`
/// components and no trailing separator except on a root (`C:\`,
/// `\\server\share\`). `cwd` must already be normalized.
///
/// `None` for empty input, and for a device or volume path (`\\?\Volume{GUID}\...`,
/// `\\.\pipe\...`, `\\?\GLOBALROOT\...`): such a path can't be matched against the sync
/// roots, so it could reach one unchecked. Callers treat `None` as missing, which fails
/// closed: the item is dropped, and `-v` doesn't print it either.
pub fn normalize(raw: &str, cwd: &str) -> Option<String> {
    let raw = raw.trim_end_matches(['\r', '\n']);
    if raw.is_empty() {
        return None;
    }
    let mut path = raw.replace('/', "\\");
    if let Some(rest) = strip_device_prefix(&path) {
        path = if let Some(unc) = strip_prefix_ignore_case(rest, r"UNC\") {
            format!(r"\\{unc}")
        } else if is_drive_absolute(rest) {
            rest.to_string()
        } else {
            return None;
        };
    }
    let absolute = if path.starts_with(r"\\") || is_drive_absolute(&path) {
        path
    } else if path.starts_with('\\') {
        format!("{}{path}", drive_root(cwd).trim_end_matches('\\'))
    } else if has_drive_prefix(&path) {
        // "C:rel" is relative to that drive's current folder. We only know
        // the current folder of the current drive; other drives use their root.
        let (drive, rest) = path.split_at(2);
        if cwd.len() >= 2 && cwd[..2].eq_ignore_ascii_case(drive) {
            format!(r"{cwd}\{rest}")
        } else {
            format!(r"{drive}\{rest}")
        }
    } else {
        format!(r"{cwd}\{path}")
    };
    Some(clean(&absolute))
}

/// `(parent, name)` of a normalized path; `None` for a root.
pub fn split_parent(full: &str) -> Option<(&str, &str)> {
    let root = root_len(full);
    if full.len() <= root {
        return None;
    }
    let cut = full.rfind('\\')?;
    let parent = if cut < root {
        &full[..root]
    } else {
        &full[..cut]
    };
    Some((parent, &full[cut + 1..]))
}

/// The root of a normalized path, trailing separator included.
pub fn drive_root(full: &str) -> &str {
    &full[..root_len(full)]
}

pub fn is_unc(full: &str) -> bool {
    full.starts_with(r"\\")
}

/// Whether `key` is `root` or lies under it. Both are lowercase normalized paths.
pub fn is_within(key: &str, root: &str) -> bool {
    key.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || root.ends_with('\\') || rest.starts_with('\\'))
}

/// The rest of `path` after a Win32 device prefix: `\\?\`, `\\.\` or the NT `\??\`.
/// All three reach the same files as the plain path.
fn strip_device_prefix(path: &str) -> Option<&str> {
    [r"\\?\", r"\\.\", r"\??\"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
}

pub fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn has_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// `X:\...`.
pub fn is_drive_absolute(path: &str) -> bool {
    has_drive_prefix(path) && path.as_bytes().get(2) == Some(&b'\\')
}

/// Splits an absolute path into its root prefix without the trailing
/// separator (`C:` or `\\server\share`) and the rest.
fn split_root(path: &str) -> (&str, &str) {
    if let Some(unc) = path.strip_prefix(r"\\") {
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let len = (2 + server.len() + 1 + share.len()).min(path.len());
        path.split_at(len)
    } else if path.len() >= 2 {
        path.split_at(2)
    } else {
        (path, "")
    }
}

fn root_len(full: &str) -> usize {
    (split_root(full).0.len() + 1).min(full.len())
}

fn clean(absolute: &str) -> String {
    let (prefix, rest) = split_root(absolute);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    let mut out = String::with_capacity(absolute.len());
    out.push_str(prefix);
    out.push('\\');
    out.push_str(&parts.join("\\"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = r"C:\work";

    #[test]
    fn normalize_resolves_and_cleans() {
        let n = |raw: &str| normalize(raw, CWD);
        assert_eq!(n("a.txt").as_deref(), Some(r"C:\work\a.txt"));
        assert_eq!(n("./sub/../b.txt").as_deref(), Some(r"C:\work\b.txt"));
        assert_eq!(n(r"D:\x\").as_deref(), Some(r"D:\x"));
        assert_eq!(n(r"\top").as_deref(), Some(r"C:\top"));
        assert_eq!(n("C:rel").as_deref(), Some(r"C:\work\rel"));
        assert_eq!(n("D:rel").as_deref(), Some(r"D:\rel"));
        assert_eq!(n(r"\\?\C:\long\path").as_deref(), Some(r"C:\long\path"));
        assert_eq!(n(r"\\?\UNC\srv\share\f").as_deref(), Some(r"\\srv\share\f"));
        assert_eq!(n(r"\\srv\share").as_deref(), Some(r"\\srv\share\"));
        assert_eq!(n("C:/").as_deref(), Some(r"C:\"));
        assert_eq!(n(r"..\..\..").as_deref(), Some(r"C:\"));
        assert_eq!(n(""), None);
    }

    #[test]
    fn device_prefixes_are_aliases_or_fail_closed() {
        let n = |raw: &str| normalize(raw, CWD);
        assert_eq!(n(r"\\.\C:\a").as_deref(), Some(r"C:\a"));
        assert_eq!(n(r"\\?\c:\a").as_deref(), Some(r"c:\a"));
        assert_eq!(n(r"\??\C:\a").as_deref(), Some(r"C:\a"));
        assert_eq!(n(r"\\?\unc\srv\share\f").as_deref(), Some(r"\\srv\share\f"));
        assert_eq!(n(r"\\.\UNC\srv\share\f").as_deref(), Some(r"\\srv\share\f"));
        assert_eq!(n("//./C:/a").as_deref(), Some(r"C:\a"));
        // Device and volume paths can't be matched against sync roots: fail closed.
        assert_eq!(n(r"\\?\Volume{0000}\x"), None);
        assert_eq!(n(r"\\.\pipe\x"), None);
        assert_eq!(n(r"\\?\C:"), None);
        assert_eq!(n(r"\\?\GLOBALROOT\Device\HarddiskVolume3\x"), None);
    }

    #[test]
    fn split_parent_handles_roots() {
        assert_eq!(split_parent(r"C:\a\b.txt"), Some((r"C:\a", "b.txt")));
        assert_eq!(split_parent(r"C:\b.txt"), Some((r"C:\", "b.txt")));
        assert_eq!(split_parent(r"C:\"), None);
        assert_eq!(split_parent(r"\\srv\share\f"), Some((r"\\srv\share\", "f")));
        assert_eq!(split_parent(r"\\srv\share\"), None);
    }

    #[test]
    fn drive_root_and_unc() {
        assert_eq!(drive_root(r"C:\a\b"), r"C:\");
        assert_eq!(drive_root(r"\\srv\share\a"), r"\\srv\share\");
        assert!(is_unc(r"\\srv\share\a"));
        assert!(!is_unc(r"C:\a"));
    }

    #[test]
    fn is_within_matches_whole_components() {
        let root = r"c:\users\me\onedrive";
        assert!(is_within(r"c:\users\me\onedrive", root));
        assert!(is_within(r"c:\users\me\onedrive\a", root));
        assert!(!is_within(r"c:\users\me\onedrive2", root));
        assert!(!is_within(r"c:\users\me", root));
        assert!(is_within(r"d:\x", r"d:\"));
    }
}
