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
    /// Every entry of `folder` with its attributes, from one listing.
    fn list(&self, folder: &str) -> io::Result<Vec<(String, u32)>>;
    /// The kind of the drive whose root is `root` (e.g. `C:\`). Never called for UNC paths.
    fn drive_kind(&self, root: &str) -> DriveKind;
    /// Where a link (junction, symlink) really leads. `None` if it can't be resolved.
    fn final_path(&self, path: &str) -> Option<String>;
}

#[cfg(test)]
pub mod fake {
    use std::collections::HashMap;
    use std::io;
    use std::sync::Mutex;

    use super::{AttributeSource, DriveKind, REPARSE_POINT};
    use crate::path::split_parent;

    pub const DIR: u32 = 0x10;

    /// An in-memory file system keyed by lowercase normalized paths.
    #[derive(Default)]
    pub struct FakeSource {
        entries: HashMap<String, u32>,
        links: HashMap<String, String>,
        drives: HashMap<String, DriveKind>,
        listed: Mutex<Vec<String>>,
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

        /// Adds a junction at `path` that leads to `target`.
        pub fn link(&mut self, path: &str, target: &str) -> &mut Self {
            self.add(path, DIR | REPARSE_POINT);
            self.links.insert(path.to_lowercase(), target.to_string());
            self
        }

        pub fn drive(&mut self, root: &str, kind: DriveKind) -> &mut Self {
            self.drives.insert(root.to_lowercase(), kind);
            self
        }

        /// Folders listed so far, lowercase, in call order.
        pub fn listed(&self) -> Vec<String> {
            self.listed.lock().unwrap().clone()
        }
    }

    impl AttributeSource for FakeSource {
        fn attributes(&self, path: &str) -> Option<u32> {
            self.entries.get(&path.to_lowercase()).copied()
        }

        fn list(&self, folder: &str) -> io::Result<Vec<(String, u32)>> {
            let key = folder.to_lowercase();
            self.listed.lock().unwrap().push(key.clone());
            if !self.entries.contains_key(&key) {
                return Err(io::ErrorKind::NotFound.into());
            }
            Ok(self
                .entries
                .iter()
                .filter_map(|(path, attrs)| {
                    let (parent, name) = split_parent(path)?;
                    (parent == key).then(|| (name.to_string(), *attrs))
                })
                .collect())
        }

        fn drive_kind(&self, root: &str) -> DriveKind {
            self.drives
                .get(&root.to_lowercase())
                .cloned()
                .unwrap_or(DriveKind::Local)
        }

        fn final_path(&self, path: &str) -> Option<String> {
            self.links.get(&path.to_lowercase()).cloned()
        }
    }
}
