//! What ondisk needs from the file system, as a trait so tests can fake it.

use std::io;

/// Not all data is local; reading a file, or listing a folder, fetches from the cloud.
pub const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
/// Opening the item fetches it.
pub const RECALL_ON_OPEN: u32 = 0x0004_0000;
/// The data is on offline storage.
pub const OFFLINE: u32 = 0x0000_1000;
/// Any of these bits means "not on disk".
pub const NOT_LOCAL: u32 = RECALL_ON_DATA_ACCESS | RECALL_ON_OPEN | OFFLINE;
pub const REPARSE_POINT: u32 = 0x0000_0400;
/// The entry is a folder.
pub const DIRECTORY: u32 = 0x0000_0010;
/// Reparse tag of a symbolic link (file or folder).
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// Reparse tag of a junction or mount point.
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

/// One entry of a folder listing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub name: String,
    pub attrs: u32,
    /// The reparse tag when `attrs` has `REPARSE_POINT`, else 0.
    pub reparse_tag: u32,
}

impl Entry {
    /// A junction or symbolic link, which leads somewhere else. Cloud placeholders carry
    /// reparse tags too (`0x9000_xxxx`) but are not links, so this tests the tag.
    pub fn is_link(&self) -> bool {
        matches!(
            self.reparse_tag,
            IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Local,
    Remote,
    /// A `subst` drive, with the folder it maps to.
    Subst(String),
}

pub trait AttributeSource: Send + Sync {
    /// Attributes of one item, read without opening its data. `None` if it is missing or unreadable.
    fn attributes(&self, path: &str) -> Option<u32>;
    /// Every entry of `folder` with its attributes and reparse tag, from one listing.
    fn list(&self, folder: &str) -> io::Result<Vec<Entry>>;
    /// The kind of the drive whose root is `root` (e.g. `C:\`). Never called for UNC paths.
    fn drive_kind(&self, root: &str) -> DriveKind;
    /// Where the link (junction, symbolic link) at `path` leads, one step, read from its
    /// reparse data without following it, so a link to a network share never contacts the
    /// server. `None` if `path` is not such a link or its data can't be read.
    fn link_target(&self, path: &str) -> Option<String>;
}

#[cfg(test)]
pub mod fake {
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::sync::Mutex;

    use super::{
        AttributeSource, DriveKind, Entry, IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
        REPARSE_POINT,
    };
    use crate::path::split_parent;

    pub const DIR: u32 = 0x10;
    pub const FILE: u32 = 0x20;

    /// An in-memory file system keyed by lowercase normalized paths.
    #[derive(Default)]
    pub struct FakeSource {
        entries: HashMap<String, u32>,
        tags: HashMap<String, u32>,
        links: HashMap<String, String>,
        drives: HashMap<String, DriveKind>,
        /// Folders whose listing fails, like a folder without list permission.
        unlistable: HashSet<String>,
        listed: Mutex<Vec<String>>,
        queried: Mutex<Vec<String>>,
        resolved: Mutex<Vec<String>>,
    }

    impl FakeSource {
        /// Adds `path` with `attrs`, and any missing parent folders as plain folders.
        pub fn add(&mut self, path: &str, attrs: u32) -> &mut Self {
            self.entries.insert(path.to_lowercase(), attrs);
            let mut current = path.to_string();
            while let Some((parent, _)) = split_parent(&current) {
                let parent = parent.to_string();
                self.entries.entry(parent.to_lowercase()).or_insert(DIR);
                current = parent;
            }
            self
        }

        /// Adds `path` with `attrs` and the reparse tag `tag`.
        pub fn add_tagged(&mut self, path: &str, attrs: u32, tag: u32) -> &mut Self {
            self.add(path, attrs);
            self.tags.insert(path.to_lowercase(), tag);
            self
        }

        /// Adds a junction at `path` that leads to `target`.
        pub fn link(&mut self, path: &str, target: &str) -> &mut Self {
            self.add_tagged(path, DIR | REPARSE_POINT, IO_REPARSE_TAG_MOUNT_POINT);
            self.links.insert(path.to_lowercase(), target.to_string());
            self
        }

        /// Adds a file symbolic link at `path` that leads to `target`.
        pub fn file_link(&mut self, path: &str, target: &str) -> &mut Self {
            self.add_tagged(path, FILE | REPARSE_POINT, IO_REPARSE_TAG_SYMLINK);
            self.links.insert(path.to_lowercase(), target.to_string());
            self
        }

        pub fn drive(&mut self, root: &str, kind: DriveKind) -> &mut Self {
            self.drives.insert(root.to_lowercase(), kind);
            self
        }

        /// Makes listing `folder` fail, while its own attributes stay readable.
        pub fn deny_list(&mut self, folder: &str) -> &mut Self {
            self.unlistable.insert(folder.to_lowercase());
            self
        }

        /// Folders listed so far, lowercase, in call order.
        pub fn listed(&self) -> Vec<String> {
            self.listed.lock().unwrap().clone()
        }

        /// Paths whose attributes were read, lowercase, in call order.
        pub fn queried(&self) -> Vec<String> {
            self.queried.lock().unwrap().clone()
        }

        /// Paths whose link target was read, lowercase, in call order.
        pub fn resolved(&self) -> Vec<String> {
            self.resolved.lock().unwrap().clone()
        }
    }

    impl AttributeSource for FakeSource {
        fn attributes(&self, path: &str) -> Option<u32> {
            let key = path.to_lowercase();
            self.queried.lock().unwrap().push(key.clone());
            self.entries.get(&key).copied()
        }

        fn list(&self, folder: &str) -> io::Result<Vec<Entry>> {
            let key = folder.to_lowercase();
            self.listed.lock().unwrap().push(key.clone());
            if self.unlistable.contains(&key) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if !self.entries.contains_key(&key) {
                return Err(io::ErrorKind::NotFound.into());
            }
            Ok(self
                .entries
                .iter()
                .filter_map(|(path, attrs)| {
                    let (parent, name) = split_parent(path)?;
                    (parent == key).then(|| Entry {
                        name: name.to_string(),
                        attrs: *attrs,
                        reparse_tag: self.tags.get(path).copied().unwrap_or(0),
                    })
                })
                .collect())
        }

        fn drive_kind(&self, root: &str) -> DriveKind {
            self.drives
                .get(&root.to_lowercase())
                .cloned()
                .unwrap_or(DriveKind::Local)
        }

        fn link_target(&self, path: &str) -> Option<String> {
            let key = path.to_lowercase();
            self.resolved.lock().unwrap().push(key.clone());
            self.links.get(&key).cloned()
        }
    }
}
