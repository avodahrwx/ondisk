//! Decides, once per folder, whether its entries need checking and what they are.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::path::{drive_root, is_unc, is_within, normalize, split_parent};
use crate::source::{AttributeSource, DriveKind, Entry, NOT_LOCAL, REPARSE_POINT};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteMode {
    #[default]
    Keep,
    Skip,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Normalized, lowercase.
    pub sync_roots: Vec<String>,
    pub all_paths: bool,
    pub remote: RemoteMode,
}

#[derive(Debug)]
pub enum FolderVerdict {
    /// The folder needs no check: everything in it counts as on disk.
    Pass,
    RemoteSkipped,
    /// The folder itself, or an ancestor, is not on disk. It was not listed.
    AllCloud,
    /// Lowercase entry name to that entry's verdict. A link entry (junction, symbolic
    /// link) was judged by its target when the folder was listed.
    Listed(HashMap<String, ItemVerdict>),
    Unreadable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemVerdict {
    OnDisk,
    NotOnDisk,
    Missing,
    RemoteSkipped,
}

impl FolderVerdict {
    /// The verdict for the entry `name_key` (lowercase) of this folder.
    pub fn item(&self, name_key: &str) -> ItemVerdict {
        match self {
            Self::Pass => ItemVerdict::OnDisk,
            Self::RemoteSkipped => ItemVerdict::RemoteSkipped,
            Self::AllCloud => ItemVerdict::NotOnDisk,
            Self::Unreadable => ItemVerdict::Missing,
            Self::Listed(entries) => entries
                .get(name_key)
                .copied()
                .unwrap_or(ItemVerdict::Missing),
        }
    }
}

/// What ondisk knows about one folder.
#[derive(Clone, Debug)]
struct FolderInfo {
    /// Lowercase path with links and `subst` drives resolved.
    real_key: String,
    /// The folder or an ancestor carries a not-local bit.
    cloud: bool,
    /// The folder's attributes could be read (a followed link takes its target's value).
    exists: bool,
}

const INFO_CACHE_CAP: usize = 65_536;

pub struct Classifier<'a> {
    source: &'a dyn AttributeSource,
    config: Config,
    drives: Mutex<HashMap<String, DriveKind>>,
    infos: Mutex<HashMap<String, FolderInfo>>,
    pub listings: AtomicU64,
    pub queries: AtomicU64,
    pub links: AtomicU64,
}

impl<'a> Classifier<'a> {
    pub fn new(source: &'a dyn AttributeSource, config: Config) -> Self {
        Self {
            source,
            config,
            drives: Mutex::default(),
            infos: Mutex::default(),
            listings: AtomicU64::new(0),
            queries: AtomicU64::new(0),
            links: AtomicU64::new(0),
        }
    }

    /// True when no folder can need a check, so callers may skip classification.
    pub fn passes_everything(&self) -> bool {
        self.config.sync_roots.is_empty()
            && !self.config.all_paths
            && self.config.remote == RemoteMode::Keep
    }

    /// The verdict for a drive root given as an item (`C:\`, `S:\`, `\\srv\share\`). It has no
    /// parent to list, so it is judged by its own folder info: a `subst` drive onto a cloud
    /// folder is not on disk.
    pub fn root_verdict(&self, root: &str) -> ItemVerdict {
        if let Some(verdict) = self.remote_verdict(root) {
            return verdict;
        }
        if !self.config.all_paths && self.config.sync_roots.is_empty() {
            return ItemVerdict::OnDisk;
        }
        let info = self.info(root);
        if info.cloud {
            return ItemVerdict::NotOnDisk;
        }
        let check = self.config.all_paths
            || self.in_sync_root(&root.to_lowercase())
            || self.in_sync_root(&info.real_key);
        if check && !info.exists {
            ItemVerdict::Missing
        } else {
            ItemVerdict::OnDisk
        }
    }

    /// The verdict for every entry of `folder`, a normalized absolute path.
    pub fn folder_verdict(&self, folder: &str) -> FolderVerdict {
        match self.remote_verdict(folder) {
            Some(ItemVerdict::RemoteSkipped) => return FolderVerdict::RemoteSkipped,
            Some(_) => return FolderVerdict::Pass,
            None => {}
        }
        if !self.config.all_paths && self.config.sync_roots.is_empty() {
            return FolderVerdict::Pass;
        }
        let info = self.info(folder);
        let check = self.config.all_paths
            || self.in_sync_root(&folder.to_lowercase())
            || self.in_sync_root(&info.real_key);
        if !check {
            return FolderVerdict::Pass;
        }
        if !info.exists {
            return FolderVerdict::Unreadable;
        }
        if info.cloud {
            return FolderVerdict::AllCloud;
        }
        self.listings.fetch_add(1, Ordering::Relaxed);
        match self.source.list(folder) {
            // Keys are lowercase. In a case-sensitive folder (WSL) two names can collide;
            // ondisk then judges both by whichever entry came last in the listing.
            Ok(entries) => FolderVerdict::Listed(
                entries
                    .iter()
                    .map(|entry| (entry.name.to_lowercase(), self.entry_verdict(folder, entry)))
                    .collect(),
            ),
            Err(_) => FolderVerdict::Unreadable,
        }
    }

    /// `Some` for a path on a network drive: what `--remote` says to do with it.
    fn remote_verdict(&self, path: &str) -> Option<ItemVerdict> {
        (self.drive_kind(path) == DriveKind::Remote).then_some(match self.config.remote {
            RemoteMode::Keep => ItemVerdict::OnDisk,
            RemoteMode::Skip => ItemVerdict::RemoteSkipped,
        })
    }

    fn entry_verdict(&self, folder: &str, entry: &Entry) -> ItemVerdict {
        if entry.attrs & NOT_LOCAL != 0 {
            ItemVerdict::NotOnDisk
        } else if entry.is_link() {
            self.link_verdict(&join(folder, &entry.name))
        } else {
            ItemVerdict::OnDisk
        }
    }

    /// Judges a link item by where it leads. Resolving it opens the link with attribute-only
    /// access and `OPEN_NO_RECALL`; the target is read with `GetFileAttributesW` and its
    /// ancestors through the folder-info cache. Nothing is listed.
    fn link_verdict(&self, link: &str) -> ItemVerdict {
        self.links.fetch_add(1, Ordering::Relaxed);
        let target = self
            .source
            .final_path(link)
            .and_then(|target| normalize(&target, link));
        let Some(target) = target else {
            return ItemVerdict::Missing;
        };
        if let Some(verdict) = self.remote_verdict(&target) {
            return verdict;
        }
        self.queries.fetch_add(1, Ordering::Relaxed);
        let Some(attrs) = self.source.attributes(&target) else {
            return ItemVerdict::Missing;
        };
        // The final path has no links left in it, so the parent's info covers every ancestor.
        let ancestors_cloud = match split_parent(&target) {
            Some((parent, _)) => self.info(parent).cloud,
            None => self.info(&target).cloud,
        };
        if attrs & NOT_LOCAL != 0 || ancestors_cloud {
            ItemVerdict::NotOnDisk
        } else {
            ItemVerdict::OnDisk
        }
    }

    fn in_sync_root(&self, key: &str) -> bool {
        self.config
            .sync_roots
            .iter()
            .any(|root| is_within(key, root))
    }

    fn drive_kind(&self, folder: &str) -> DriveKind {
        if is_unc(folder) {
            return DriveKind::Remote;
        }
        let root = drive_root(folder);
        let key = root.to_lowercase();
        if let Some(kind) = self
            .drives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return kind.clone();
        }
        let kind = self.source.drive_kind(root);
        self.drives
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, kind.clone());
        kind
    }

    fn info(&self, folder: &str) -> FolderInfo {
        let key = folder.to_lowercase();
        if let Some(info) = self
            .infos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return info.clone();
        }
        let info = match split_parent(folder) {
            None => self.root_info(folder),
            Some((parent, name)) => self.child_info(folder, &self.info(parent), name),
        };
        let mut infos = self.infos.lock().unwrap_or_else(PoisonError::into_inner);
        if infos.len() >= INFO_CACHE_CAP {
            infos.clear();
        }
        infos.insert(key, info.clone());
        info
    }

    fn root_info(&self, root: &str) -> FolderInfo {
        let lexical = FolderInfo {
            real_key: root.to_lowercase(),
            cloud: false,
            exists: true,
        };
        let DriveKind::Subst(target) = self.drive_kind(root) else {
            return lexical;
        };
        match normalize(&target, root) {
            // A target on the subst drive itself would recurse forever.
            Some(target) if !drive_root(&target).eq_ignore_ascii_case(root) => self.info(&target),
            _ => lexical,
        }
    }

    fn child_info(&self, folder: &str, parent: &FolderInfo, name: &str) -> FolderInfo {
        self.queries.fetch_add(1, Ordering::Relaxed);
        let attrs = self.source.attributes(folder);
        let own_cloud = attrs.is_some_and(|attrs| attrs & NOT_LOCAL != 0);
        let cloud = parent.cloud || own_cloud;
        let lexical = join(&parent.real_key, &name.to_lowercase());
        let local = FolderInfo {
            real_key: lexical.clone(),
            cloud,
            exists: attrs.is_some(),
        };
        // Resolve every link that isn't already cloud: its target may be a cloud folder.
        let follow = attrs.is_some_and(|attrs| attrs & REPARSE_POINT != 0) && !cloud;
        if !follow {
            return local;
        }
        self.links.fetch_add(1, Ordering::Relaxed);
        let target = self
            .source
            .final_path(folder)
            .and_then(|target| normalize(&target, folder));
        match target {
            // A link that resolves to itself would recurse forever.
            Some(target) if !target.eq_ignore_ascii_case(folder) => {
                let target_info = self.info(&target);
                FolderInfo {
                    cloud: cloud || target_info.cloud,
                    exists: local.exists,
                    ..target_info
                }
            }
            _ => local,
        }
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent.ends_with('\\') {
        format!("{parent}{name}")
    } else {
        format!(r"{parent}\{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::fake::{DIR, FILE, FakeSource};
    use crate::source::{DriveKind, OFFLINE, RECALL_ON_DATA_ACCESS};

    const ROOT: &str = r"C:\Users\me\OneDrive";

    fn config(roots: &[&str]) -> Config {
        Config {
            sync_roots: roots.iter().map(|root| root.to_lowercase()).collect(),
            all_paths: false,
            remote: RemoteMode::Keep,
        }
    }

    fn verdict(source: &FakeSource, config: Config, path: &str) -> ItemVerdict {
        let classifier = Classifier::new(source, config);
        let (folder, name) = split_parent(path).expect("path has a parent");
        classifier.folder_verdict(folder).item(&name.to_lowercase())
    }

    #[test]
    fn file_states_under_a_sync_root() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\Users\me\OneDrive\local.txt", FILE)
            .add(
                r"C:\Users\me\OneDrive\cloud.txt",
                FILE | RECALL_ON_DATA_ACCESS,
            )
            .add(r"C:\Users\me\OneDrive\old.txt", FILE | OFFLINE);
        let check = |path| verdict(&source, config(&[ROOT]), path);
        assert_eq!(
            check(r"C:\Users\me\OneDrive\local.txt"),
            ItemVerdict::OnDisk
        );
        assert_eq!(
            check(r"C:\Users\me\OneDrive\cloud.txt"),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(
            check(r"C:\Users\me\OneDrive\OLD.TXT"),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(
            check(r"C:\Users\me\OneDrive\gone.txt"),
            ItemVerdict::Missing
        );
    }

    #[test]
    fn outside_sync_roots_passes_without_listing() {
        let mut source = FakeSource::default();
        source.add(r"C:\work\a.txt", FILE | OFFLINE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\work\a.txt"),
            ItemVerdict::OnDisk
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn no_sync_roots_means_nothing_to_check() {
        let source = FakeSource::default();
        assert!(Classifier::new(&source, config(&[])).passes_everything());
        assert!(!Classifier::new(&source, config(&[ROOT])).passes_everything());
    }

    #[test]
    fn cloud_folder_is_never_listed() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\Users\me\OneDrive\Photos\2024\a.jpg", FILE)
            .add(r"C:\Users\me\OneDrive\Photos", DIR | RECALL_ON_DATA_ACCESS);
        assert_eq!(
            verdict(
                &source,
                config(&[ROOT]),
                r"C:\Users\me\OneDrive\Photos\2024\a.jpg"
            ),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn junction_into_a_sync_root_is_checked() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\link", ROOT)
            .add(r"C:\link\cloud.txt", FILE | OFFLINE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\link\cloud.txt"),
            ItemVerdict::NotOnDisk
        );
    }

    #[test]
    fn junction_elsewhere_is_not_listed() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\apps\current", r"C:\apps\1.0")
            .add(r"C:\apps\current\a.exe", FILE | OFFLINE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\apps\current\a.exe"),
            ItemVerdict::OnDisk
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn subst_drive_onto_a_sync_root_is_checked() {
        let mut source = FakeSource::default();
        source
            .drive(r"S:\", DriveKind::Subst(ROOT.to_string()))
            .add(r"S:\docs\f.txt", FILE | OFFLINE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"S:\docs\f.txt"),
            ItemVerdict::NotOnDisk
        );
    }

    #[test]
    fn remote_paths_follow_the_remote_mode() {
        let mut source = FakeSource::default();
        source
            .drive(r"N:\", DriveKind::Remote)
            .add(r"N:\a.txt", FILE);
        let skip = Config {
            remote: RemoteMode::Skip,
            ..config(&[ROOT])
        };
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"N:\a.txt"),
            ItemVerdict::OnDisk
        );
        assert_eq!(
            verdict(&source, skip.clone(), r"N:\a.txt"),
            ItemVerdict::RemoteSkipped
        );
        assert_eq!(
            verdict(&source, skip, r"\\server\share\a.txt"),
            ItemVerdict::RemoteSkipped
        );
    }

    #[test]
    fn all_paths_checks_everywhere() {
        let mut source = FakeSource::default();
        source.add(r"C:\work\a.txt", FILE | OFFLINE);
        let all = Config {
            all_paths: true,
            ..config(&[])
        };
        assert_eq!(
            verdict(&source, all, r"C:\work\a.txt"),
            ItemVerdict::NotOnDisk
        );
    }

    #[test]
    fn sibling_of_a_sync_root_is_outside_it() {
        let mut source = FakeSource::default();
        source.add(r"C:\Users\me\OneDrive2\a.txt", FILE | OFFLINE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive2\a.txt"),
            ItemVerdict::OnDisk
        );
    }

    #[test]
    fn junction_onto_a_cloud_folder_is_not_listed() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\link", r"C:\Users\me\OneDrive\Photos")
            .add(r"C:\Users\me\OneDrive\Photos", DIR | RECALL_ON_DATA_ACCESS)
            .add(r"C:\link\a.jpg", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\link\a.jpg"),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn subst_onto_a_cloud_folder_is_not_listed() {
        let mut source = FakeSource::default();
        source
            .drive(
                r"S:\",
                DriveKind::Subst(r"C:\Users\me\OneDrive\Photos".into()),
            )
            .add(r"C:\Users\me\OneDrive\Photos", DIR | RECALL_ON_DATA_ACCESS)
            .add(r"S:\a.jpg", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"S:\a.jpg"),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn missing_folder_in_a_sync_root_is_not_listed() {
        let source = FakeSource::default();
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\nope\a.txt"),
            ItemVerdict::Missing
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn link_resolving_to_itself_does_not_recurse() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\Users\me\Elsewhere\x", r"C:\Users\me\Elsewhere\x")
            .add(r"C:\Users\me\Elsewhere\x\a.txt", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\Elsewhere\x\a.txt"),
            ItemVerdict::OnDisk
        );
    }

    #[test]
    fn link_inside_a_sync_root_to_an_outside_cloud_folder_is_not_listed() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\Users\me\OneDrive\j", r"C:\other\Cloud")
            .add(r"C:\other\Cloud", DIR | RECALL_ON_DATA_ACCESS)
            .add(r"C:\Users\me\OneDrive\j\a.txt", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\j\a.txt"),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn link_items_are_judged_by_their_targets() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\other\gone", DIR | OFFLINE)
            .add(r"C:\other\here", DIR)
            .add(r"C:\other\gone.txt", FILE | OFFLINE)
            .add(r"C:\other\here.txt", FILE)
            .link(r"C:\Users\me\OneDrive\j_off", r"C:\other\gone")
            .link(r"C:\Users\me\OneDrive\j_on", r"C:\other\here")
            .file_link(r"C:\Users\me\OneDrive\f_off.txt", r"C:\other\gone.txt")
            .file_link(r"C:\Users\me\OneDrive\f_on.txt", r"C:\other\here.txt");
        let check = |name: &str| verdict(&source, config(&[ROOT]), &format!(r"{ROOT}\{name}"));
        assert_eq!(check("j_off"), ItemVerdict::NotOnDisk);
        assert_eq!(check("f_off.txt"), ItemVerdict::NotOnDisk);
        assert_eq!(check("j_on"), ItemVerdict::OnDisk);
        assert_eq!(check("f_on.txt"), ItemVerdict::OnDisk);
        // Only the sync root itself is ever listed, never a link's target.
        assert!(
            source
                .listed()
                .iter()
                .all(|folder| folder == &ROOT.to_lowercase())
        );
    }

    #[test]
    fn link_item_to_a_file_under_a_cloud_folder_is_not_on_disk() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\other\Photos", DIR | RECALL_ON_DATA_ACCESS)
            .add(r"C:\other\Photos\a.jpg", FILE)
            .file_link(r"C:\Users\me\OneDrive\a.jpg", r"C:\other\Photos\a.jpg");
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\a.jpg"),
            ItemVerdict::NotOnDisk
        );
    }

    #[test]
    fn link_items_under_all_paths_and_dangling_links() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\other\gone.txt", FILE | OFFLINE)
            .file_link(r"C:\work\f.txt", r"C:\other\gone.txt")
            .file_link(r"C:\work\dangling.txt", r"C:\nowhere.txt");
        let all = || Config {
            all_paths: true,
            ..config(&[])
        };
        assert_eq!(
            verdict(&source, all(), r"C:\work\f.txt"),
            ItemVerdict::NotOnDisk
        );
        assert_eq!(
            verdict(&source, all(), r"C:\work\dangling.txt"),
            ItemVerdict::Missing
        );
    }

    #[test]
    fn link_item_to_a_remote_target_follows_the_remote_mode() {
        let mut source = FakeSource::default();
        source
            .drive(r"N:\", DriveKind::Remote)
            .add(r"N:\a.txt", FILE)
            .file_link(r"C:\Users\me\OneDrive\n.txt", r"N:\a.txt");
        let skip = Config {
            remote: RemoteMode::Skip,
            ..config(&[ROOT])
        };
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\n.txt"),
            ItemVerdict::OnDisk
        );
        assert_eq!(
            verdict(&source, skip, r"C:\Users\me\OneDrive\n.txt"),
            ItemVerdict::RemoteSkipped
        );
    }

    #[test]
    fn cloud_placeholder_reparse_tag_is_not_a_link() {
        let mut source = FakeSource::default();
        source.add_tagged(
            r"C:\Users\me\OneDrive\hydrated.txt",
            FILE | REPARSE_POINT,
            0x9000_001A,
        );
        assert_eq!(
            verdict(
                &source,
                config(&[ROOT]),
                r"C:\Users\me\OneDrive\hydrated.txt"
            ),
            ItemVerdict::OnDisk
        );
    }

    #[test]
    fn drive_roots_are_judged_by_their_folder_info() {
        let mut source = FakeSource::default();
        source
            .drive(
                r"S:\",
                DriveKind::Subst(r"C:\Users\me\OneDrive\Photos".into()),
            )
            .drive(
                r"T:\",
                DriveKind::Subst(r"C:\Users\me\OneDrive\Docs".into()),
            )
            .drive(r"N:\", DriveKind::Remote)
            .add(r"C:\Users\me\OneDrive\Photos", DIR | RECALL_ON_DATA_ACCESS)
            .add(r"C:\Users\me\OneDrive\Docs", DIR);
        let classifier = Classifier::new(&source, config(&[ROOT]));
        assert_eq!(classifier.root_verdict(r"S:\"), ItemVerdict::NotOnDisk);
        assert_eq!(classifier.root_verdict(r"T:\"), ItemVerdict::OnDisk);
        assert_eq!(classifier.root_verdict(r"C:\"), ItemVerdict::OnDisk);
        assert_eq!(classifier.root_verdict(r"N:\"), ItemVerdict::OnDisk);
        let skip = Classifier::new(
            &source,
            Config {
                remote: RemoteMode::Skip,
                ..config(&[ROOT])
            },
        );
        assert_eq!(skip.root_verdict(r"N:\"), ItemVerdict::RemoteSkipped);
        assert_eq!(
            skip.root_verdict(r"\\srv\share\"),
            ItemVerdict::RemoteSkipped
        );
        assert_eq!(source.listed(), Vec::<String>::new());
    }

    #[test]
    fn dangling_link_is_checked_and_reports_missing() {
        let mut source = FakeSource::default();
        source.link(r"C:\Users\me\OneDrive\d", r"C:\nowhere");
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\d\a.txt"),
            ItemVerdict::Missing
        );
    }
}
