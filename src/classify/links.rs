//! Link items: a junction or symbolic link named by an input line is judged by where it
//! leads. Resolved lazily, the first time an item asks, and cached per link path.

use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use super::{Classifier, INFO_CACHE_CAP, ItemVerdict, MAX_LINK_HOPS};
use crate::path::{normalize, split_parent};
use crate::source::{NOT_LOCAL, REPARSE_POINT};

impl Classifier<'_> {
    pub(super) fn link_verdict(&self, link: &str) -> ItemVerdict {
        let key = link.to_lowercase();
        let cached = self
            .link_items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .copied();
        if let Some(verdict) = cached {
            return verdict;
        }
        let verdict = self.resolve_link_item(link);
        let mut items = self
            .link_items
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if items.len() >= INFO_CACHE_CAP {
            items.clear();
        }
        items.insert(key, verdict);
        verdict
    }

    /// Judges a link item by where it leads, one hop at a time. Each hop reads the link's
    /// own reparse data (never following it), then judges the target's folder through the
    /// folder-info cache before reading the target's attributes, so a hop onto a network
    /// share stops before anything there is touched. No link target is listed.
    fn resolve_link_item(&self, link: &str) -> ItemVerdict {
        let mut from = link.to_string();
        let Some(mut raw) = self.read_link(&from) else {
            // Listed as a link, but its target can't be read: fail closed.
            return ItemVerdict::Missing;
        };
        for _ in 0..MAX_LINK_HOPS {
            let Some(target) = normalize(&raw, &from) else {
                return ItemVerdict::Missing;
            };
            let Some((parent, _)) = split_parent(&target) else {
                return self
                    .folder_state(&self.info(&target))
                    .unwrap_or(ItemVerdict::OnDisk);
            };
            if let Some(verdict) = self.folder_state(&self.info(parent)) {
                return verdict;
            }
            self.queries.fetch_add(1, Ordering::Relaxed);
            let Some(attrs) = self.source.attributes(&target) else {
                return ItemVerdict::Missing;
            };
            if attrs & NOT_LOCAL != 0 {
                return ItemVerdict::NotOnDisk;
            }
            if attrs & REPARSE_POINT == 0 {
                return ItemVerdict::OnDisk;
            }
            // Another link, or a reparse point that isn't one (a hydrated placeholder).
            match self.read_link(&target) {
                Some(next) => (raw, from) = (next, target),
                None => return ItemVerdict::OnDisk,
            }
        }
        ItemVerdict::Missing
    }

    pub(super) fn read_link(&self, path: &str) -> Option<String> {
        self.links.fetch_add(1, Ordering::Relaxed);
        self.source.link_target(path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ROOT, assert_not_listed, config, verdict};
    use super::super::{Config, RemoteMode};
    use super::*;
    use crate::source::fake::{DIR, FILE, FakeSource};
    use crate::source::{DriveKind, OFFLINE, RECALL_ON_DATA_ACCESS};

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
        // The sync root is listed, but never a link's target or the link itself.
        assert!(source.listed().contains(&ROOT.to_lowercase()));
        assert_not_listed(&source, r"C:\other");
        assert_not_listed(&source, r"C:\Users\me\OneDrive\j_off");
        assert_not_listed(&source, r"C:\Users\me\OneDrive\j_on");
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

    /// True when no call to the source read or opened anything on `\\srv`.
    fn server_untouched(source: &FakeSource) -> bool {
        source
            .queried()
            .iter()
            .chain(source.resolved().iter())
            .chain(source.listed().iter())
            .all(|path| !path.starts_with(r"\\srv"))
    }

    fn skip(roots: &[&str]) -> Config {
        Config {
            remote: RemoteMode::Skip,
            ..config(roots)
        }
    }

    #[test]
    fn link_items_to_a_network_share_follow_the_remote_mode_untouched() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\Users\me\OneDrive\j", r"\\srv\share\x")
            .file_link(r"C:\Users\me\OneDrive\f.txt", r"\\srv\share\x.txt");
        for name in ["j", "f.txt"] {
            let path = format!(r"{ROOT}\{name}");
            assert_eq!(
                verdict(&source, config(&[ROOT]), &path),
                ItemVerdict::OnDisk
            );
            assert_eq!(
                verdict(&source, skip(&[ROOT]), &path),
                ItemVerdict::RemoteSkipped
            );
        }
        assert!(server_untouched(&source), "{:?}", source.queried());
    }

    #[test]
    fn folder_links_to_a_network_share_are_never_read_through() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\Users\me\OneDrive\j", r"\\srv\share\x")
            .drive(r"S:\", DriveKind::Subst(r"\\srv\share".into()));
        let item = r"C:\Users\me\OneDrive\j\deep\a.txt";
        assert_eq!(verdict(&source, config(&[ROOT]), item), ItemVerdict::OnDisk);
        assert_eq!(
            verdict(&source, skip(&[ROOT]), item),
            ItemVerdict::RemoteSkipped
        );
        let all = Config {
            all_paths: true,
            ..skip(&[])
        };
        assert_eq!(
            verdict(&source, all, r"S:\a\b.txt"),
            ItemVerdict::RemoteSkipped
        );
        assert!(server_untouched(&source), "{:?}", source.queried());
        assert_not_listed(&source, r"S:\");
    }

    #[test]
    fn link_chains_are_followed_hop_by_hop() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\hop", r"\\srv\share\x")
            .file_link(r"C:\hop2.txt", r"C:\other\gone.txt")
            .add(r"C:\other\gone.txt", FILE | OFFLINE)
            .file_link(r"C:\Users\me\OneDrive\a", r"C:\hop")
            .file_link(r"C:\Users\me\OneDrive\b.txt", r"C:\hop2.txt");
        assert_eq!(
            verdict(&source, skip(&[ROOT]), r"C:\Users\me\OneDrive\a"),
            ItemVerdict::RemoteSkipped
        );
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\b.txt"),
            ItemVerdict::NotOnDisk
        );
        assert!(server_untouched(&source));
    }

    #[test]
    fn link_cycles_end_as_missing() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\Users\me\OneDrive\a", r"C:\Users\me\OneDrive\b")
            .link(r"C:\Users\me\OneDrive\b", r"C:\Users\me\OneDrive\a");
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\a"),
            ItemVerdict::Missing
        );
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\a\x.txt"),
            ItemVerdict::Missing
        );
    }

    #[test]
    fn links_no_item_names_are_never_resolved() {
        let mut source = FakeSource::default();
        source
            .link(r"C:\Users\me\OneDrive\j", r"C:\other\gone")
            .file_link(r"C:\Users\me\OneDrive\f.txt", r"C:\other\gone.txt")
            .add(r"C:\Users\me\OneDrive\plain.txt", FILE);
        assert_eq!(
            verdict(&source, config(&[ROOT]), r"C:\Users\me\OneDrive\plain.txt"),
            ItemVerdict::OnDisk
        );
        assert!(source.listed().contains(&ROOT.to_lowercase()));
        assert_not_listed(&source, r"C:\other");
        assert_not_listed(&source, r"C:\Users\me\OneDrive\j");
        assert_eq!(source.resolved(), Vec::<String>::new());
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
}
