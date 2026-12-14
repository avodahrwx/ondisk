//! Decides, once per folder, whether its entries need checking and what they are.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::path::{drive_root, is_unc, is_within, normalize, split_parent};
use crate::source::{AttributeSource, DIRECTORY, DriveKind, Entry, NOT_LOCAL, REPARSE_POINT};

mod links;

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
    /// Lowercase entry name to the entry. Keys are lowercase: in a case-sensitive folder
    /// (WSL) two names can collide, and ondisk then judges by whichever entry came last.
    Listed(HashMap<String, Entry>),
    Unreadable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemVerdict {
    OnDisk,
    NotOnDisk,
    Missing,
    RemoteSkipped,
}

/// What ondisk knows about one folder.
#[derive(Clone, Debug)]
struct FolderInfo {
    /// Lowercase path with links and `subst` drives resolved.
    real_key: String,
    /// The folder or an ancestor carries a not-local bit.
    cloud: bool,
    /// The folder and the target of any link on the way could be read.
    exists: bool,
    /// The folder is on a network share, reached directly, through a link or through a
    /// `subst` drive. Nothing below it is ever read.
    remote: bool,
}

const INFO_CACHE_CAP: usize = 65_536;
/// Links followed in a row before giving up (Windows itself stops at 63).
const MAX_LINK_HOPS: u32 = 32;
/// Child folders of one folder, from one listing: lowercase name to attributes.
type Children = HashMap<String, u32>;

/// One folder's listing, filled once; `None` inside when the folder couldn't be listed.
type ChildrenCell = Arc<OnceLock<Option<Arc<Children>>>>;

/// Folders whose child folders are cached; the same size as the folder-info cache, and cleared
/// when full. A map holds only folder names and attributes.
const CHILDREN_CACHE_CAP: usize = 65_536;

pub struct Classifier<'a> {
    source: &'a dyn AttributeSource,
    config: Config,
    drives: Mutex<HashMap<String, DriveKind>>,
    infos: Mutex<HashMap<String, FolderInfo>>,
    /// Verdicts of link items, by lowercase link path.
    link_items: Mutex<HashMap<String, ItemVerdict>>,
    /// Child folders by lowercase folder path; a folder that couldn't be listed holds `None`
    /// inside its cell.
    children: Mutex<HashMap<String, ChildrenCell>>,
    pub listings: AtomicU64,
    pub queries: AtomicU64,
    pub links: AtomicU64,
    /// Listings made to learn child folders' attributes (not counted in `listings`).
    pub parent_listings: AtomicU64,
}

impl<'a> Classifier<'a> {
    pub fn new(source: &'a dyn AttributeSource, config: Config) -> Self {
        Self {
            source,
            config,
            drives: Mutex::default(),
            infos: Mutex::default(),
            link_items: Mutex::default(),
            children: Mutex::default(),
            listings: AtomicU64::new(0),
            queries: AtomicU64::new(0),
            links: AtomicU64::new(0),
            parent_listings: AtomicU64::new(0),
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
        if self.drive_kind(root) == DriveKind::Remote {
            return self.remote_mode();
        }
        if !self.config.all_paths && self.config.sync_roots.is_empty() {
            return ItemVerdict::OnDisk;
        }
        let info = self.info(root);
        let check = self.config.all_paths
            || self.in_sync_root(&root.to_lowercase())
            || self.in_sync_root(&info.real_key);
        match self.folder_state(&info) {
            Some(ItemVerdict::Missing) if !check => ItemVerdict::OnDisk,
            Some(verdict) => verdict,
            None => ItemVerdict::OnDisk,
        }
    }

    /// The verdict for every entry of `folder`, a normalized absolute path.
    pub fn folder_verdict(&self, folder: &str) -> FolderVerdict {
        if self.drive_kind(folder) == DriveKind::Remote {
            return self.remote_folder();
        }
        if !self.config.all_paths && self.config.sync_roots.is_empty() {
            return FolderVerdict::Pass;
        }
        let info = self.info(folder);
        if info.remote {
            return self.remote_folder();
        }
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
            Ok(entries) => {
                // The same listing tells the child folders' attributes; keep them.
                self.store_children(folder, Some(Arc::new(child_folders(&entries))));
                FolderVerdict::Listed(
                    entries
                        .into_iter()
                        .map(|entry| (entry.name.to_lowercase(), entry))
                        .collect(),
                )
            }
            Err(_) => FolderVerdict::Unreadable,
        }
    }

    /// The verdict for the entry `name_key` (lowercase) of `folder`, whose verdict is
    /// `verdict`. A link entry (junction, symbolic link) is resolved here, the first time an
    /// item asks for it, so links that no input line names are never touched.
    pub fn item_verdict(
        &self,
        folder: &str,
        verdict: &FolderVerdict,
        name_key: &str,
    ) -> ItemVerdict {
        match verdict {
            FolderVerdict::Pass => ItemVerdict::OnDisk,
            FolderVerdict::RemoteSkipped => ItemVerdict::RemoteSkipped,
            FolderVerdict::AllCloud => ItemVerdict::NotOnDisk,
            FolderVerdict::Unreadable => ItemVerdict::Missing,
            FolderVerdict::Listed(entries) => match entries.get(name_key) {
                None => ItemVerdict::Missing,
                Some(entry) if entry.attrs & NOT_LOCAL != 0 => ItemVerdict::NotOnDisk,
                Some(entry) if entry.is_link() => self.link_verdict(&join(folder, &entry.name)),
                Some(_) => ItemVerdict::OnDisk,
            },
        }
    }

    fn remote_mode(&self) -> ItemVerdict {
        match self.config.remote {
            RemoteMode::Keep => ItemVerdict::OnDisk,
            RemoteMode::Skip => ItemVerdict::RemoteSkipped,
        }
    }

    fn remote_folder(&self) -> FolderVerdict {
        match self.config.remote {
            RemoteMode::Keep => FolderVerdict::Pass,
            RemoteMode::Skip => FolderVerdict::RemoteSkipped,
        }
    }

    /// What a folder's info alone says about the folder as an item; `None` when it is local.
    fn folder_state(&self, info: &FolderInfo) -> Option<ItemVerdict> {
        if info.remote {
            Some(self.remote_mode())
        } else if info.cloud {
            Some(ItemVerdict::NotOnDisk)
        } else if !info.exists {
            Some(ItemVerdict::Missing)
        } else {
            None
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
        self.info_at(folder, 0)
    }

    /// `hops` counts the links and `subst` drives followed to reach `folder`; a cycle ends
    /// at `MAX_LINK_HOPS` with a folder that can't be read.
    fn info_at(&self, folder: &str, hops: u32) -> FolderInfo {
        let key = folder.to_lowercase();
        if let Some(info) = self
            .infos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return info.clone();
        }
        if hops > MAX_LINK_HOPS {
            return FolderInfo {
                real_key: key,
                cloud: false,
                exists: false,
                remote: false,
            };
        }
        let info = match split_parent(folder) {
            None => self.root_info(folder, hops),
            Some((parent_path, name)) => self.child_info(
                folder,
                parent_path,
                &self.info_at(parent_path, hops),
                name,
                hops,
            ),
        };
        let mut infos = self.infos.lock().unwrap_or_else(PoisonError::into_inner);
        if infos.len() >= INFO_CACHE_CAP {
            infos.clear();
        }
        infos.insert(key, info.clone());
        info
    }

    fn root_info(&self, root: &str, hops: u32) -> FolderInfo {
        let lexical = FolderInfo {
            real_key: root.to_lowercase(),
            cloud: false,
            exists: true,
            remote: false,
        };
        match self.drive_kind(root) {
            DriveKind::Local => lexical,
            DriveKind::Remote => FolderInfo {
                remote: true,
                ..lexical
            },
            DriveKind::Subst(target) => match normalize(&target, root) {
                Some(target) => self.info_at(&target, hops + 1),
                None => FolderInfo {
                    exists: false,
                    ..lexical
                },
            },
        }
    }

    fn child_info(
        &self,
        folder: &str,
        parent_path: &str,
        parent: &FolderInfo,
        name: &str,
        hops: u32,
    ) -> FolderInfo {
        let lexical = FolderInfo {
            real_key: join(&parent.real_key, &name.to_lowercase()),
            ..parent.clone()
        };
        // Below a network share, a cloud folder or a folder that can't be read, nothing is
        // read: the parent's state decides.
        if parent.remote || parent.cloud || !parent.exists {
            return lexical;
        }
        let attrs = self.child_attributes(folder, parent_path, name);
        let local = FolderInfo {
            cloud: attrs.is_some_and(|attrs| attrs & NOT_LOCAL != 0),
            exists: attrs.is_some(),
            ..lexical
        };
        // Follow every link that isn't already cloud: its target may be a cloud folder or a
        // network share. A reparse point that isn't a link (a hydrated placeholder) has no
        // link target and is judged as it is.
        let follow = attrs.is_some_and(|attrs| attrs & REPARSE_POINT != 0) && !local.cloud;
        if !follow {
            return local;
        }
        let Some(target) = self
            .read_link(folder)
            .and_then(|target| normalize(&target, folder))
        else {
            return local;
        };
        let target_info = self.info_at(&target, hops + 1);
        FolderInfo {
            exists: local.exists && target_info.exists,
            ..target_info
        }
    }

    /// Attributes of `folder`, taken from the cached listing of `parent_path` when it shows
    /// `name`, so one listing serves every sibling. Otherwise (the parent can't be listed, or
    /// `name` is a short 8.3 name or a folder created after the listing) the folder's own
    /// attributes are read. Callers have checked that the parent is local, not cloud and not
    /// remote, so listing it fetches nothing.
    fn child_attributes(&self, folder: &str, parent_path: &str, name: &str) -> Option<u32> {
        if let Some(children) = self.children_of(parent_path)
            && let Some(attrs) = children.get(&name.to_lowercase())
        {
            return Some(*attrs);
        }
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.source.attributes(folder)
    }

    /// The child folders of `folder`, listed once and cached; a failed listing is cached as
    /// `None`. The cache holds a cell per folder: the first thread to need a folder fills its
    /// cell while the others wait for it, so a folder is listed once however many threads ask,
    /// and no lock is held during the listing.
    fn children_of(&self, folder: &str) -> Option<Arc<Children>> {
        let cell = self.children_cell(folder);
        cell.get_or_init(|| {
            self.parent_listings.fetch_add(1, Ordering::Relaxed);
            self.source
                .list(folder)
                .ok()
                .map(|entries| Arc::new(child_folders(&entries)))
        })
        .clone()
    }

    fn store_children(&self, folder: &str, children: Option<Arc<Children>>) {
        // A cell already filled keeps its value; both come from a listing of the same folder.
        let _ = self.children_cell(folder).set(children);
    }

    /// The cell for `folder`, created empty when absent. The cache is cleared when full.
    fn children_cell(&self, folder: &str) -> ChildrenCell {
        let mut cache = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CHILDREN_CACHE_CAP {
            cache.clear();
        }
        Arc::clone(cache.entry(folder.to_lowercase()).or_default())
    }
}

/// The folders among `entries`, by lowercase name. Files are left out: only folders are
/// ever looked up, and a folder can hold many files.
fn child_folders(entries: &[Entry]) -> Children {
    entries
        .iter()
        .filter(|entry| entry.attrs & DIRECTORY != 0)
        .fold(Children::new(), |mut children, entry| {
            // Two names can fold to one (a case-sensitive folder): keep every bit, so a
            // not-local bit is never lost.
            children
                .entry(entry.name.to_lowercase())
                .and_modify(|attrs| *attrs |= entry.attrs)
                .or_insert(entry.attrs);
            children
        })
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

    pub(super) const ROOT: &str = r"C:\Users\me\OneDrive";

    pub(super) fn config(roots: &[&str]) -> Config {
        Config {
            sync_roots: roots.iter().map(|root| root.to_lowercase()).collect(),
            all_paths: false,
            remote: RemoteMode::Keep,
        }
    }

    pub(super) fn verdict(source: &FakeSource, config: Config, path: &str) -> ItemVerdict {
        let classifier = Classifier::new(source, config);
        let (folder, name) = split_parent(path).expect("path has a parent");
        let folder_verdict = classifier.folder_verdict(folder);
        classifier.item_verdict(folder, &folder_verdict, &name.to_lowercase())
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

    /// No listed folder is `folder` or lies under it.
    pub(super) fn assert_not_listed(source: &FakeSource, folder: &str) {
        let folder = folder.to_lowercase();
        let listed = source.listed();
        assert!(
            listed.iter().all(|path| !is_within(path, &folder)),
            "{folder} was listed: {listed:?}"
        );
    }

    #[test]
    fn folder_attributes_come_from_the_parent_listing() {
        let mut source = FakeSource::default();
        source.add(r"C:\Users\me\OneDrive\a\b\c.txt", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\a\b\c.txt"),
            ItemVerdict::OnDisk
        );
        assert_eq!(source.queried(), Vec::<String>::new());
    }

    #[test]
    fn one_listing_serves_every_sibling() {
        let mut source = FakeSource::default();
        for n in 0..10 {
            source.add(&format!(r"C:\data\d{n}\f.txt"), FILE);
        }
        let classifier = Classifier::new(&source, config(&[ROOT]));
        for n in 0..10 {
            let folder = format!(r"C:\data\d{n}");
            assert!(matches!(
                classifier.folder_verdict(&folder),
                FolderVerdict::Pass
            ));
        }
        let data_listings = source.listed().iter().filter(|p| *p == r"c:\data").count();
        assert_eq!(data_listings, 1, "{:?}", source.listed());
        assert_eq!(source.queried(), Vec::<String>::new());
    }

    #[test]
    fn names_that_fold_together_keep_every_attribute_bit() {
        let entry = |name: &str, attrs: u32| Entry {
            name: name.to_string(),
            attrs,
            reparse_tag: 0,
        };
        let cloud = entry("Foo", DIR | RECALL_ON_DATA_ACCESS);
        let local = entry("foo", DIR);
        for entries in [[cloud.clone(), local.clone()], [local, cloud]] {
            let children = child_folders(&entries);
            assert_eq!(children.len(), 1);
            assert_ne!(children["foo"] & NOT_LOCAL, 0, "{children:?}");
        }
    }

    #[test]
    fn concurrent_threads_list_a_parent_once() {
        let mut source = FakeSource::default();
        for n in 0..8 {
            source.add(&format!(r"C:\data\d{n}\f.txt"), FILE);
        }
        let classifier = Classifier::new(&source, config(&[ROOT]));
        std::thread::scope(|scope| {
            for n in 0..8 {
                let classifier = &classifier;
                scope.spawn(move || {
                    let folder = format!(r"C:\data\d{n}");
                    assert!(matches!(
                        classifier.folder_verdict(&folder),
                        FolderVerdict::Pass
                    ));
                });
            }
        });
        let data_listings = source.listed().iter().filter(|p| *p == r"c:\data").count();
        assert_eq!(data_listings, 1, "{:?}", source.listed());
    }

    #[test]
    fn a_verdict_listing_also_serves_the_child_folders() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\Users\me\OneDrive\a\f.txt", FILE)
            .add(r"C:\Users\me\OneDrive\a\b\g.txt", FILE);
        let classifier = Classifier::new(&source, config(&[ROOT]));
        for (folder, name) in [
            (r"C:\Users\me\OneDrive\a", "f.txt"),
            (r"C:\Users\me\OneDrive\a\b", "g.txt"),
        ] {
            let folder_verdict = classifier.folder_verdict(folder);
            assert_eq!(
                classifier.item_verdict(folder, &folder_verdict, name),
                ItemVerdict::OnDisk
            );
        }
        let a_listings = source
            .listed()
            .iter()
            .filter(|p| *p == r"c:\users\me\onedrive\a")
            .count();
        assert_eq!(a_listings, 1, "{:?}", source.listed());
    }

    #[test]
    fn unlistable_parent_falls_back_to_reading_attributes_once() {
        let mut source = FakeSource::default();
        source
            .add(r"C:\locked\one\f.txt", FILE)
            .add(r"C:\locked\two\f.txt", FILE)
            .deny_list(r"C:\locked");
        let classifier = Classifier::new(&source, config(&[ROOT]));
        for folder in [r"C:\locked\one", r"C:\locked\two"] {
            assert!(matches!(
                classifier.folder_verdict(folder),
                FolderVerdict::Pass
            ));
        }
        let locked_listings = source
            .listed()
            .iter()
            .filter(|p| *p == r"c:\locked")
            .count();
        assert_eq!(locked_listings, 1, "a failed listing is cached too");
        assert_eq!(source.queried(), [r"c:\locked\one", r"c:\locked\two"]);
    }

    #[test]
    fn cloud_folder_found_through_its_parent_listing_is_never_listed() {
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
        assert!(
            source
                .listed()
                .contains(&r"c:\users\me\onedrive".to_string())
        );
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");
        assert_eq!(source.queried(), Vec::<String>::new());
    }

    #[test]
    fn outside_sync_roots_passes_without_listing() {
        let mut source = FakeSource::default();
        source.add(r"C:\work\a.txt", FILE | OFFLINE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\work\a.txt"),
            ItemVerdict::OnDisk
        );
        assert_not_listed(&source, r"C:\work");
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
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");
    }

    #[test]
    fn junction_into_a_sync_root_is_checked() {
        let mut source = FakeSource::default();
        source
            .add(ROOT, DIR)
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
        assert_not_listed(&source, r"C:\apps\current");
        assert_not_listed(&source, r"C:\apps\1.0");
    }

    #[test]
    fn subst_drive_onto_a_sync_root_is_checked() {
        let mut source = FakeSource::default();
        source
            .drive(r"S:\", DriveKind::Subst(ROOT.to_string()))
            .add(ROOT, DIR)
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
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");
        assert_not_listed(&source, r"C:\link");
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
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");
        assert_not_listed(&source, r"S:\");
    }

    #[test]
    fn missing_folder_in_a_sync_root_is_not_listed() {
        let source = FakeSource::default();
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\nope\a.txt"),
            ItemVerdict::Missing
        );
        assert_not_listed(&source, r"C:\Users\me\OneDrive\nope");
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
        assert_not_listed(&source, r"C:\other\Cloud");
        assert_not_listed(&source, r"C:\Users\me\OneDrive\j");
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
        assert_not_listed(&source, r"N:\");
        assert_not_listed(&source, r"\\srv\share");
        assert_eq!(
            skip.root_verdict(r"\\srv\share\"),
            ItemVerdict::RemoteSkipped
        );
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Photos");
        assert_not_listed(&source, r"C:\Users\me\OneDrive\Docs");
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
