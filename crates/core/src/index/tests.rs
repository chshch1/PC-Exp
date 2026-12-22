//! Tests of the index: shared helpers here, the tests by topic in the modules below.

use std::collections::HashMap;

use super::search::FORCE_FIRST_PASS;
use super::storage::MASK_BYTES;
use super::*;
use crate::fake::FakeFs;
use crate::index_query::{Clock, Query};
use crate::journal::Listed;

mod build {
//! Tests of building an index: walks, listings, refreshes and what is skipped.

use std::sync::atomic::Ordering;

use super::*;
use crate::fake::FakeFs;
use crate::fs::Fs;
use crate::index::storage::push_entry;
use crate::journal::{Journal, LISTED_ROOT, Listed};

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn builds_from_a_listing_with_the_same_rules_and_walks_the_rest() {
    const DIR: u32 = 0x10;
    let listing = vec![
        listed(LISTED_ROOT, "Users", DIR, 0),              // 0
        listed(LISTED_ROOT, "$Recycle.Bin", DIR | 0x6, 0), // 1
        listed(LISTED_ROOT, "pagefile.sys", 0x26, 4096),   // 2
        listed(0, "me", DIR, 0),                           // 3
        listed(1, "deleted.txt", 0x20, 1),                 // 4: in recycle bin, skipped
        listed(3, "proj", DIR, 0),                         // 5
        Listed {
            link: true,
            ..listed(3, "link", DIR | 0x400, 0) // 6
        },
        listed(3, "OneDrive-placeholder", DIR | 0x0040_0000, 0), // 7: cloud, entered (#827)
        // proj's children span several batches (3 per batch): recognizing target as a build
        // folder needs Cargo.toml.
        listed(5, "src", DIR, 0),              // 8
        listed(5, "target", DIR, 0),           // 9
        listed(5, "README.md", 0x20, 10),      // 10
        listed(5, "Cargo.toml", 0x20, 20),     // 11
        listed(6, "inside-link.txt", 0x20, 1), // 12
        listed(7, "cloud.txt", 0x20, 1),       // 13
        listed(8, "main.rs", 0x20, 30),        // 14
        listed(9, "debug", DIR, 0),            // 15
        listed(15, "arke.exe", 0x20, 1),       // 16
    ];
    let journal = crate::journal::FakeJournal::new(1);
    journal.set_listing(r"C:\", listing);
    let fs = FakeFs::new();
    // Only D:\ is walked; FakeFs has nothing for C:\, so anything there came from the listing.
    fs.insert_dir(r"D:\", vec![file("walked.txt")]);
    let build = |list: Lister| {
        Index::build_listed(
            fs.as_ref(),
            &[PathBuf::from(r"C:\"), PathBuf::from(r"D:\")],
            2,
            &AtomicBool::new(false),
            &BuildProgress::default(),
            &|| {},
            // Excluded folders are skipped in the listing too.
            &BuildRules {
                skip_build_dirs: true,
                excluded: vec![PathBuf::from(r"c:\users\me\proj\SRC")],
                ..BuildRules::default()
            },
            list,
        )
    };
    let j = Arc::clone(&journal);
    let index = build(&move |root, sink| j.list(root, sink));
    assert_eq!(
        all_paths(&index),
        [
            r"C:\",
            r"C:\$Recycle.Bin",
            r"C:\Users",
            r"C:\Users\me",
            r"C:\Users\me\OneDrive-placeholder",
            r"C:\Users\me\OneDrive-placeholder\cloud.txt",
            r"C:\Users\me\link",
            r"C:\Users\me\proj",
            r"C:\Users\me\proj\Cargo.toml",
            r"C:\Users\me\proj\README.md",
            r"C:\Users\me\proj\src",
            r"C:\Users\me\proj\target",
            r"C:\pagefile.sys",
            r"D:\",
            r"D:\walked.txt",
        ]
    );
    let hits = find(&index, "README", 1, true);
    assert_eq!((hits[0].size, hits[0].is_dir), (10, false));
    assert!(hits[0].modified.is_some());
    // System+hidden files are still marked hidden.
    assert!(find(&index, "pagefile", 1, false).is_empty());

    // Failure midway: partial additions removed and the root is walked instead (nothing to
    // walk for C:\ here, so only the root remains).
    let j = journal;
    let index = build(&move |root, sink| {
        let mut n = 0;
        j.list(root, &mut |batch| {
            n += 1;
            n < 3 && sink(batch)
        })
    });
    assert_eq!(all_paths(&index), [r"C:\", r"D:\", r"D:\walked.txt"]);
    // The name pool shrank too, so dedup never points into the removed span.
    let mut pool = Names::default();
    for name in [r"C:\", r"D:\", "walked.txt"] {
        push_entry(&mut pool, name);
    }
    assert_eq!(&*index.names, &*pool);
}

/// A NAS share's snapshots are each a full copy of the share: walking them never ends on a
/// share with many snapshots. They, the NAS recycle bin and thumbnail folders aren't entered.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn skips_nas_snapshots_recycle_bins_and_thumbnails() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"\\nas\share",
        vec![
            dir("docs"),
            dir("#snapshot"),
            dir("#recycle"),
            dir("@eaDir"),
        ],
    );
    fs.insert_dir(r"\\nas\share\docs", vec![file("plan.xlsx")]);
    fs.insert_dir(r"\\nas\share\#snapshot", vec![dir("GMT+08-2026.11.16")]);
    fs.insert_dir(
        r"\\nas\share\#snapshot\GMT+08-2026.11.16",
        vec![file("plan.xlsx")],
    );
    fs.insert_dir(r"\\nas\share\#recycle", vec![file("old-plan.xlsx")]);
    fs.insert_dir(r"\\nas\share\@eaDir", vec![file("plan.xlsx@SynoEAStream")]);
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"\\nas\share")],
        1,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    assert_eq!(
        all_paths(&index),
        [
            r"\\nas\share",
            r"\\nas\share\#recycle",
            r"\\nas\share\#snapshot",
            r"\\nas\share\@eaDir",
            r"\\nas\share\docs",
            r"\\nas\share\docs\plan.xlsx",
        ]
    );
}

/// Records which folders are listed.
struct Listings {
    fs: Arc<FakeFs>,
    listed: parking_lot::Mutex<Vec<String>>,
    /// Folders that can't be listed.
    failing: Vec<String>,
    /// Folders whose listing breaks off with an error after what it has.
    broken: Vec<String>,
}

impl Listings {
    fn new(fs: Arc<FakeFs>) -> Self {
        Self {
            fs,
            listed: parking_lot::Mutex::new(Vec::new()),
            failing: Vec::new(),
            broken: Vec::new(),
        }
    }
}

impl Fs for Listings {
    fn read_dir(&self, path: &Path) -> io::Result<crate::fs::DirIter> {
        let shown = path.display().to_string();
        self.listed.lock().push(shown.clone());
        if self.failing.contains(&shown) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let iter = self.fs.read_dir(path)?;
        if self.broken.contains(&shown) {
            let cut = std::iter::once(Err(io::Error::from(io::ErrorKind::ConnectionReset)));
            return Ok(Box::new(iter.chain(cut)));
        }
        Ok(iter)
    }
    fn stat(&self, path: &Path) -> io::Result<Entry> {
        self.fs.stat(path)
    }
    fn watch(&self, path: &Path, on_event: crate::fs::WatchCallback) -> io::Result<Box<dyn Send>> {
        self.fs.watch(path, on_event)
    }
    fn read(&self, path: &Path, max_len: u64) -> io::Result<Vec<u8>> {
        self.fs.read(path, max_len)
    }
    fn read_head(&self, path: &Path, len: u64) -> io::Result<Vec<u8>> {
        self.fs.read_head(path, len)
    }
}

/// A folder last changed at Unix second `secs`.
fn dir_at(name: &str, secs: u64) -> Entry {
    Entry::new(
        name,
        EntryKind::Dir,
        0,
        Some(UNIX_EPOCH + Duration::from_secs(secs)),
        0,
    )
}

/// The share used by the refresh tests. `later`: a file added to `changed` and to
/// `parent\deep` (their times move; `parent`'s own time doesn't), and a file in `same` grown
/// in place, which no folder time shows.
fn refresh_share(later: bool) -> Arc<FakeFs> {
    let share = REFRESH_SHARE;
    let fs = FakeFs::new();
    let moved = if later { 2_000 } else { 1_000 };
    fs.insert_dir(
        share,
        vec![
            dir_at("same", 1_000),
            dir_at("changed", moved),
            dir_at("parent", 1_000),
            dir_at("empty", 1_000),
        ],
    );
    fs.insert_dir(format!(r"{share}\parent"), vec![dir_at("deep", moved)]);
    let mut a = file("a.txt");
    a.size = if later { 99 } else { 1 };
    fs.insert_dir(format!(r"{share}\same"), vec![a]);
    let added = |name: &str| later.then(|| file(name));
    fs.insert_dir(
        format!(r"{share}\changed"),
        [Some(file("b.txt")), added("b2.txt")]
            .into_iter()
            .flatten()
            .collect(),
    );
    fs.insert_dir(
        format!(r"{share}\parent\deep"),
        [Some(file("d.txt")), added("d2.txt")]
            .into_iter()
            .flatten()
            .collect(),
    );
    fs.insert_dir(format!(r"{share}\empty"), vec![]);
    fs
}

const REFRESH_SHARE: &str = r"\\nas\s";

/// Builds (or with `old`, refreshes) through `fs`: the index, the folders listed (sorted)
/// and the progress.
fn walk_recorded(
    fs: &Listings,
    old: Option<(&Index, &[PathBuf])>,
) -> (Index, Vec<String>, BuildProgress) {
    let progress = BuildProgress::default();
    let cancel = AtomicBool::new(false);
    let rules = BuildRules::default();
    let index = match old {
        Some((old, relist)) => {
            Index::refresh(fs, old, relist, 2, &cancel, &progress, &|| {}, &rules)
        }
        None => Index::build(
            fs,
            &[PathBuf::from(REFRESH_SHARE)],
            2,
            &cancel,
            &progress,
            &|| {},
            false,
        ),
    };
    let mut listed = std::mem::take(&mut *fs.listed.lock());
    listed.sort();
    (index, listed, progress)
}

fn at(rel: &str) -> String {
    format!(r"{REFRESH_SHARE}{rel}")
}

/// A rewalk lists again only what may have changed: every folder with subfolders, folders
/// whose time changed, and empty ones (a folder that couldn't be listed looks empty). A
/// bottom-level folder with the same time keeps what the last walk found.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn refresh_lists_only_folders_that_may_have_changed() {
    let (old, listed, _) = walk_recorded(&Listings::new(refresh_share(false)), None);
    assert_eq!(listed.len(), 6);
    let (new, listed, progress) =
        walk_recorded(&Listings::new(refresh_share(true)), Some((&old, &[])));
    assert_eq!(
        listed,
        [
            at(""),
            at(r"\changed"),
            at(r"\empty"),
            at(r"\parent"),
            at(r"\parent\deep"),
        ]
    );
    assert_eq!(progress.reused.load(Ordering::Relaxed), 1);
    let (fresh, _, _) = walk_recorded(&Listings::new(refresh_share(true)), None);
    assert_eq!(all_paths(&new), all_paths(&fresh));
    let size_of =
        |index: &Index, name: &str| find(index, name, 1, true).first().map(|hit| hit.size);
    assert_eq!(size_of(&new, "a.txt"), Some(1), "taken over as it was");
    assert_eq!(size_of(&fresh, "a.txt"), Some(99));
}

/// A folder whose listing broke off partway isn't trusted to be skipped next time; neither
/// are folders changes were seen in, folders that are reparse points (DFS links, which may
/// never change their time) or folders changed close to the last walk (the server's clock
/// may be off).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn refresh_lists_again_what_it_cannot_trust() {
    let mut first = Listings::new(refresh_share(false));
    first.broken = vec![at(r"\same")];
    let (old, _, _) = walk_recorded(&first, None);
    let (_, listed, _) = walk_recorded(&Listings::new(refresh_share(false)), Some((&old, &[])));
    assert!(
        listed.contains(&at(r"\same")),
        "listing broke off last time"
    );

    let (old, _, _) = walk_recorded(&Listings::new(refresh_share(false)), None);
    let touched = [PathBuf::from(at(r"\same"))];
    let (_, listed, _) =
        walk_recorded(&Listings::new(refresh_share(false)), Some((&old, &touched)));
    assert!(listed.contains(&at(r"\same")), "changes were seen there");

    let one_folder = |attributes: u32| {
        let fs = FakeFs::new();
        let same = Entry {
            attributes,
            ..dir_at("same", 1_000)
        };
        fs.insert_dir(REFRESH_SHARE, vec![same]);
        fs.insert_dir(at(r"\same"), vec![file("a.txt")]);
        fs
    };
    let (old, _, _) = walk_recorded(&Listings::new(one_folder(0)), None);
    let (_, listed, _) = walk_recorded(&Listings::new(one_folder(0)), Some((&old, &[])));
    assert!(
        !listed.contains(&at(r"\same")),
        "a plain folder is taken over"
    );
    let (_, listed, _) = walk_recorded(&Listings::new(one_folder(0x400)), Some((&old, &[])));
    assert!(listed.contains(&at(r"\same")), "a reparse point");

    let recent = UNIX_EPOCH.elapsed().unwrap().as_secs() - 60;
    let near = FakeFs::new();
    near.insert_dir(REFRESH_SHARE, vec![dir_at("same", recent)]);
    near.insert_dir(at(r"\same"), vec![file("a.txt")]);
    let (old, _, _) = walk_recorded(&Listings::new(Arc::clone(&near)), None);
    let (_, listed, _) = walk_recorded(&Listings::new(near), Some((&old, &[])));
    assert!(
        listed.contains(&at(r"\same")),
        "changed just before the walk"
    );
}

/// A folder that can't be listed during a refresh keeps what the last walk found below it;
/// a root that can't be listed (the share is offline) is reported, so the caller keeps the
/// index it has.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn refresh_keeps_what_it_cannot_list() {
    let (old, _, _) = walk_recorded(&Listings::new(refresh_share(false)), None);
    let mut offline = Listings::new(refresh_share(true));
    offline.failing = vec![at(r"\parent")];
    let (new, _, progress) = walk_recorded(&offline, Some((&old, &[])));
    assert!(!Index::roots_failed(&progress));
    assert!(all_paths(&new).contains(&at(r"\parent\deep\d.txt")));

    let mut down = Listings::new(refresh_share(true));
    down.failing = vec![at("")];
    let (_, _, progress) = walk_recorded(&down, Some((&old, &[])));
    assert!(Index::roots_failed(&progress));
}

/// While a first build runs, a copy of it is published only once it has grown by a quarter,
/// so copies don't pile up.
#[test]
fn partial_copies_wait_for_the_walk_to_grow() {
    let progress = BuildProgress::default();
    progress.want_partial.store(true, Ordering::Relaxed);
    let mut index = Index::default();
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    for i in 0..100 {
        index.push(root, &format!("f{i}"), 0, 1, 0);
    }
    let mut last = None;
    index.publish_partial(&progress, &mut last);
    assert_eq!(progress.partial.lock().as_ref().map(|p| p.len()), Some(101));
    for i in 0..10 {
        index.push(root, &format!("g{i}"), 0, 1, 0);
    }
    std::thread::sleep(Duration::from_millis(30));
    index.publish_partial(&progress, &mut last);
    assert_eq!(progress.partial.lock().as_ref().map(|p| p.len()), Some(101));
    for i in 0..20 {
        index.push(root, &format!("h{i}"), 0, 1, 0);
    }
    std::thread::sleep(Duration::from_millis(30));
    index.publish_partial(&progress, &mut last);
    assert_eq!(progress.partial.lock().as_ref().map(|p| p.len()), Some(131));
}

/// A cloud placeholder file is marked in the index (the pruned bit, which otherwise only
/// folders carry) and stays marked through a save and load, a refresh (a folder taken over and
/// one listed again) and a merge of changes; a change seen since says what it is now, also
/// in the delta.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn cloud_placeholders_survive_save_refresh_and_merge() {
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    let fs = FakeFs::new();
    let then = Some(UNIX_EPOCH + Duration::from_secs(1_000));
    let cloud = |name: &str| Entry {
        attributes: RECALL_ON_DATA_ACCESS,
        ..file(name)
    };
    fs.insert_dir(
        r"C:\",
        vec![
            Entry {
                modified: then,
                ..dir("kept")
            },
            dir("listed"),
            file("plain.txt"),
        ],
    );
    fs.insert_dir(r"C:\kept", vec![cloud("a.txt"), file("b.txt")]);
    fs.insert_dir(r"C:\listed", vec![cloud("c.txt")]);
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let cancel = AtomicBool::new(false);
    let clouds = |index: &Index, delta: Option<&Delta>| -> Vec<String> {
        let (items, unindexed) =
            collect_under(index, Path::new(r"C:\"), delta, false, &cancel).unwrap();
        assert!(unindexed.is_empty(), "a placeholder isn't a pruned folder");
        let mut out: Vec<String> = items
            .into_iter()
            .filter(|(_, entry)| entry.is_cloud_placeholder())
            .map(|(rel, _)| rel)
            .collect();
        out.sort();
        out
    };
    let none = None;
    let before = [r"kept\a.txt", r"listed\c.txt"];
    assert_eq!(clouds(&index, none), before);

    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    let loaded = Index::read_from(&mut bytes.as_slice()).unwrap();
    assert_eq!(clouds(&loaded, none), before, "saved and loaded");

    let progress = BuildProgress::default();
    let refreshed = Index::refresh(
        fs.as_ref(),
        &loaded,
        &[],
        2,
        &cancel,
        &progress,
        &|| {},
        &BuildRules::default(),
    );
    assert_eq!(
        progress.reused.load(Ordering::Relaxed),
        1,
        "kept was taken over"
    );
    assert_eq!(clouds(&refreshed, none), before, "refreshed");

    // Downloaded since, and another one freed up.
    let changes: Changes = vec![
        (
            PathBuf::from(r"C:\kept\a.txt"),
            Some(Seen::of(&file("a.txt"))),
        ),
        (
            PathBuf::from(r"C:\kept\b.txt"),
            Some(Seen::of(&cloud("b.txt"))),
        ),
    ];
    let (refreshed, delta) = with_changes(refreshed, &changes);
    let after = [r"kept\b.txt", r"listed\c.txt"];
    assert_eq!(clouds(&refreshed, Some(&delta)), after, "with the changes");
    let merged = refreshed
        .merged(Some(&delta), None, &BuildRules::default(), &cancel)
        .unwrap()
        .index;
    assert_eq!(clouds(&merged, none), after, "changes merged");
}

/// OneDrive and Dropbox folders are cloud placeholders. Built from the MFT listing, which
/// fetches nothing from the cloud, the index goes into them and finds what is in them by name,
/// online-only files included; a walk still doesn't go into them. One the listing has nothing in
/// (an older service, or a folder the cloud hasn't filled in yet) stays a folder the index has
/// no contents for, so what needs them walks it as before (#827).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn listing_goes_into_cloud_placeholder_folders() {
    const DIR: u32 = 0x10;
    const REPARSE: u32 = 0x400;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    let cloud_dir = DIR | REPARSE | RECALL_ON_DATA_ACCESS;
    let online_only = 0x20 | REPARSE | RECALL_ON_DATA_ACCESS;
    let listing = vec![
        listed(LISTED_ROOT, "OneDrive", cloud_dir, 0), // 0
        listed(LISTED_ROOT, "Unfilled", DIR | REPARSE | RECALL_ON_OPEN, 0), // 1: nothing inside
        listed(0, "Reports", cloud_dir, 0),            // 2
        listed(0, "budget.xlsx", online_only, 4096),   // 3
        listed(2, "q3-summary.docx", online_only, 2048), // 4
    ];
    let journal = crate::journal::FakeJournal::new(1);
    journal.set_listing(r"C:\", listing);
    let fs = FakeFs::new();
    let cloud = |name: &str, kind, attributes| Entry::new(name, kind, 0, None, attributes);
    fs.insert_dir(
        r"C:\",
        vec![
            cloud("OneDrive", EntryKind::Dir, cloud_dir),
            cloud("Unfilled", EntryKind::Dir, DIR | REPARSE | RECALL_ON_OPEN),
        ],
    );
    fs.insert_dir(
        r"C:\OneDrive",
        vec![
            cloud("Reports", EntryKind::Dir, cloud_dir),
            cloud("budget.xlsx", EntryKind::File, online_only),
        ],
    );
    fs.insert_dir(
        r"C:\OneDrive\Reports",
        vec![cloud("q3-summary.docx", EntryKind::File, online_only)],
    );
    let roots = [PathBuf::from(r"C:\")];
    let cancel = AtomicBool::new(false);
    let j = Arc::clone(&journal);
    let index = Index::build_listed(
        fs.as_ref(),
        &roots,
        2,
        &cancel,
        &BuildProgress::default(),
        &|| {},
        &BuildRules::default(),
        &move |root, sink| j.list(root, sink),
    );
    assert_eq!(
        paths(&find(&index, "q3-summary", 5, false)),
        [r"C:\OneDrive\Reports\q3-summary.docx"]
    );
    assert_eq!(
        paths(&find(&index, "budget", 5, false)),
        [r"C:\OneDrive\budget.xlsx"]
    );
    let (items, unindexed) =
        collect_under(&index, Path::new(r"C:\"), None, false, &cancel).unwrap();
    assert_eq!(unindexed, ["Unfilled"]);
    let mut clouds: Vec<String> = items
        .into_iter()
        .filter(|(_, entry)| entry.kind == EntryKind::File && entry.is_cloud_placeholder())
        .map(|(rel, _)| rel)
        .collect();
    clouds.sort();
    assert_eq!(
        clouds,
        [r"OneDrive\Reports\q3-summary.docx", r"OneDrive\budget.xlsx"]
    );

    // A walk lists the folders, not what is in them.
    let walked = Index::build(
        fs.as_ref(),
        &roots,
        2,
        &cancel,
        &BuildProgress::default(),
        &|| {},
        false,
    );
    assert!(find(&walked, "q3-summary", 5, false).is_empty());
    assert_eq!(
        paths(&find(&walked, "OneDrive", 5, false)),
        [r"C:\OneDrive"]
    );
}

/// A single snapshot can show up outside the snapshot folder (a link on the server, which a
/// share shows as a plain folder, or Windows previous versions), and ZFS and snapper keep
/// theirs in folders of their own: none of them are entered. Folders that only look a bit like
/// one still are.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn snapshots_are_skipped_wherever_they_appear() {
    let fs = FakeFs::new();
    let snapshots = [
        "GMT+08-2026.10.13-08.00.02",
        "@GMT-2026.10.13-00.00.00",
        "gmt+05:30-2026.10.13-08.00.02",
        ".zfs",
        ".snapshots",
        "#Snapshot",
    ];
    let lookalikes = ["GMT+0", "GMT-2026", "gmt+08-2026.10.13", "snapshot"];
    fs.insert_dir(
        r"\\nas\share",
        snapshots
            .iter()
            .chain(&lookalikes)
            .map(|name| dir(name))
            .collect(),
    );
    for name in snapshots.iter().chain(&lookalikes) {
        fs.insert_dir(format!(r"\\nas\share\{name}"), vec![file("plan.xlsx")]);
    }
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"\\nas\share")],
        4,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let walked: Vec<String> = all_paths(&index)
        .into_iter()
        .filter_map(|p| p.strip_suffix(r"\plan.xlsx").map(str::to_owned))
        .collect();
    let mut expected: Vec<String> = lookalikes
        .iter()
        .map(|name| format!(r"\\nas\share\{name}"))
        .collect();
    expected.sort();
    assert_eq!(walked, expected);
    for name in snapshots {
        assert!(is_skipped_dir(&name.to_lowercase()), "{name}");
    }
}

/// A file in a share's previous version (#1125): its path has Windows' `@GMT-` token, without
/// a zone; a folder named like a Synology snapshot or a look-alike isn't one.
#[test]
#[cfg_attr(not(windows), ignore = "UNC paths")]
fn previous_versions_are_told_by_their_gmt_folder() {
    use crate::index::in_previous_version;
    use std::path::Path;
    assert!(in_previous_version(Path::new(
        r"\\nas\share\@GMT-2026.12.01-10.00.00\docs\plan.pdf"
    )));
    assert!(in_previous_version(Path::new(
        r"\\nas\share\docs\@gmt-2026.12.01-10.00.00\plan.pdf"
    )));
    for not in [
        r"\\nas\share\docs\plan.pdf",
        r"\\nas\share\GMT+08-2026.10.13-08.00.02\plan.pdf",
        r"\\nas\share\@GMT-2026\plan.pdf",
        r"C:\notes\@GMT-plan.pdf",
    ] {
        assert!(!in_previous_version(Path::new(not)), "{not}");
    }
}

/// With a limit, the walk stops entering folders once the index is that big, so a huge share
/// can't keep growing the index for hours.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn stops_walking_at_the_item_limit() {
    let fs = FakeFs::new();
    let folders: Vec<Entry> = (0..20).map(|i| dir(&format!("d{i:02}"))).collect();
    fs.insert_dir(r"\\nas\big", folders);
    for i in 0..20 {
        fs.insert_dir(
            format!(r"\\nas\big\d{i:02}"),
            (0..10).map(|j| file(&format!("f{j}.txt"))).collect(),
        );
    }
    let build = |max_items| {
        Index::build_listed(
            fs.as_ref(),
            &[PathBuf::from(r"\\nas\big")],
            1,
            &AtomicBool::new(false),
            &BuildProgress::default(),
            &|| {},
            &BuildRules {
                max_items,
                ..BuildRules::default()
            },
            &|_, _| Err(io::ErrorKind::Unsupported.into()),
        )
    };
    assert_eq!(build(None).len(), 1 + 20 + 200);
    let capped = build(Some(50)).len();
    // One folder's contents may land after the limit is reached, nothing more.
    assert!((50..=50 + 10).contains(&capped), "{capped} items");
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn builds_without_entering_links_or_recycle_bin() {
    let index = sample();
    let all = find(&index, "report", 50, true);
    let found = paths(&all);
    assert!(
        found.contains(&r"C:\Users\me\Documents\report.docx".to_string()),
        "{found:?}"
    );
    assert!(found.contains(&r"C:\Users\me\Pictures\report-cover.png".to_string()));
    // Neither the recycle bin nor links are entered.
    assert!(!found.iter().any(|p| p.contains("deleted-report")));
    assert!(find(&index, "inside-link", 10, true).is_empty());
    // But the recycle bin and links are still items themselves.
    assert_eq!(
        paths(&find(&index, "link", 10, true)),
        [r"C:\Users\me\link"]
    );
}

/// A build grows its columns by half, not double; a rebuild sets aside about what the index
/// it replaces used and never grows. Only an index kept in memory is shrunk.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn builds_set_aside_little_more_than_they_use() {
    let fs = FakeFs::new();
    let folders: Vec<_> = (0..40).map(|i| dir(&format!("folder {i}"))).collect();
    fs.insert_dir(r"C:\", folders);
    for i in 0..40 {
        let files: Vec<_> = (0..500).map(|j| file(&format!("f{i}-{j}.txt"))).collect();
        fs.insert_dir(format!(r"C:\folder {i}"), files);
    }
    let build = |progress: &BuildProgress| {
        Index::build(
            fs.as_ref(),
            &[PathBuf::from(r"C:\")],
            2,
            &AtomicBool::new(false),
            progress,
            &|| {},
            false,
        )
    };
    let first = build(&BuildProgress::default());
    let items = first.len();
    assert_eq!(items, 1 + 40 + 40 * 500);
    let capacity = first.nodes.heap_capacity();
    assert!(
        capacity >= items && capacity <= items + items / 2 + 4096,
        "{capacity} for {items}"
    );

    let progress = BuildProgress::default();
    progress.expected.0.store(items, Ordering::Relaxed);
    progress
        .expected
        .1
        .store(first.name_bytes(), Ordering::Relaxed);
    let mut again = build(&progress);
    assert_eq!(again.len(), items);
    assert_eq!(again.nodes.heap_capacity(), items + items / 16);
    let names = first.name_bytes();
    assert_eq!(again.names.heap_capacity(), names + names / 16);

    again.shrink_to_fit();
    assert_eq!(again.nodes.heap_capacity(), items);
    assert_eq!(again.names.heap_capacity(), names);
    assert_eq!(
        paths(&find(&again, "f39-499", 10, false)),
        [r"C:\folder 39\f39-499.txt"]
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn skips_watch_events_outside_or_in_system_folders() {
    let roots = [PathBuf::from(r"C:\")];
    assert!(is_indexable(&roots, Path::new(r"C:\Users\me\a.txt")));
    assert!(!is_indexable(
        &roots,
        Path::new(r"C:\$Recycle.Bin\S-1\$R1.txt")
    ));
    assert!(!is_indexable(&roots, Path::new(r"D:\a.txt")));
}

/// #1242: a walk that grows past its memory budget stops there and says so; within it, the same
/// walk is whole.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_walk_stops_at_its_memory_budget() {
    let fs = FakeFs::new();
    let folders: Vec<_> = (0..200).map(|i| dir(&format!("folder {i}"))).collect();
    fs.insert_dir(r"C:\", folders);
    for i in 0..200 {
        let files: Vec<_> = (0..200).map(|j| file(&format!("f{i}-{j}.txt"))).collect();
        fs.insert_dir(format!(r"C:\folder {i}"), files);
    }
    let build = |budget: usize| {
        let progress = BuildProgress::default();
        progress.memory_budget.store(budget, Ordering::Relaxed);
        let index = Index::build(
            fs.as_ref(),
            &[PathBuf::from(r"C:\")],
            2,
            &AtomicBool::new(false),
            &progress,
            &|| {},
            false,
        );
        (index.len(), progress.over_budget.load(Ordering::Relaxed))
    };
    let whole = 1 + 200 + 200 * 200;
    assert_eq!(build(0), (whole, false), "no budget");
    assert_eq!(build(1 << 30), (whole, false), "within it");
    let (items, over) = build(64 * 1024);
    assert!(over, "past it");
    assert!(items < whole / 4, "stopped early: {items}");
}

/// #1242: a whole-volume listing past the budget stops reading, and the volume isn't walked
/// instead.
#[test]
fn a_listing_stops_at_its_memory_budget_and_isnt_walked_instead() {
    const DIR: u32 = 0x10;
    let mut listing = Vec::new();
    for i in 0..200u32 {
        listing.push(listed(LISTED_ROOT, &format!("folder {i}"), DIR, 0));
    }
    for i in 0..200u32 {
        for j in 0..200 {
            listing.push(listed(i, &format!("f{i}-{j}.txt"), 0x20, 1));
        }
    }
    let journal = crate::journal::FakeJournal::new(1);
    journal.set_listing(r"C:\", listing);
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\", vec![file("walked.txt")]);
    let progress = BuildProgress::default();
    progress.memory_budget.store(64 * 1024, Ordering::Relaxed);
    let j = Arc::clone(&journal);
    let index = Index::build_listed(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &progress,
        &|| {},
        &BuildRules::default(),
        &move |root, sink| j.list(root, sink),
    );
    assert!(progress.over_budget.load(Ordering::Relaxed));
    assert_eq!(fs.read_dir_calls(), 0, "not walked instead");
    assert!(index.len() < 1 + 200 * 201, "{}", index.len());
}

/// #1242: a rebuild may use half of what is free, and at most eight times the index it replaces
/// (2 GB at least).
#[test]
fn a_rebuild_budget_follows_free_memory_and_the_index_it_replaces() {
    const GB: usize = 1 << 30;
    let budget = super::super::budget_from;
    // A first build: half of what is free.
    assert_eq!(budget(20 * GB, 0), 10 * GB);
    // A rebuild: at most 8 times the index it replaces, 2 GB at least.
    assert_eq!(budget(20 * GB, 400 << 20), 3200 << 20);
    assert_eq!(budget(20 * GB, 1 << 20), 2 * GB);
    // Never past half of what is free.
    assert_eq!(budget(2 * GB, 400 << 20), GB);
    // Free memory unknown: no limit.
    assert_eq!(budget(0, 400 << 20), 0);
}

/// #1329: roots on a hard disk get a lane of their own, one per physical disk (two partitions of
/// one disk share it), listed by one thread; the rest share the walk's threads.
#[test]
fn hard_disks_get_one_lane_and_one_thread_each() {
    use super::super::build::{SHARED_LANE, lane_threads, plan_lanes};
    let seeking = |disk: &str| RootDrive::Seeking(disk.into());
    let drives = [
        seeking("disk1"),
        RootDrive::Parallel,
        seeking("disk2"),
        seeking("disk1"),
    ];
    // A fifth root past the drives given counts as one without a seek penalty.
    let (lanes, disks) = plan_lanes(&drives, 5);
    assert_eq!(lanes, [1, SHARED_LANE, 2, 1, SHARED_LANE]);
    assert_eq!(disks, ["disk1", "disk2"]);
    // No drives known (tests, network locations): everything shares the threads, as before.
    assert_eq!(plan_lanes(&[], 3), (vec![SHARED_LANE; 3], Vec::new()));
    assert_eq!(lane_threads(SHARED_LANE, 8), 8);
    assert_eq!(lane_threads(SHARED_LANE, 0), 1);
    assert_eq!(lane_threads(1, 8), 1);
    assert_eq!(lane_threads(2, 1), 1);
}

/// Records the folders listed under the roots on one disk, in order, and the most of them listed
/// at once.
struct OneDisk {
    fs: Arc<FakeFs>,
    /// The roots on the disk.
    roots: Vec<&'static str>,
    listed: parking_lot::Mutex<Vec<String>>,
    now: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

impl Fs for OneDisk {
    fn read_dir(&self, path: &Path) -> io::Result<crate::fs::DirIter> {
        let shown = path.display().to_string();
        if !self.roots.iter().any(|root| shown.starts_with(root)) {
            return self.fs.read_dir(path);
        }
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        self.listed.lock().push(shown);
        // Long enough for a second listing on the disk to overlap this one if it could.
        std::thread::sleep(Duration::from_millis(3));
        let listed = self.fs.read_dir(path);
        self.now.fetch_sub(1, Ordering::SeqCst);
        listed
    }
    fn stat(&self, path: &Path) -> io::Result<Entry> {
        self.fs.stat(path)
    }
    fn watch(&self, path: &Path, on_event: crate::fs::WatchCallback) -> io::Result<Box<dyn Send>> {
        self.fs.watch(path, on_event)
    }
    fn read(&self, path: &Path, max_len: u64) -> io::Result<Vec<u8>> {
        self.fs.read(path, max_len)
    }
    fn read_head(&self, path: &Path, len: u64) -> io::Result<Vec<u8>> {
        self.fs.read_head(path, len)
    }
}

/// #1329: two partitions of one hard disk are walked by one thread, one folder at a time, depth
/// first and one partition after the other, while an SSD and another hard disk go on beside them;
/// the index is the same as when every drive shares the threads.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_hard_disk_is_walked_one_folder_at_a_time_depth_first() {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\", vec![dir("ssd"), file("c.txt")]);
    fs.insert_dir(r"C:\ssd", vec![file("s.txt")]);
    fs.insert_dir(r"D:\", vec![dir("x"), dir("y"), file("d.txt")]);
    fs.insert_dir(r"D:\x", vec![dir("x1"), dir("x2")]);
    fs.insert_dir(r"D:\x\x1", vec![file("x1.txt")]);
    fs.insert_dir(r"D:\x\x2", vec![file("x2.txt")]);
    fs.insert_dir(r"D:\y", vec![file("y.txt")]);
    fs.insert_dir(r"E:\", vec![dir("z")]);
    fs.insert_dir(r"E:\z", vec![file("z.txt")]);
    fs.insert_dir(r"F:\", vec![dir("w")]);
    fs.insert_dir(r"F:\w", vec![file("w.txt")]);
    let roots: Vec<PathBuf> = [r"C:\", r"D:\", r"E:\", r"F:\"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let disk = OneDisk {
        fs: Arc::clone(&fs),
        roots: vec![r"D:\", r"E:\"],
        listed: parking_lot::Mutex::new(Vec::new()),
        now: std::sync::atomic::AtomicUsize::new(0),
        most: std::sync::atomic::AtomicUsize::new(0),
    };
    let drives = [
        RootDrive::Parallel,
        RootDrive::Seeking("disk1".into()),
        RootDrive::Seeking("disk1".into()),
        RootDrive::Seeking("disk2".into()),
    ];
    let build = |drives: &[RootDrive]| {
        Index::build_on_drives(
            &disk,
            &roots,
            drives,
            4,
            &AtomicBool::new(false),
            &BuildProgress::default(),
            &|| {},
            &BuildRules::default(),
            &|_, _| Err(io::ErrorKind::Unsupported.into()),
            None,
        )
    };
    let on_drives = build(&drives);
    assert_eq!(
        *disk.listed.lock(),
        [
            r"D:\", r"D:\x", r"D:\x\x1", r"D:\x\x2", r"D:\y", r"E:\", r"E:\z",
        ]
    );
    assert_eq!(
        disk.most.load(Ordering::SeqCst),
        1,
        "one folder of the disk at a time"
    );
    let shared = build(&[]);
    assert_eq!(all_paths(&on_drives), all_paths(&shared));
    assert_eq!(all_paths(&on_drives).len(), 19);
}

}

mod delta {
//! Tests of the delta over an installed index and of merging it into the index.

use super::*;
use crate::fake::FakeFs;
use crate::fs::Fs;

/// Items made and taken out again leave nothing once the delta is compacted.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_compacted_delta_gives_its_room_back() {
    let seen = Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 1,
        modified: 0,
    };
    let (_, mut delta) = with_changes(sample(), &[]);
    for i in 0..20_000 {
        let path = PathBuf::from(format!(r"C:\Users\me\out{i}.o"));
        delta.record(&path, Some(&seen));
        delta.record(&path, None);
    }
    delta.record(Path::new(r"C:\Users\me\later.txt"), Some(&seen));
    assert_eq!(delta.dead_len(), 20_000);
    let compact = delta.compacted();
    assert_eq!(compact.len(), 1);
    assert!(
        compact.heap_bytes() < delta.heap_bytes() / 4,
        "{} / {}",
        compact.heap_bytes(),
        delta.heap_bytes()
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_delta_adds_and_removes_after_the_build() {
    let file = Some(Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 5,
        modified: 0,
    });
    let (index, mut delta) = with_changes(sample(), &[]);
    delta.record(Path::new(r"C:\Users\me\new-report.md"), file.as_ref());
    delta.record(Path::new(r"C:\Users\me\Documents\report.docx"), None);
    let found = paths(&find_with(&index, &delta, "report", 50, false));
    assert!(found.contains(&r"C:\Users\me\new-report.md".to_string()));
    assert!(!found.contains(&r"C:\Users\me\Documents\report.docx".to_string()));
    // Back again: no longer removed, and not duplicated.
    delta.record(
        Path::new(r"C:\Users\me\Documents\report.docx"),
        file.as_ref(),
    );
    let found = paths(&find_with(&index, &delta, "report", 50, false));
    assert_eq!(
        found
            .iter()
            .filter(|p| p.ends_with(r"Documents\report.docx"))
            .count(),
        1
    );
    // Folder gone: everything under it is gone.
    delta.record(Path::new(r"C:\Users\me\Pictures"), None);
    let found = paths(&find_with(&index, &delta, "cover", 50, false));
    assert!(found.is_empty(), "{found:?}");
    // The folder condition applies to new items too.
    let found = paths(&find_with(&index, &delta, r"me\new", 50, false));
    assert_eq!(found, [r"C:\Users\me\new-report.md"]);
    assert!(find_with(&index, &delta, r"docs\new", 50, false).is_empty());
}

/// Folding the delta into the index gives what a fresh walk would: new files and moved-in
/// folders appear, deleted files and folders (and everything below) go, changed files get
/// their new size, a case-only rename takes the new name. A change inside a folder the index
/// skips isn't recorded at all.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn merging_the_delta_matches_a_fresh_walk() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\docs",
        vec![file("a.txt"), file("b.txt"), file("Case.md")],
    );
    fs.insert_dir(r"C:\old\deep", vec![file("y.txt")]);
    fs.add_file(Path::new(r"C:\old"), "x.txt", 1);
    fs.insert_dir(r"C:\proj\node_modules", vec![file("lib.js")]);
    let walk = |fs: &FakeFs| {
        Index::build(
            fs,
            &[PathBuf::from(r"C:\")],
            2,
            &AtomicBool::new(false),
            &BuildProgress::default(),
            &|| {},
            true,
        )
    };
    let (base, mut delta) = with_changes(walk(&fs), &[]);
    // As the index service records a change: an item found under another spelling only in
    // letter case is the same item, renamed; under another name (a short one), the old one goes.
    let mut record = |path: &str, fs: &FakeFs| {
        let mut path = PathBuf::from(path);
        if let Some(listed) = fs.listed_name(&path) {
            let old = path.file_name().map(|n| n.to_string_lossy().into_owned());
            if !old.is_some_and(|old| eq_ignore_case(&old, &listed)) {
                delta.record(&path, None);
            }
            path.set_file_name(listed);
        }
        let seen = fs.stat(&path).ok().map(|e| Seen::of(&e));
        delta.record(&path, seen.as_ref())
    };
    // A file inside a folder recorded before the folder was deleted: gone with it.
    record(r"C:\old\deep\y.txt", &fs);
    fs.remove(Path::new(r"C:\"), "old");
    record(r"C:\old", &fs);
    fs.add_file(Path::new(r"C:\docs"), "c.txt", 7);
    record(r"C:\docs\c.txt", &fs);
    fs.remove(Path::new(r"C:\docs"), "a.txt");
    record(r"C:\docs\a.txt", &fs);
    fs.add_file(Path::new(r"C:\docs"), "b.txt", 99);
    record(r"C:\docs\b.txt", &fs);
    fs.remove(Path::new(r"C:\docs"), "Case.md");
    fs.add_file(Path::new(r"C:\docs"), "case.md", 1);
    record(r"C:\docs\Case.md", &fs);
    record(r"C:\docs\case.md", &fs);
    // Moved in: the folder and its contents (as record_tree does), deepest last.
    fs.insert_dir(r"C:\moved\sub", vec![file("deep-report.txt")]);
    fs.add_file(Path::new(r"C:\moved"), "report.txt", 3);
    for p in [
        r"C:\moved",
        r"C:\moved\report.txt",
        r"C:\moved\sub",
        r"C:\moved\sub\deep-report.txt",
    ] {
        record(p, &fs);
    }
    // Inside a folder the index skips: not recorded.
    fs.add_file(Path::new(r"C:\proj\node_modules"), "new.js", 1);
    assert_eq!(
        record(r"C:\proj\node_modules\new.js", &fs),
        Recorded::Nothing
    );

    let merged = base
        .merged(
            Some(&delta),
            None,
            &BuildRules {
                skip_build_dirs: true,
                ..BuildRules::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(merged.unplaced.is_empty(), "{:?}", merged.unplaced);
    let fresh = walk(&fs);
    assert_eq!(all_paths(&merged.index), all_paths(&fresh));
    let sizes = |index: &Index| {
        let mut v: Vec<(String, u64)> = (0..index.len())
            .map(|i| (index.path_of(i as u32).display().to_string(), index.size(i)))
            .collect();
        v.sort();
        v
    };
    assert_eq!(sizes(&merged.index), sizes(&fresh));
    assert!(merged.index.built_at > base.built_at, "sorts as newer");
    // Still searchable, and parents still come before children (folder sizes rely on it).
    assert_eq!(
        paths(&find(&merged.index, "deep-report", 5, false)),
        [r"C:\moved\sub\deep-report.txt"]
    );
    for (i, node) in merged.index.nodes.iter().enumerate() {
        assert!(node.parent() == NO_PARENT || (node.parent() as usize) < i);
    }
    // Round trip through the saved format.
    let mut bytes = Vec::new();
    merged.index.write_to(&mut bytes).unwrap();
    let back = Index::read_from(&mut bytes.as_slice()).unwrap();
    assert_eq!(all_paths(&back), all_paths(&fresh));
}

/// A merge goes by the bits taken when it started: a folder changed after that (taken out of
/// the main index, its copy only in a later delta) keeps what is inside it.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_merge_goes_by_the_bits_it_started_with() {
    let (index, delta) = with_changes(sample(), &[]);
    let bits = index.gone_bits();
    let mut later = delta.clone();
    later.record(
        Path::new(r"C:\Users\me\Documents"),
        Some(&Seen {
            is_dir: true,
            hidden: false,
            cloud: false,
            attrs: 0,
            size: 0,
            modified: 5,
        }),
    );
    let merged = index
        .merged(
            Some(&delta),
            Some(bits.as_slice()),
            &BuildRules::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(
        paths(&find(&merged.index, "report.docx", 5, false)),
        [r"C:\Users\me\Documents\report.docx"]
    );
}

}

mod gone {
//! Tests of what changes in an installed index without a new one: items taken out, folders left
//! out or gone into again as the exclusions change, and a merge baking that in.

use std::sync::atomic::AtomicBool;

use super::*;

/// `C:\Users` with `docs\a.txt`, `docs\deep\b.txt`, `notes.txt`, and `vm` (a folder the build
/// skipped, with totals), installed (children table).
fn installed() -> Index {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let users = index.push(root, "Users", FLAG_DIR, 0, 0).unwrap();
    let docs = index.push(users, "docs", FLAG_DIR, 0, 0).unwrap();
    index.push(docs, "a.txt", 0, 100, 0).unwrap();
    let deep = index.push(docs, "deep", FLAG_DIR, 0, 0).unwrap();
    index.push(deep, "b.txt", 0, 20, 0).unwrap();
    index.push(users, "notes.txt", 0, 3, 0).unwrap();
    let vm = index
        .push(users, "vm", FLAG_DIR | FLAG_PRUNED, 0, 0)
        .unwrap();
    index.skipped_ids.push(vm);
    let mut words = [0u64; SKIPPED_WORDS];
    words[0] = 5000;
    words[2] = 2;
    for word in words {
        index.skipped.push(word);
    }
    index.index_children();
    index
}

fn names(index: &Index, query: &str, limit: usize) -> Vec<String> {
    index
        .find(&q(query), limit, true, 1)
        .into_iter()
        .map(|h| h.path.display().to_string())
        .collect()
}

fn under(index: &Index, dir: &str) -> (Vec<String>, Vec<String>) {
    let mut items = Vec::new();
    let tree = index
        .items_under(
            Path::new(dir),
            None,
            true,
            &AtomicBool::new(false),
            &mut |rel, _| {
                items.push(rel.to_owned());
                std::ops::ControlFlow::Continue(())
            },
        )
        .unwrap();
    items.sort();
    (items, tree.unindexed)
}

/// A removed folder is taken out with what it held: searches skip it (so it takes no place
/// among the results), and so do the items under a folder and the count.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_removed_folder_is_taken_out_with_its_contents() {
    let index = installed();
    let docs = index.locate(Path::new(r"c:\users\DOCS")).unwrap();
    assert_eq!(index.forget_tree(docs), 4);
    assert_eq!(index.gone_count(), 4);
    assert_eq!(index.live_len(), index.len() - 4);
    assert!(index.locate(Path::new(r"C:\Users\docs\a.txt")).is_none());
    // One result asked for: the one still there, not a removed one.
    assert_eq!(names(&index, "txt", 1), [r"C:\Users\notes.txt"]);
    let (items, _) = under(&index, r"C:\Users");
    assert_eq!(items, ["notes.txt", "vm"]);
    assert!(
        index
            .items_under(
                Path::new(r"C:\Users\docs"),
                None,
                true,
                &AtomicBool::new(false),
                &mut |_, _| std::ops::ControlFlow::Continue(()),
            )
            .is_none()
    );
}

/// Excluding a folder takes out what is inside it, without a rebuild: the folder stays findable,
/// its totals (counted first) stand in for its contents in folder sizes, and a merge saves it as
/// a folder the build skipped. Saved and restored, it comes back the same.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_excluded_folder_is_left_out_without_a_rebuild() {
    let index = installed();
    let docs = index.locate(Path::new(r"C:\Users\docs")).unwrap();
    assert_eq!(index.leave_out(docs), 3);
    assert_eq!(names(&index, "a.txt", 10), Vec::<String>::new());
    assert_eq!(names(&index, "docs", 10), [r"C:\Users\docs"]);
    let (items, unindexed) = under(&index, r"C:\Users");
    assert_eq!(items, ["docs", "notes.txt", "vm"]);
    assert_eq!(unindexed, ["docs", "vm"]);
    let sizes = index
        .child_dir_sizes(Path::new(r"C:\Users"), None, &AtomicBool::new(false))
        .unwrap();
    let docs_size = sizes.iter().find(|c| c.name == "docs").unwrap();
    assert_eq!(docs_size.skipped.len(), 1);
    assert_eq!(docs_size.skipped[0].1.bytes, 120);
    assert_eq!(docs_size.skipped[0].1.files, 2);
    assert_eq!(docs_size.skipped[0].1.folders, 1);

    let saved = index.late_rules();
    assert_eq!(saved.left_out.len(), 1);
    let again = installed();
    again.restore_late_rules(&saved);
    assert_eq!(again.late_rules(), saved);
    assert_eq!(again.gone_count(), 3);

    let rules = BuildRules {
        excluded: vec![PathBuf::from(r"C:\Users\docs")],
        ..BuildRules::default()
    };
    let merged = index
        .merged(None, None, &rules, &AtomicBool::new(false))
        .unwrap()
        .index;
    assert_eq!(merged.len(), index.len() - 3);
    assert_eq!(merged.excluded_hash(), rules.fingerprint());
    let mut merged = merged;
    merged.index_children();
    let docs = merged.locate(Path::new(r"C:\Users\docs")).unwrap();
    assert!(!merged.goes_into(docs));
    assert_eq!(merged.skipped_usage(docs).map(|u| u.bytes), Some(120));
}

/// An index saved before the default exclusions is brought in line with them in one pass, by
/// the same rule a build goes by: Windows' folders are left out, a user's folder named like one
/// elsewhere isn't. Adding a rule back goes into its folders again.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_index_is_brought_in_line_with_other_rules() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let windows = index.push(root, "Windows", FLAG_DIR, 0, 0).unwrap();
    let sxs = index.push(windows, "WinSxS", FLAG_DIR, 0, 0).unwrap();
    index.push(sxs, "x86_a.dll", 0, 10, 0).unwrap();
    let work = index.push(root, "Work", FLAG_DIR, 0, 0).unwrap();
    let cache = index.push(work, "WinSxS", FLAG_DIR, 0, 0).unwrap();
    index.push(cache, "mine.txt", 0, 1, 0).unwrap();
    index.index_children();
    let known = KnownFolders {
        windows: Some(PathBuf::from(r"C:\Windows")),
        ..KnownFolders::default()
    };
    let with = BuildRules {
        defaults: DefaultExclusions::new(&known, &[]),
        ..BuildRules::default()
    };
    let without = BuildRules {
        defaults: DefaultExclusions::new(&known, &["winsxs".to_owned()]),
        ..BuildRules::default()
    };
    let cancel = AtomicBool::new(false);
    let aligned = index.align(&without, &with, &cancel).unwrap();
    assert_eq!(
        aligned.folders_left_out,
        [PathBuf::from(r"C:\Windows\WinSxS")]
    );
    assert_eq!(aligned.left_out, 1);
    assert!(aligned.taken_back.is_empty());
    assert!(names(&index, "x86_a", 10).is_empty());
    assert_eq!(names(&index, "mine.txt", 10), [r"C:\Work\WinSxS\mine.txt"]);
    // Again with the same rules: nothing to do.
    assert_eq!(
        index.align(&with, &with, &cancel).unwrap(),
        Aligned::default()
    );
    // The rule added back.
    let back = index.align(&with, &without, &cancel).unwrap();
    assert_eq!(back.taken_back, [PathBuf::from(r"C:\Windows\WinSxS")]);
    assert_eq!(back.taken_back_items, Some(1), "what it held when left out");
    assert!(index.goes_into(sxs));
}

/// A merge whose name pool would carry more than 1/16 of names no item uses makes it anew: those
/// go, each name stays once, and a new item shares the entry of a name there is.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_merge_drops_the_names_no_item_uses() {
    // Each name once, as a build stores them (a merge drops the names no item uses; it doesn't
    // look for two entries of one name that items still use).
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        dedup: Some(hashbrown::HashTable::new()),
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let tmp = index.push(root, "tmp", FLAG_DIR, 0, 0).unwrap();
    for i in 0..100 {
        index
            .push(tmp, &format!("scratch-{i}.tmp"), 0, 1, 0)
            .unwrap();
    }
    let docs = index.push(root, "docs", FLAG_DIR, 0, 0).unwrap();
    index.push(docs, "keep.txt", 0, 1, 0).unwrap();
    index.push(root, "keep.txt", 0, 1, 0).unwrap();
    // Build-time only, as after a build.
    index.dedup = None;
    index.index_children();
    assert_eq!(index.forget_tree(tmp), 101);
    let before = index.name_bytes();
    let changes: Changes = vec![(
        PathBuf::from(r"C:\docs\notes.txt"),
        Some(Seen {
            is_dir: false,
            hidden: false,
            cloud: false,
            attrs: 0,
            size: 1,
            modified: 0,
        }),
    )];
    let (index, delta) = with_changes(index, &changes);
    let merged = index
        .merged(
            Some(&delta),
            None,
            &BuildRules::default(),
            &AtomicBool::new(false),
        )
        .unwrap()
        .index;
    assert_eq!(merged.len(), 5);
    assert!(
        merged.name_bytes() * 4 < before,
        "{} of {before}",
        merged.name_bytes()
    );
    // `C:\`, `docs`, `keep.txt` (twice, one entry), `notes.txt`.
    assert_eq!(merged.name_count, 4);
    assert_eq!(names(&merged, "keep.txt", 10).len(), 2);
    assert_eq!(names(&merged, "notes.txt", 10), [r"C:\docs\notes.txt"]);
}

/// Adding back a folder the build skipped goes into it again: what is listed into the delta
/// below it is placed there by the next merge, which no longer saves it as skipped.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_added_back_is_gone_into_again() {
    let index = installed();
    let vm = index.locate(Path::new(r"C:\Users\vm")).unwrap();
    assert!(!index.goes_into(vm));
    assert!(index.take_back(vm));
    assert!(index.goes_into(vm));
    let changes: Changes = vec![(
        PathBuf::from(r"C:\Users\vm\disk.vhdx"),
        Some(Seen {
            is_dir: false,
            hidden: false,
            cloud: false,
            attrs: 0,
            size: 7,
            modified: 0,
        }),
    )];
    let (index, delta) = with_changes(index, &changes);
    let merged = index
        .merged(
            Some(&delta),
            None,
            &BuildRules::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(merged.unplaced.is_empty());
    let mut merged = merged.index;
    merged.index_children();
    let vm = merged.locate(Path::new(r"C:\Users\vm")).unwrap();
    assert!(merged.goes_into(vm));
    assert!(merged.skipped_usage(vm).is_none());
    assert_eq!(names(&merged, "disk.vhdx", 10), [r"C:\Users\vm\disk.vhdx"]);
}

}

mod merge {
//! Tests of the merge that writes the new index as it works it out ([`Index::merge_plan`]).

use std::collections::HashSet;
use std::io::Write;

use super::*;
use crate::index::persist::PIECE;

/// A small stream of numbers, the same every run (xorshift).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn seen(is_dir: bool, size: u64, modified: u64) -> Seen {
    Seen {
        is_dir,
        hidden: false,
        cloud: false,
        attrs: 0x20,
        size,
        modified,
    }
}

/// A random tree of `items` items under `C:\` (folders, files, a name many folders share, some
/// files of 4 GiB and more) and the paths of its items, whether each is a folder.
fn random_tree(rng: &mut Rng, items: usize) -> (Index, Vec<(PathBuf, bool)>) {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let mut folders = vec![(root, PathBuf::from(r"C:\"))];
    let mut shared = HashSet::new();
    let mut paths = Vec::new();
    for i in 0..items {
        let (parent, dir) = folders[rng.below(folders.len())].clone();
        let is_dir = rng.below(4) == 0;
        let name = if !is_dir && shared.insert(parent) {
            "shared.txt".to_owned()
        } else {
            format!("item{i}")
        };
        let size = match (is_dir, rng.below(20)) {
            (true, _) => 0,
            (false, 0) => 5 << 30,
            (false, n) => n as u64 * 100,
        };
        let flags = if is_dir { FLAG_DIR } else { 0 };
        let id = index
            .push(parent, &name, flags, size, 1_700_000_000 + i as u32)
            .unwrap();
        let path = dir.join(&name);
        if is_dir {
            folders.push((id, path.clone()));
        }
        paths.push((path, is_dir));
    }
    (index, paths)
}

/// `changes` random changes recorded over `index` as the index service records them: files
/// added (some in new folders), changed, renamed in letter case, removed, and folders removed.
fn random_changes(
    rng: &mut Rng,
    index: Index,
    paths: &[(PathBuf, bool)],
    changes: usize,
) -> (Arc<Index>, Delta) {
    let (index, mut delta) = with_changes(index, &[]);
    let folders: Vec<&PathBuf> = paths
        .iter()
        .filter(|(_, is_dir)| *is_dir)
        .map(|(p, _)| p)
        .collect();
    for k in 0..changes {
        let (path, is_dir) = &paths[rng.below(paths.len())];
        match rng.below(6) {
            0 => {
                delta.record_filling(path, None);
            }
            1 if !is_dir => {
                delta.record_filling(path, Some(&seen(false, (k as u64) << 33, 9)));
            }
            2 if !is_dir => {
                let upper =
                    path.with_file_name(path.file_name().unwrap().to_string_lossy().to_uppercase());
                delta.record_filling(&upper, Some(&seen(false, 3, 9)));
            }
            3 if !folders.is_empty() => {
                let dir = folders[rng.below(folders.len())].join(format!("new{k}"));
                delta.record_filling(&dir, Some(&seen(true, 0, 9)));
                delta.record_filling(&dir.join("shared.txt"), Some(&seen(false, 4, 9)));
            }
            _ => {
                let dir = path.parent().unwrap_or(path.as_path());
                delta.record_filling(&dir.join(format!("added{k}.log")), Some(&seen(false, 7, 9)));
            }
        }
    }
    (index, delta)
}

/// Every item of `index` in id order: its path, flags, parent, size, time and attributes.
fn items_of(index: &Index) -> Vec<(String, u8, u32, u64, u32, u8)> {
    (0..index.len())
        .map(|i| {
            let node = index.nodes[i];
            (
                index.path_of(i as u32).display().to_string(),
                node.flags(),
                node.parent(),
                index.size(i),
                index.mtimes[i],
                index.attrs[i],
            )
        })
        .collect()
}

/// The merge written as it is worked out gives the same index, item for item and id for id, as
/// the one the whole new index was made in memory for, on random trees with random changes;
/// with the name pool kept as it was and made anew.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_streamed_merge_is_the_merge_made_in_memory() {
    let cancel = AtomicBool::new(false);
    let mut pools = (false, false);
    for seed in 1..=24u64 {
        // A spread of starting states; never 0, where xorshift stays.
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (index, paths) = random_tree(&mut rng, 400);
        // Few changes keep the pool; many removals make it anew.
        let changes = if seed % 2 == 0 { 8 } else { 300 };
        let (main, delta) = random_changes(&mut rng, index, &paths, changes);
        let bits = main.gone_bits();
        let rules = BuildRules::default();
        let plan = main
            .merge_plan(Some(&delta), Some(&bits), &rules, &cancel)
            .unwrap();
        if plan.pool_made_anew() {
            pools.1 = true;
        } else {
            pools.0 = true;
        }
        let streamed = plan.in_memory(&cancel).unwrap();
        let reference = main
            .merged_in_memory(Some(&delta), Some(&bits), &rules)
            .unwrap();
        assert_eq!(
            plan.unplaced(),
            reference.unplaced.as_slice(),
            "seed {seed}"
        );
        assert_eq!(
            items_of(&streamed),
            items_of(&reference.index),
            "seed {seed}"
        );
        assert_eq!(streamed.built_at, reference.index.built_at);
        assert_eq!(
            &*streamed.skipped_ids, &*reference.index.skipped_ids,
            "seed {seed}"
        );
        assert_eq!(&*streamed.big_ids, &*reference.index.big_ids, "seed {seed}");
        // Searched the same: names the changes added, one many folders share, renamed ones.
        for query in ["shared.txt", "added", "SHARED", "item1", "new"] {
            assert_eq!(
                paths_sorted(&find(&streamed, query, 10_000, true)),
                paths_sorted(&find(&reference.index, query, 10_000, true)),
                "seed {seed}: {query}"
            );
        }
        // Round trip through the saved format.
        let mut bytes = Vec::new();
        streamed.write_to(&mut bytes).unwrap();
        let back = Index::read_from(&mut bytes.as_slice()).unwrap();
        assert_eq!(items_of(&back), items_of(&streamed), "seed {seed}");
    }
    assert_eq!(
        pools,
        (true, true),
        "both ways of making the pool were tried"
    );
}

/// An index of two drives split into one per drive ([`Index::merge_plan_of_root`]): each has its
/// root, its journal position, its items and only its names, with the changes below it, and
/// reads back from its saved file as written.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_index_of_two_drives_splits_into_one_each() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\Users\me",
        vec![file("report.docx"), file("c-only.txt")],
    );
    fs.insert_dir(r"D:\data", vec![file("report.docx"), file("d-only.txt")]);
    let roots = [PathBuf::from(r"C:\"), PathBuf::from(r"D:\")];
    let cursor = |usn| Some(Cursor { journal: 1, usn });
    let both = Index::build(
        fs.as_ref(),
        &roots,
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    )
    .with_cursors(vec![cursor(10), cursor(20)]);
    let changes: Changes = vec![
        (PathBuf::from(r"D:\data\added.txt"), Some(seen(false, 5, 1))),
        (PathBuf::from(r"C:\Users\me\c-only.txt"), None),
    ];
    let (both, delta) = with_changes(both, &changes);
    let cancel = AtomicBool::new(false);
    let rules = BuildRules::default();
    let mut total = 0;
    for (r, root) in roots.iter().enumerate() {
        let plan = both
            .merge_plan_of_root(Some(&delta), None, &rules, &cancel, r)
            .unwrap();
        assert!(plan.unplaced().is_empty(), "{:?}", plan.unplaced());
        let one = plan.in_memory(&cancel).unwrap();
        assert_eq!(one.roots(), std::slice::from_ref(root));
        assert_eq!(one.cursor(0), cursor(10 * (i64::try_from(r).unwrap() + 1)));
        assert!(
            all_paths(&one)
                .iter()
                .all(|p| crate::path::is_within(Path::new(p), root)),
            "{:?}",
            all_paths(&one)
        );
        // Its own names only: the other drive's aren't in its pool.
        let other = if r == 0 { "d-only.txt" } else { "c-only.txt" };
        assert!(!one.names.contains(other));
        let mut bytes = Vec::new();
        one.write_to(&mut bytes).unwrap();
        assert_eq!(bytes.len(), one.file_len());
        let back = Index::read_from(&mut bytes.as_slice()).unwrap();
        assert_eq!(items_of(&back), items_of(&one));
        total += one.len();
    }
    assert_eq!(total, both.len() - 1 + 1, "one removed, one added");
    let merged = both.merged(Some(&delta), None, &rules, &cancel).unwrap();
    assert_eq!(merged.index.len(), total);
}

fn paths_sorted(hits: &[IndexHit]) -> Vec<String> {
    let mut out = paths(hits);
    out.sort();
    out
}

/// Counts what is written to it, and keeps nothing.
#[derive(Default)]
struct Counted {
    bytes: usize,
    writes: usize,
}

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes += buf.len();
        self.writes += 1;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A merge of a few changes into a large index holds a few bits per item and what the changes
/// take, never the new index: the merge made in memory held all of it. It writes exactly the
/// file it planned, in pieces.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_merge_holds_bits_per_item_not_the_new_index() {
    let changes: Changes = (0..100)
        .map(|i| {
            (
                PathBuf::from(format!(r"C:\new_{i}.txt")),
                Some(seen(false, 1, 0)),
            )
        })
        .collect();
    let (main, delta) = with_changes(flat(400_000), &changes);
    let cancel = AtomicBool::new(false);
    let plan = main
        .merge_plan(Some(&delta), None, &BuildRules::default(), &cancel)
        .unwrap();
    let held = plan.heap_bytes();
    // A bit and its rank per item, a bit per 32 bytes of names, the changes, one buffer of a
    // piece.
    let bound = main.len() / 8
        + main.len() / 16
        + main.name_bytes() / 32
        + delta.heap_bytes()
        + PIECE
        + 64 * 1024;
    assert!(held <= bound, "{held} of at most {bound}");
    assert!(
        held * 8 < main.size_bytes(),
        "{held} bytes held for an index of {}",
        main.size_bytes()
    );
    // What the process allocates at its height, planning and writing, against the merge that
    // made the whole new index in memory (exact under nextest, one test per process).
    let (planned, streamed_peak) = crate::alloc_peak::during(|| {
        let plan = main
            .merge_plan(Some(&delta), None, &BuildRules::default(), &cancel)
            .unwrap();
        plan.write_to(&mut Counted::default(), &cancel).unwrap();
        plan.len()
    });
    let (in_memory, in_memory_peak) = crate::alloc_peak::during(|| {
        main.merged_in_memory(Some(&delta), None, &BuildRules::default())
            .unwrap()
    });
    assert_eq!(planned, in_memory.index.len());
    assert!(in_memory.index.heap_bytes() > main.size_bytes() / 2);
    assert!(
        streamed_peak <= bound,
        "{streamed_peak} bytes at the height, at most {bound}"
    );
    assert!(
        streamed_peak * 8 < in_memory_peak,
        "{streamed_peak} bytes at the height against {in_memory_peak} in memory"
    );
    let mut out = Counted::default();
    plan.write_to(&mut out, &cancel).unwrap();
    assert_eq!(out.bytes, plan.file_len());
    assert_eq!(plan.len(), main.len() + 100);
    // Columns go in pieces, not one write each.
    assert!(out.writes > 10, "{} writes", out.writes);
    // Stopped: no file of another length passes for a whole one.
    cancel.store(true, Ordering::Relaxed);
    let err = plan.write_to(&mut Counted::default(), &cancel).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
}

}

mod persist {
//! Tests of the saved index file.

use super::*;
use crate::index::persist::{Layout, MAGIC, validate_big, worth_reading_ahead};

/// Mapping the saved file: same results as reading it into memory, no heap use; a corrupt file
/// fails to open.
#[test]
fn opens_the_saved_file_without_copying_it() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let dir = tmp_dir.path().to_path_buf();
    let path = dir.join("index.bin");
    let cursor = Cursor {
        journal: 7,
        usn: -3,
    };
    let index = sample().with_cursors(vec![Some(cursor)]);
    let mut file = std::fs::File::create(&path).unwrap();
    index.write_to(&mut file).unwrap();
    drop(file);
    {
        let mapped = Index::open(&path).unwrap();
        assert_eq!(mapped.len(), index.len());
        assert_eq!(mapped.cursor(0), Some(cursor));
        assert_eq!(mapped.heap_bytes(), 0, "not copied into memory");
        for query in ["report", "季報告", "ext:pdf", r"me\documents\"] {
            assert_eq!(
                paths(&find(&mapped, query, 10, false)),
                paths(&find(&index, query, 10, false)),
                "{query}"
            );
        }
    }
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(bytes.len() - 5);
    std::fs::write(&path, &bytes).unwrap();
    assert!(Index::open(&path).is_err(), "truncated");
}

/// The file format version changed (8: cloud placeholders marked): a file of the previous one
/// is refused, so the service rebuilds it.
#[test]
fn files_of_the_previous_format_are_refused() {
    let mut bytes = Vec::new();
    sample().write_to(&mut bytes).unwrap();
    assert_eq!(&bytes[..8], MAGIC);
    bytes[..8].copy_from_slice(b"ARKEIDX7");
    let err = Index::read_from(&mut bytes.as_slice()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let dir = std::env::temp_dir().join(format!("arke-index-v7-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        Index::read_header(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        Index::open(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Format 9 adds an extension area, whose tags a reader passes over when it doesn't know them, and
/// a file of format 8 (0.14) is still read, so an upgrade rebuilds nothing.
#[test]
fn format_8_is_still_read_and_extensions_come_back() {
    use crate::index::persist::tags;
    let mut index = sample();
    index.set_extension(tags::RULES, b"rules".to_vec());
    index.set_extension(77, vec![1, 2, 3]);
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    let back = Index::read_from(&mut bytes.as_slice()).unwrap();
    assert_eq!(back.len(), index.len());
    assert_eq!(back.extension(tags::RULES), Some(&b"rules"[..]));
    assert_eq!(back.extension(77), Some(&[1u8, 2, 3][..]));
    // Format 8 is the same columns with its magic and no extension area.
    let mut old = Vec::new();
    sample().write_to(&mut old).unwrap();
    old.truncate(old.len() - 8);
    old[..8].copy_from_slice(b"ARKEIDX8");
    let read = Index::read_from(&mut old.as_slice()).unwrap();
    assert_eq!(read.len(), index.len());
    assert!(read.extension(tags::RULES).is_none());
    for query in ["report", "ext:pdf"] {
        assert_eq!(
            paths(&find(&read, query, 10, false)),
            paths(&find(&index, query, 10, false)),
            "{query}"
        );
    }
}

/// Black-tech #6: choosing between the two saved files reads only their headers; the columns
/// are validated when the chosen one is opened.
#[test]
fn the_header_is_read_without_the_columns() {
    let dir = std::env::temp_dir().join(format!("arke-index-header-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    let index = sample();
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let header = Index::read_header(&path).unwrap();
    assert_eq!(
        header,
        IndexHeader {
            roots: index.roots().to_vec(),
            built_at: index.built_at(),
            skipped_build_dirs: false,
            excluded_hash: 0,
            rules: None,
        }
    );
    // A damaged name pool: the header still reads, opening refuses the file.
    let names = Layout::parse(&bytes).unwrap().names;
    bytes[names] = 0xFF;
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(Index::read_header(&path).unwrap(), header);
    assert!(Index::open(&path).is_err());
    // Cut short: the columns it announces don't fit, refused from the header alone.
    bytes.truncate(bytes.len() - 5);
    std::fs::write(&path, &bytes).unwrap();
    assert!(Index::read_header(&path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reading ahead only with memory to spare, and the mapping stays usable after it.
#[test]
fn reads_ahead_only_with_memory_to_spare() {
    assert!(worth_reading_ahead(100, 400));
    assert!(!worth_reading_ahead(101, 400));
    assert!(!worth_reading_ahead(1, 0));

    let dir = std::env::temp_dir().join(format!("arke-index-ahead-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    let index = sample();
    let mut file = std::fs::File::create(&path).unwrap();
    index.write_to(&mut file).unwrap();
    drop(file);
    let mut ahead = None;
    let mapped = Index::open_with(&path, |r| ahead = Some(r)).unwrap();
    let ahead = ahead.unwrap();
    // Done or skipped depending on this machine's free memory; either way harmless.
    let _ = ahead.run();
    drop(ahead);
    for query in ["report", "季報告", "ext:pdf"] {
        assert_eq!(
            find(&mapped, query, 10, false),
            find(&index, query, 10, false),
            "{query}"
        );
    }
    drop(mapped);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sizes take 4 bytes; 4 GiB - 1 and more go to a table of their own and come back exact,
/// in memory, read back and mapped, for searches and size filters alike.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn big_sizes_round_trip() {
    const GIB4: u64 = 1 << 32;
    let edge = [0, 1, GIB4 - 2, GIB4 - 1, GIB4, GIB4 + 1, 5 << 40, u64::MAX];
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    // Mixed: a small one after every one of them.
    let mut want = vec![0u64];
    for (i, &size) in edge.iter().enumerate() {
        index
            .push(root, &format!("big{i}.bin"), 0, size, 0)
            .unwrap();
        index
            .push(root, &format!("small{i}.txt"), 0, i as u64, 0)
            .unwrap();
        want.extend([size, i as u64]);
    }
    let sizes = |index: &Index| (0..index.len()).map(|i| index.size(i)).collect::<Vec<_>>();
    assert_eq!(sizes(&index), want);
    assert_eq!(index.big_ids.len(), 5, "from 4 GiB - 1 up");

    let dir = std::env::temp_dir().join(format!("arke-index-big-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let copied = Index::read_from(&mut bytes.as_slice()).unwrap();
    let mapped = Index::open(&path).unwrap();
    assert_eq!(sizes(&copied), want);
    assert_eq!(sizes(&mapped), want);

    let by_size = |index: &Index, query: &str| {
        let mut found: Vec<(String, u64)> = find(index, query, 50, false)
            .iter()
            .map(|h| (h.path.display().to_string(), h.size))
            .collect();
        found.sort();
        found
    };
    let named = |i: usize| (format!(r"C:\big{i}.bin"), edge[i]);
    for query in ["big", "size:>=4gb", "big size:4294967295", "size:4gb..5tb"] {
        let expected = match query {
            "big" => (0..edge.len()).map(named).collect::<Vec<_>>(),
            "size:>=4gb" => vec![named(4), named(5), named(6), named(7)],
            "big size:4294967295" => vec![named(3)],
            _ => vec![named(4), named(5), named(6)],
        };
        assert_eq!(by_size(&index, query), expected, "{query}");
        assert_eq!(by_size(&copied, query), expected, "{query} read back");
        assert_eq!(by_size(&mapped, query), expected, "{query} mapped");
    }

    // A failed listing takes its big sizes back out with its items.
    let mut index = flat(2);
    let (before, pool_len) = (index.len(), index.name_bytes());
    index.push(0, "huge.iso", 0, 6 << 40, 0).unwrap();
    index.truncate(before, pool_len);
    assert_eq!((index.len(), index.big_ids.len()), (before, 0));
    index.push(0, "next.txt", 0, 3, 0).unwrap();
    assert_eq!(index.size(before), 3);

    // Big sizes out of order or past the items: refused.
    assert!(validate_big(&[1, 1], 5).is_err());
    assert!(validate_big(&[5], 5).is_err());
    assert!(validate_big(&[0, 4], 5).is_ok());
    drop(mapped);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round_trips_through_bytes_and_rejects_garbage() {
    let cursor = Cursor {
        journal: 0xABCD_0123_4567_89EF,
        usn: 1_234_567_890_123,
    };
    let index = sample().with_cursors(vec![Some(cursor)]);
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    let back = Index::read_from(&mut bytes.as_slice()).unwrap();
    assert_eq!(back.len(), index.len());
    assert_eq!(back.roots(), index.roots());
    assert_eq!(back.cursor(0), Some(cursor), "journal position is saved");
    assert_eq!(back.cursor(1), None);
    assert_eq!(
        paths(&find(&back, "report", 10, false)),
        paths(&find(&index, "report", 10, false))
    );
    assert!(Index::read_from(&mut &b"garbage!"[..]).is_err());
    bytes.truncate(bytes.len() - 3);
    assert!(Index::read_from(&mut bytes.as_slice()).is_err());
}

}

mod search {
//! Tests of queries: matching, ranking, the first pass, narrowing and cancelling.

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use super::*;
use crate::fake::FakeFs;
use crate::index::search::{Needle, SAMPLE_NAMES, WORK_CREATED, char_mask, name_pattern};
use crate::index::storage::NAME_CHUNK;
use crate::index_query::{NameMatch, Query};
use nucleo::pattern::{CaseMatching, Normalization, Pattern};
use nucleo::{Matcher, Utf32Str};

/// Case is ignored, as in File Explorer, capitals typed or not (小眾軟體 #168): "Heronite"
/// finds `heronite#2.0.0.zip`, in every way names are matched.
#[test]
fn a_term_with_capitals_finds_a_lowercase_name() {
    let mut matcher = Matcher::default();
    let mut buf = Vec::new();
    for names in [NameMatch::Any, NameMatch::Similar, NameMatch::Exact] {
        let pattern = name_pattern("Heronite", names);
        assert!(
            pattern
                .score(Utf32Str::new("heronite#2.0.0.zip", &mut buf), &mut matcher)
                .is_some(),
            "{names:?}"
        );
    }
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn ranks_highlights_hidden_and_folder_queries() {
    let index = sample();
    let hits = find(&index, "report", 10, false);
    // Shorter names first on equal score.
    assert_eq!(
        hits[0].path,
        PathBuf::from(r"C:\Users\me\Documents\report.docx")
    );
    let name = hits[0]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let marked: String = hits[0]
        .highlights
        .iter()
        .map(|r| &name[r.clone()])
        .collect();
    assert_eq!(marked, "report");
    // Hidden files are excluded by default.
    assert!(find(&index, "secret", 10, false).is_empty());
    assert_eq!(find(&index, "secret", 10, true).len(), 1);
    // CJK: multi-byte names go through the same char mask and fuzzy match.
    assert_eq!(
        paths(&find(&index, "季告", 10, false)),
        [r"C:\Users\me\Documents\季報告.pdf"],
        "two CJK chars still match fuzzily"
    );
    assert_eq!(
        paths(&find(&index, "季報告", 10, false)),
        [r"C:\Users\me\Documents\季報告.pdf"]
    );
    // "folder\name": the last segment matches the name, the rest the containing folder.
    assert_eq!(
        paths(&find(&index, r"pict\report", 10, false)),
        [r"C:\Users\me\Pictures\report-cover.png"]
    );
    assert!(find(&index, "", 10, false).is_empty());
    // 1-2 chars must be contiguous ("co" matches only report-cover, not the spread-out c...o in
    // Documents).
    assert_eq!(
        paths(&find(&index, "co", 10, false)),
        [r"C:\Users\me\Pictures\report-cover.png"]
    );
}

/// #217: "This PC" finds Chinese names by full pinyin and by initials, Simplified and
/// Traditional, a character read two ways either way; names that match as typed come first,
/// the characters spelled are highlighted, and exact and similar searches split the matches
/// as they split names. The same from the saved file, item by item, and for changes since.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn chinese_names_are_found_by_pinyin() {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\", vec![dir("docs")]);
    fs.insert_dir(
        r"C:\docs",
        vec![
            file("报告.docx"),
            file("2026季度報告.xlsx"),
            file("bg.png"),
            file("银行流水.pdf"),
            file("report.txt"),
        ],
    );
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    let copied = Index::read_from(&mut bytes.as_slice()).unwrap();
    let sorted = |hits: &[IndexHit]| {
        let mut found = paths(hits);
        found.sort();
        found
    };
    for ix in [&index, &copied] {
        let hits = find(ix, "bg", 10, false);
        assert_eq!(
            sorted(&hits),
            [
                r"C:\docs\2026季度報告.xlsx",
                r"C:\docs\bg.png",
                r"C:\docs\报告.docx"
            ]
        );
        assert_eq!(
            paths(&hits)[0],
            r"C:\docs\bg.png",
            "the name as typed first"
        );
        let report = hits.iter().find(|h| h.path.ends_with("报告.docx")).unwrap();
        assert_eq!(report.highlights, vec![0..6], "报告 highlighted");
        assert_eq!(
            sorted(&find(ix, "baogao", 10, false)),
            [r"C:\docs\2026季度報告.xlsx", r"C:\docs\报告.docx"]
        );
        assert_eq!(
            paths(&find(ix, "yhls", 10, false)),
            [r"C:\docs\银行流水.pdf"],
            "行 read hang"
        );
        assert!(find(ix, "xyz", 10, false).is_empty());
        for text in ["bg", "baogao", "bgao", "yinhang"] {
            for names in [NameMatch::Any, NameMatch::Exact, NameMatch::Similar] {
                let mut query = q(text);
                query.names = names;
                same_both_ways(ix, &query, false);
            }
        }
        let with = |text: &str, names: NameMatch| {
            let mut query = q(text);
            query.names = names;
            sorted(&ix.find(&query, 10, false, 2))
        };
        // `bgao` isn't in a spelling as typed, but its letters are in order.
        assert!(with("bgao", NameMatch::Exact).is_empty());
        assert_eq!(
            with("bgao", NameMatch::Similar),
            [r"C:\docs\2026季度報告.xlsx", r"C:\docs\报告.docx"]
        );
        assert_eq!(with("bg", NameMatch::Exact).len(), 3);
        assert!(with("bg", NameMatch::Similar).is_empty());
    }
    // Added since the build.
    let seen = Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 1,
        modified: 0,
    };
    let changes: Changes = vec![(PathBuf::from(r"C:\docs\新建报告.txt"), Some(seen))];
    let (index, delta) = with_changes(index, &changes);
    let hits = find_with(&index, &delta, "xjbg", 10, false);
    assert_eq!(paths(&hits), [r"C:\docs\新建报告.txt"]);
    assert_eq!(hits[0].highlights, vec![0..12]);
}

/// One item of [`generated`]: path, name, hidden, folder, size.
type Truth = (String, String, bool, bool, u64);

/// An index with repeated names, names of both prefix lengths, non-ASCII and hidden ones,
/// and what it should hold.
fn generated() -> (Index, Vec<Truth>) {
    let fs = FakeFs::new();
    let mut truth: Vec<Truth> = vec![(r"C:\".into(), r"C:\".into(), false, true, 0)];
    let long = "long".repeat(40);
    // `insert_dir` adds each folder to its parent's listing itself (adding it again would list
    // it twice).
    for i in 0..20u64 {
        let folder = format!("proj{i}");
        truth.push((format!(r"C:\{folder}"), folder.clone(), false, true, 0));
        let mut entries = vec![dir("sub")];
        truth.push((format!(r"C:\{folder}\sub"), "sub".into(), false, true, 0));
        let mut add = |name: String, size: u64, hidden: bool| {
            let attributes = if hidden { 0x2 } else { 0 };
            entries.push(Entry::new(
                name.as_str(),
                EntryKind::File,
                size,
                None,
                attributes,
            ));
            truth.push((format!(r"C:\{folder}\{name}"), name, hidden, false, size));
        };
        add("index.js".into(), 10 + i, false);
        add("package.json".into(), 20 + i, false);
        add(format!("季報告-{i}.pdf"), 30 + i, false);
        add(format!("secret-{i}.txt"), 40 + i, true);
        add(format!("{long}-{i}.log"), 50 + i, false);
        // Over 4 GiB: kept in the big size table.
        add(format!("disk-{i}.vhdx"), (5 << 32) + i, false);
        for j in 0..30 {
            add(format!("report-{i}-{j}.txt"), 1000 * i + j, false);
        }
        fs.insert_dir(format!(r"C:\{folder}"), entries);
        let name = format!("report {i}.docx");
        fs.insert_dir(
            format!(r"C:\{folder}\sub"),
            vec![Entry::new(name.as_str(), EntryKind::File, 7, None, 0)],
        );
        truth.push((format!(r"C:\{folder}\sub\{name}"), name, false, false, 7));
    }
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    (index, truth)
}

/// What a search must find: every name the pattern matches, with its score (computed here
/// straight from the names, without the index).
fn expected(truth: &[Truth], text: &str, show_hidden: bool) -> Vec<(u32, String, u64)> {
    let pattern = name_pattern(text, NameMatch::Any);
    let mut matcher = Matcher::new(nucleo::Config::DEFAULT.match_paths());
    let mut buf = Vec::new();
    let mut out: Vec<(u32, String, u64)> = truth
        .iter()
        .filter(|t| show_hidden || !t.2)
        .filter_map(|(path, name, _, _, size)| {
            crate::pinyin::name_score(&pattern, name, &mut matcher, &mut buf)
                .map(|score| (score, path.clone(), *size))
        })
        .collect();
    out.sort();
    out
}

/// Searches find exactly what the names say, whether the index was just built, read back or
/// mapped from its file, and every path, size and flag comes back as stored.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn queries_find_the_same_on_a_generated_index() {
    let (built, truth) = generated();
    assert_eq!(built.len(), truth.len());
    let mut want_paths: Vec<String> = truth.iter().map(|t| t.0.clone()).collect();
    want_paths.sort();
    assert_eq!(all_paths(&built), want_paths);
    // index.js, package.json and sub are stored once each.
    let distinct: HashSet<&str> = truth.iter().map(|t| t.1.as_str()).collect();
    let pool: usize = distinct.iter().map(|n| entry_bytes(n)).sum();
    assert_eq!(built.name_bytes(), pool);

    let dir = std::env::temp_dir().join(format!("arke-index-generated-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    let mut bytes = Vec::new();
    built.write_to(&mut bytes).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let copied = Index::read_from(&mut bytes.as_slice()).unwrap();
    let mapped = Index::open(&path).unwrap();
    assert_eq!(all_paths(&mapped), want_paths);
    let queries = [
        "report",
        "index.js",
        "季報告",
        "longlong",
        "secret",
        "sub",
        "docx",
        "vhdx",
        "pkg",
        "zzzz",
        "jbg",
        "jibaogao",
    ];
    for text in queries {
        for show_hidden in [false, true] {
            let hits = find(&built, text, 10_000, show_hidden);
            let mut got: Vec<(u32, String, u64)> = hits
                .iter()
                .map(|h| (h.score, h.path.display().to_string(), h.size))
                .collect();
            assert!(hits.windows(2).all(|w| w[0].score >= w[1].score), "{text}");
            got.sort();
            assert_eq!(
                got,
                expected(&truth, text, show_hidden),
                "{text} {show_hidden}"
            );
            for hit in &hits {
                let path = hit.path.display().to_string();
                let is_dir = truth.iter().any(|t| t.0 == path && t.3);
                assert_eq!(hit.is_dir, is_dir, "{path}");
            }
            assert_eq!(find(&copied, text, 10_000, show_hidden), hits, "{text}");
            assert_eq!(find(&mapped, text, 10_000, show_hidden), hits, "{text}");
            // A smaller limit keeps the best ones, in the same order.
            let top = find(&mapped, text, 5, show_hidden);
            assert_eq!(top[..], hits[..hits.len().min(5)], "{text}");
        }
    }
    drop(mapped);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The first pass over the distinct names finds exactly what matching item by item does,
/// for every kind of query, after live changes, and saved and loaded again.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_first_pass_over_names_finds_the_same() {
    let (index, _) = generated();
    let queries = [
        "report",
        "REPORT",
        "Report",
        "季報告",
        "longlong",
        "index.js",
        r"proj3\report",
        r"sub\docx",
        "report ext:txt",
        "ext:vhdx",
        "report size:>1010",
        "rep !docx",
        "zzzz",
        // Pinyin (#217): initials, full, and with a filter.
        "jbg",
        "jibaogao",
        "bg ext:pdf",
    ];
    let check = |index: &Index| {
        for text in queries {
            for names in [NameMatch::Any, NameMatch::Exact, NameMatch::Similar] {
                let mut query = q(text);
                query.names = names;
                for show_hidden in [false, true] {
                    same_both_ways(index, &query, show_hidden);
                }
            }
        }
    };
    check(&index);

    // Live changes folded in: added, renamed in case, removed.
    let seen = |size| Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size,
        modified: 0,
    };
    let changes: Changes = vec![
        (PathBuf::from(r"C:\proj1\new-report.md"), Some(seen(5))),
        (PathBuf::from(r"C:\proj2\Index.js"), Some(seen(6))),
        (PathBuf::from(r"C:\proj4\report-4-7.txt"), None),
    ];
    let (index, delta) = with_changes(index, &changes);
    let merged = index
        .merged(
            Some(&delta),
            None,
            &BuildRules::default(),
            &AtomicBool::new(false),
        )
        .unwrap()
        .index;
    check(&merged);
    let found = |index: &Index, text: &str| paths(&same_both_ways(index, &q(text), false));
    assert!(found(&merged, "new-report").contains(&r"C:\proj1\new-report.md".to_owned()));
    assert!(found(&merged, "Index.js").contains(&r"C:\proj2\Index.js".to_owned()));
    assert!(!found(&merged, "report-4-7").contains(&r"C:\proj4\report-4-7.txt".to_owned()));

    // Saved, then read back and mapped.
    let dir = std::env::temp_dir().join(format!("arke-index-passes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    let mut bytes = Vec::new();
    merged.write_to(&mut bytes).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let copied = Index::read_from(&mut bytes.as_slice()).unwrap();
    let mapped = Index::open(&path).unwrap();
    check(&copied);
    check(&mapped);
    for text in queries {
        assert_eq!(
            find(&mapped, text, 10_000, true),
            find(&merged, text, 10_000, true),
            "{text}"
        );
    }
    drop(mapped);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A query of short terms that most names have skips the first pass and finds what it finds;
/// a rare letter, a longer term or a filter-only query keep their way.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn broad_short_queries_match_item_by_item() {
    let (index, _) = generated();
    let pays = |text: &str| {
        let (_, name) = split_query(text);
        index.first_pass_pays(name, Some(Needle::new(name)))
    };
    // Nearly every generated name has an `e` (report-…, index.js, package.json, secret-…).
    assert!(!pays("e"));
    assert!(!pays("re"));
    assert!(!pays(r"proj\e"));
    // Rare letters, and terms long enough to match fuzzily.
    assert!(pays("z"));
    assert!(pays("vh"));
    assert!(pays("report"));
    assert!(pays("e report"));
    // The sample spreads over every piece of a pool of several.
    let big = flat(3 * NAME_CHUNK as u32 + 5);
    assert_eq!(big.name_marks.len(), 4);
    let (passed, sampled) = big.mask_share(Needle::new("r"));
    assert!(sampled > SAMPLE_NAMES / 2, "{sampled}");
    // `C:\` has no `r`; every report_… does.
    assert_eq!(passed, sampled - 1);
    assert_eq!(big.mask_share(Needle::new("z")).0, 0);

    for text in ["e", "re", "E", "e ext:txt", "e !txt", "z", r"proj3\e", "季"] {
        for names in [NameMatch::Any, NameMatch::Exact, NameMatch::Similar] {
            let mut query = q(text);
            query.names = names;
            for show_hidden in [false, true] {
                let search = || {
                    index.search(&Search {
                        query: &query,
                        limit: 10_000,
                        show_hidden,
                        threads: 3,
                        within: None,
                        collect_matched: true,
                        cancel: None,
                    })
                };
                let (two_pass, per_item) = (
                    forced_first_pass(true, search),
                    forced_first_pass(false, search),
                );
                assert_eq!(two_pass.hits, per_item.hits, "{text:?}");
                assert_eq!(two_pass.matched, per_item.matched, "{text:?}");
                assert_eq!(search().hits, two_pass.hits, "{text:?}");
            }
        }
    }
}

/// #1648: a name with a char outside ASCII (a full-width mark, an emoji) that ends with the text
/// typed has it as typed: `.png` is an exact match, not a similar one.
#[test]
fn text_at_the_end_of_a_non_ascii_name_matches_exactly() {
    let mut matcher = Matcher::default();
    let mut buf = Vec::new();
    let pattern = name_pattern(".png", NameMatch::Exact);
    for name in ["72_娜维娅！_x.png", "4_🌷_x.png", "x_😀.png", "plain.png"] {
        let found = pattern.score(Utf32Str::new(name, &mut buf), &mut matcher);
        assert!(found.is_some(), "{name}");
    }
}

/// #1648 in the index: the same names, found as typed.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn non_ascii_names_ending_with_the_text_are_exact_matches() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\",
        vec![
            file("72_娜维娅！_x.png"),
            file("4_🌷_x.png"),
            file("plain.png"),
            file("other.txt"),
        ],
    );
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let mut found = paths(&index.find(
        &Query {
            names: NameMatch::Exact,
            ..q(".png")
        },
        50,
        false,
        2,
    ));
    found.sort();
    assert_eq!(
        found,
        [r"C:\4_🌷_x.png", r"C:\72_娜维娅！_x.png", r"C:\plain.png"]
    );
}

/// #396: an exact search lists the names that have the text as typed, a similar one the
/// other fuzzy matches only; together they are what a fuzzy search finds. A folder part
/// counts too: a name as typed in a folder that only matches fuzzily is a similar match.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn exact_and_similar_searches_split_the_fuzzy_matches() {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\", vec![dir("tools"), dir("misc")]);
    fs.insert_dir(
        r"C:\tools",
        vec![file("validrive.exe"), file("ValiDrive-manual.pdf")],
    );
    fs.insert_dir(
        r"C:\misc",
        vec![
            file("vacation_list_drive.txt"),
            file("validrive.exe"),
            file("other.txt"),
        ],
    );
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let with = |text: &str, names: NameMatch| {
        let mut found = paths(&index.find(&Query { names, ..q(text) }, 50, false, 2));
        found.sort();
        found
    };
    let exact = [
        r"C:\misc\validrive.exe",
        r"C:\tools\ValiDrive-manual.pdf",
        r"C:\tools\validrive.exe",
    ];
    assert_eq!(with("validrive", NameMatch::Exact), exact);
    assert_eq!(
        with("validrive", NameMatch::Similar),
        [r"C:\misc\vacation_list_drive.txt"]
    );
    assert_eq!(with("validrive", NameMatch::Any).len(), 4);
    // Short terms are substrings in every mode: nothing similar to add.
    assert!(with("va", NameMatch::Similar).is_empty());
    // The folder part as typed for exact matches, fuzzily for similar ones.
    assert_eq!(
        with(r"tools\validrive", NameMatch::Exact),
        [r"C:\tools\ValiDrive-manual.pdf", r"C:\tools\validrive.exe"]
    );
    assert!(with(r"tls\validrive", NameMatch::Exact).is_empty());
    assert_eq!(
        with(r"tls\validrive", NameMatch::Similar),
        [r"C:\tools\ValiDrive-manual.pdf", r"C:\tools\validrive.exe"]
    );
    assert!(with(r"tools\validrive", NameMatch::Similar).is_empty());
    // Filters alone have no similar matches.
    assert!(with("ext:exe", NameMatch::Similar).is_empty());
    assert_eq!(with("ext:exe", NameMatch::Exact).len(), 2);

    // Files added since the build split the same way.
    let seen = Some(Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 1,
        modified: 0,
    });
    let changes: Changes = vec![
        (PathBuf::from(r"C:\new\validrive-old.exe"), seen),
        (PathBuf::from(r"C:\new\vxalidrive.zip"), seen),
    ];
    let (_, delta) = with_changes(index, &changes);
    let added = |names: NameMatch| {
        let query = Query {
            names,
            ..q("validrive")
        };
        let found = delta.search(&Search {
            query: &query,
            limit: 10,
            show_hidden: false,
            threads: 2,
            within: None,
            collect_matched: false,
            cancel: None,
        });
        paths(&found.hits)
    };
    assert_eq!(added(NameMatch::Exact), [r"C:\new\validrive-old.exe"]);
    assert_eq!(added(NameMatch::Similar), [r"C:\new\vxalidrive.zip"]);
}

/// Exact names are left out while scanning, not afterwards: many exact matches scoring
/// better than the similar one don't take all the places kept.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn similar_matches_leave_exact_names_out_while_scanning() {
    let fs = FakeFs::new();
    let mut files: Vec<Entry> = (0..30).map(|i| file(&format!("report{i}.txt"))).collect();
    files.push(file("r_e_p_o_r_t.txt"));
    fs.insert_dir(r"C:\", files);
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let query = Query {
        names: NameMatch::Similar,
        ..q("report")
    };
    assert_eq!(
        paths(&index.find(&query, 5, false, 2)),
        [r"C:\r_e_p_o_r_t.txt"]
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn filters_by_extension_size_date_and_kind() {
    let fs = FakeFs::new();
    let day = |d: u64| Some(UNIX_EPOCH + Duration::from_secs(1_790_000_000 + d * 86_400));
    fs.insert_dir(
        r"C:\docs",
        vec![
            Entry::new("big.pdf", EntryKind::File, 20 << 20, day(10), 0),
            Entry::new("small.pdf", EntryKind::File, 100, day(1), 0),
            Entry::new("notes.txt", EntryKind::File, 5, day(12), 0),
            Entry::new("pdfs", EntryKind::Dir, 0, day(3), 0),
        ],
    );
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let names = |text: &str| -> Vec<String> {
        find(&index, text, 10, false)
            .iter()
            .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    };
    // Filters only: newest first.
    assert_eq!(names("ext:pdf"), ["big.pdf", "small.pdf"]);
    assert_eq!(names("*.pdf size:>1mb"), ["big.pdf"]);
    assert_eq!(names("pdf folder:"), ["pdfs"]);
    assert_eq!(names("pdf file:"), ["big.pdf", "small.pdf"]);
    assert_eq!(names("size:<1kb"), ["notes.txt", "small.pdf"]);
    let hit = &find(&index, "big", 1, false)[0];
    assert_eq!(hit.size, 20 << 20);
    assert_eq!(hit.modified, day(10));
    // Size and time survive a save and reload.
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    let back = Index::read_from(&mut bytes.as_slice()).unwrap();
    assert_eq!(find(&back, "*.pdf size:>1mb", 5, false)[0].size, 20 << 20);
    assert_eq!(back.built_at(), index.built_at());
}

/// The char mask may let extra names through but must never reject a name nucleo accepts.
#[test]
fn char_mask_never_rejects_a_real_match() {
    let names = [
        "Report-2026.PDF",
        "café menu.txt",
        "Ünïcödé.md",
        "季報告-第3季.xlsx",
        "ΑΒΓ notes",
        "main_test.rs",
        "a b c",
        "日本語のファイル.txt",
    ];
    let queries = [
        "rep",
        "REP",
        "r26",
        "cafe",
        "café",
        "unicode",
        "季報",
        "報3",
        "αβγ",
        "ΑΒΓ",
        "mts",
        "main test",
        "^main",
        "'test",
        "rs$",
        "!foo",
        "abc",
        "日本ファ",
        "zzz",
        "c m",
    ];
    let mut matcher = Matcher::new(nucleo::Config::DEFAULT.match_paths());
    let mut buf = Vec::new();
    for query in queries {
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let needle = Needle::new(query);
        for name in names {
            let real = pattern
                .score(Utf32Str::new(name, &mut buf), &mut matcher)
                .is_some();
            if real {
                assert!(
                    needle.may_match(char_mask(name)),
                    "{query:?} wrongly rejected {name:?}"
                );
            }
        }
    }
    // And it does reject things.
    assert!(!Needle::new("zzz").may_match(char_mask("main_test.rs")));
    assert!(!Needle::new("季報").may_match(char_mask("report.pdf")));
    assert!(Needle::new("report").may_match(char_mask("Report-2026.PDF")));
}

/// Searching only within the previous matches gives the same results as a full search.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn narrowing_gives_the_same_results() {
    let index = sample();
    let search = |text: &str, within: Option<&[u32]>| {
        let query = q(text);
        index.search(&Search {
            query: &query,
            limit: 50,
            show_hidden: true,
            threads: 2,
            within,
            collect_matched: true,
            cancel: None,
        })
    };
    let first = search("rep", None);
    let matched = first.matched.unwrap();
    assert!(matched.windows(2).all(|w| w[0] < w[1]), "ascending");
    let narrowed = search("repo", Some(&matched));
    let fresh = search("repo", None);
    assert_eq!(paths(&narrowed.hits), paths(&fresh.hits));
    assert_eq!(narrowed.matched, fresh.matched);
    assert!(!narrowed.hits.is_empty());
}

#[test]
fn cancel_stops_early() {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\", vec![dir("a")]);
    fs.insert_dir(r"C:\a", vec![file("x")]);
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(true),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    // Only the root itself.
    assert_eq!(index.len(), 1);
}

/// Typing on: the caller cancels the previous query, which stops scanning and reports so
/// (no partial results that look complete, nothing kept for narrowing).
#[test]
fn cancelled_queries_stop_scanning() {
    let index = flat(200_000);
    let query = q("rprt");
    let search = |cancel: &AtomicBool| {
        index.search(&Search {
            query: &query,
            limit: 50,
            show_hidden: false,
            threads: 4,
            within: None,
            collect_matched: true,
            cancel: Some(cancel),
        })
    };
    let done = search(&AtomicBool::new(false));
    assert!(!done.cancelled);
    assert_eq!(done.hits.len(), 50);
    assert_eq!(done.matched.map(|m| m.len()), Some(200_000));
    let gave_up = search(&AtomicBool::new(true));
    assert!(gave_up.cancelled);
    assert!(gave_up.hits.is_empty() && gave_up.matched.is_none());
}

/// Queries run on threads kept between them, each reusing its scratch space, instead of a
/// fresh thread (and matcher) per core for every keystroke.
#[test]
fn queries_reuse_scan_threads() {
    let index = flat(100_000);
    let cpus = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    for text in ["r", "re", "rep", "repo", "repor", "report"].repeat(5) {
        assert!(!index.find(&q(text), 10, false, cpus).is_empty(), "{text}");
    }
    let created = WORK_CREATED.load(Ordering::Relaxed);
    assert!(
        created <= cpus,
        "30 queries on {cpus} threads made {created} scratch spaces"
    );
}

}

mod sizes {
//! Tests of folder sizes summed from the index.

use std::sync::atomic::Ordering;

use super::*;
use crate::fake::FakeFs;
use crate::journal::Journal;

fn sized(name: &str, size: u64) -> Entry {
    Entry::new(name, EntryKind::File, size, None, 0)
}

/// A tree with every kind of thing the size rules care about.
fn size_tree() -> Arc<FakeFs> {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\w",
        vec![
            dir("app"),
            dir("docs"),
            dir("$Recycle.Bin"),
            sized("top.txt", 5),
            Entry::new("jdocs", EntryKind::Link { is_dir: true }, 0, None, 0),
        ],
    );
    fs.insert_dir(
        r"C:\w\app",
        vec![
            sized("Cargo.toml", 10),
            dir("src"),
            dir("target"),
            dir("node_modules"),
            // A file symlink: links never count.
            Entry::new("link.txt", EntryKind::Link { is_dir: false }, 0, None, 0),
            // Hidden + system folder: not indexed, still counted by a walk.
            Entry::new("sys", EntryKind::Dir, 0, None, 0x6),
        ],
    );
    fs.insert_dir(
        r"C:\w\app\src",
        vec![sized("main.rs", 100), sized("lib.rs", 200)],
    );
    fs.insert_dir(r"C:\w\app\target", vec![sized("app.exe", 1000)]);
    fs.insert_dir(r"C:\w\app\node_modules", vec![sized("x.js", 3000)]);
    fs.insert_dir(r"C:\w\app\sys", vec![sized("s.bin", 7)]);
    fs.insert_dir(r"C:\w\docs", vec![sized("a.pdf", 50), dir("old")]);
    fs.insert_dir(r"C:\w\docs\old", vec![sized("b.pdf", 60)]);
    fs.insert_dir(r"C:\w\$Recycle.Bin", vec![sized("gone", 9)]);
    fs
}

fn walked(fs: &FakeFs, path: &str) -> u64 {
    crate::dirsize::dir_size(fs, Path::new(path), &AtomicBool::new(false))
        .unwrap()
        .bytes
}

/// Index sums plus walking what it reports unindexed: same as walking everything.
fn from_index(
    index: &Index,
    fs: &FakeFs,
    dir: &str,
    delta: Option<&Delta>,
) -> Vec<(String, u64, u64)> {
    let cancel = AtomicBool::new(false);
    let mut out: Vec<(String, u64, u64)> = index
        .child_dir_sizes(Path::new(dir), delta, &cancel)
        .unwrap()
        .into_iter()
        .map(|c| {
            let mut size = c.size;
            for u in &c.unindexed {
                let w = crate::dirsize::dir_size(fs, u, &cancel).unwrap();
                size.bytes += w.bytes;
                size.files += w.files;
            }
            (c.name, size.bytes, size.files)
        })
        .collect();
    out.sort();
    out
}

/// The Properties count from the index (totals, categories, space on disk, folders, each
/// folder inside), with the folders it skips walked: the same as walking everything.
#[test]
fn usage_from_the_index_matches_a_walk() {
    let fs = size_tree();
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\w")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        true,
    );
    let cancel = AtomicBool::new(false);
    let cluster = 4096;
    let (direct, children) = index
        .usage_below(Path::new(r"C:\w"), None, cluster, &cancel)
        .unwrap();
    let mut total = direct;
    let mut sizes: Vec<(String, u64)> = Vec::new();
    // All the unindexed folders of all the children in one pass.
    let roots: Vec<(PathBuf, usize)> = children
        .iter()
        .enumerate()
        .flat_map(|(i, c)| c.unindexed.iter().map(move |u| (u.clone(), i)))
        .collect();
    let walked = crate::dirsize::usage_of_many(
        fs.as_ref(),
        roots,
        children.len(),
        cluster,
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    for (child, more) in children.into_iter().zip(walked) {
        let mut usage = child.usage;
        usage += more;
        total += usage;
        sizes.push((child.name, usage.bytes));
    }
    sizes.sort();
    let walk = crate::dirsize::usage(
        fs.as_ref(),
        Path::new(r"C:\w"),
        cluster,
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(total, walk.usage, "totals, categories, on disk and folders");
    let mut walked: Vec<(String, u64)> = walk
        .children
        .iter()
        .map(|(p, bytes)| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                *bytes,
            )
        })
        .collect();
    walked.sort();
    assert_eq!(sizes, walked, "each folder inside");
}

/// Files added or changed right in the folder after the build (a fresh download) count: the
/// index's old copy of a changed one is left out, the new size goes in.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn usage_from_the_index_counts_files_changed_since_the_build() {
    let fs = size_tree();
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\w")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        true,
    );
    let seen = |size| Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size,
        modified: 0,
    };
    let changes: Changes = vec![
        (PathBuf::from(r"C:\w\download.iso"), Some(seen(2_000))),
        (PathBuf::from(r"C:\w\top.txt"), Some(seen(50))),
    ];
    let (index, delta) = with_changes(index, &changes);
    let cancel = AtomicBool::new(false);
    let (direct, _) = index
        .usage_below(Path::new(r"C:\w"), Some(&delta), 4096, &cancel)
        .unwrap();
    assert_eq!(direct.files, 2, "top.txt once, plus the download");
    assert_eq!(direct.bytes, 2_050);
}

/// A tree with build folders (one inside another, one with a hidden system folder the
/// listing doesn't go into) and an excluded folder, for the totals of skipped folders.
fn skipped_tree() -> Arc<FakeFs> {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\w",
        vec![dir("app"), dir("docs"), dir("vm"), sized("top.txt", 5)],
    );
    fs.insert_dir(
        r"C:\w\app",
        vec![
            sized("Cargo.toml", 10),
            dir("src"),
            dir("target"),
            dir("node_modules"),
            Entry::new("sys", EntryKind::Dir, 0, None, 0x6),
        ],
    );
    fs.insert_dir(r"C:\w\app\src", vec![sized("main.rs", 100)]);
    fs.insert_dir(
        r"C:\w\app\target",
        vec![
            sized("app.exe", 1000),
            dir("debug"),
            Entry::new("locked", EntryKind::Dir, 0, None, 0x6),
        ],
    );
    fs.insert_dir(r"C:\w\app\target\debug", vec![sized("app.pdb", 4000)]);
    fs.insert_dir(r"C:\w\app\target\locked", vec![sized("l.bin", 11)]);
    fs.insert_dir(
        r"C:\w\app\node_modules",
        vec![sized("x.js", 3000), dir("lodash")],
    );
    fs.insert_dir(
        r"C:\w\app\node_modules\lodash",
        vec![sized("l.js", 20), dir("node_modules")],
    );
    fs.insert_dir(
        r"C:\w\app\node_modules\lodash\node_modules",
        vec![sized("n.js", 7)],
    );
    fs.insert_dir(r"C:\w\app\sys", vec![sized("s.bin", 7)]);
    fs.insert_dir(r"C:\w\docs", vec![sized("a.pdf", 50)]);
    fs.insert_dir(r"C:\w\vm", vec![sized("disk.vhdx", 5 << 32), dir("snap")]);
    fs.insert_dir(r"C:\w\vm\snap", vec![sized("s.avhdx", 300)]);
    fs
}

/// The index built from a listing of [`skipped_tree`], skipping build folders and `vm`.
fn listed_skipping(fs: &FakeFs) -> Index {
    let journal = crate::journal::FakeJournal::new(1);
    journal.set_listing_from(fs, r"C:\w");
    let list = move |root: &Path, sink: ListSink| journal.list(root, sink);
    Index::build_listed(
        fs,
        &[PathBuf::from(r"C:\w")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        &BuildRules {
            skip_build_dirs: true,
            excluded: vec![PathBuf::from(r"C:\w\vm")],
            ..BuildRules::default()
        },
        &list,
    )
}

/// A count from the index (what the walk counts of each child added: the folders it has no
/// contents for walked, its skipped folders' totals) and the folders walked.
fn counted(
    index: &Index,
    fs: &FakeFs,
    delta: Option<&Delta>,
) -> (crate::dirsize::Usage, Vec<String>) {
    let cancel = AtomicBool::new(false);
    let (mut total, children) = index
        .usage_below(Path::new(r"C:\w"), delta, SKIPPED_CLUSTER, &cancel)
        .unwrap();
    let mut walked = Vec::new();
    for child in children {
        total += child.usage;
        for (_, usage) in &child.skipped {
            total += *usage;
        }
        for path in &child.unindexed {
            let space =
                crate::dirsize::usage(fs, path, SKIPPED_CLUSTER, &cancel, &mut |_| {}).unwrap();
            total += space.usage;
            walked.push(path.display().to_string());
        }
    }
    walked.sort();
    (total, walked)
}

/// A whole-volume listing has the contents of the folders the rules skip: the index counts
/// them while it's built (build folders, one inside another, an exclusion), so a count walks
/// only what the listing doesn't go into (a hidden system folder, and the build folder that
/// has one) and gets what walking everything gets. The totals survive saving, mapping and
/// folding changes in; an index built by walking has none.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn skipped_folders_are_counted_from_the_listing() {
    let fs = skipped_tree();
    let index = listed_skipping(&fs);
    assert!(
        !all_paths(&index).iter().any(|p| p.ends_with("x.js")),
        "build folders' contents aren't indexed"
    );
    let cancel = AtomicBool::new(false);
    let walk = |fs: &FakeFs| {
        crate::dirsize::usage(
            fs,
            Path::new(r"C:\w"),
            SKIPPED_CLUSTER,
            &cancel,
            &mut |_| {},
        )
        .unwrap()
        .usage
    };
    let want_walked = [r"C:\w\app\sys", r"C:\w\app\target"];
    let (total, walked) = counted(&index, &fs, None);
    assert_eq!(total, walk(&fs), "totals, categories, on disk, folders");
    assert_eq!(walked, want_walked);
    let mut skipped: Vec<String> = index
        .skipped_ids
        .iter()
        .filter(|&&id| index.skipped_usage(id).is_some())
        .map(|&id| index.path_of(id).display().to_string())
        .collect();
    skipped.sort();
    assert_eq!(skipped, [r"C:\w\app\node_modules", r"C:\w\vm"]);

    // Saved, read back and mapped.
    let dir = std::env::temp_dir().join(format!("arke-index-skipped-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let copied = Index::read_from(&mut bytes.as_slice()).unwrap();
    let mapped = Index::open(&path).unwrap();
    for again in [&copied, &mapped] {
        assert_eq!(
            counted(again, &fs, None),
            (total, want_walked.map(String::from).to_vec())
        );
    }
    drop(mapped);
    let _ = std::fs::remove_dir_all(&dir);

    // A file added after the build, folded in: the totals stay with their folders.
    fs.add_file(Path::new(r"C:\w\docs"), "new.pdf", 70);
    let changes: Changes = vec![(
        PathBuf::from(r"C:\w\docs\new.pdf"),
        Some(Seen {
            is_dir: false,
            hidden: false,
            cloud: false,
            attrs: 0,
            size: 70,
            modified: 0,
        }),
    )];
    let (index, delta) = with_changes(index, &changes);
    let merged = index
        .merged(Some(&delta), None, &BuildRules::default(), &cancel)
        .unwrap()
        .index;
    let (total, walked) = counted(&merged, &fs, None);
    assert_eq!(total, walk(&fs));
    assert_eq!(walked, want_walked);

    // Built by walking: nothing counted, the skipped folders are walked.
    let walked_index = Index::build_listed(
        fs.as_ref(),
        &[PathBuf::from(r"C:\w")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        &BuildRules {
            skip_build_dirs: true,
            excluded: vec![PathBuf::from(r"C:\w\vm")],
            ..BuildRules::default()
        },
        &|_, _| Err(io::ErrorKind::Unsupported.into()),
    );
    assert!(walked_index.skipped_ids.is_empty());
    let (total, walked) = counted(&walked_index, &fs, None);
    assert_eq!(total, walk(&fs));
    assert_eq!(
        walked,
        [
            r"C:\w\app\node_modules",
            r"C:\w\app\sys",
            r"C:\w\app\target",
            r"C:\w\vm"
        ]
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn folder_sizes_from_the_index_match_a_walk() {
    let fs = size_tree();
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\w")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        true,
    );
    let none: Option<&Delta> = None;
    let sizes = from_index(&index, &fs, r"C:\w", none);
    assert_eq!(
        sizes,
        [
            ("$Recycle.Bin".to_string(), 9, 1),
            ("app".to_string(), 4317, 6),
            ("docs".to_string(), 110, 2),
        ],
        "the junction is skipped, as by the walker"
    );
    for (name, bytes, _) in &sizes {
        assert_eq!(*bytes, walked(&fs, &format!(r"C:\w\{name}")), "{name}");
    }
    // Any letter case finds the folder; folders the index has no contents for don't resolve.
    assert_eq!(from_index(&index, &fs, r"c:\W\APP", none).len(), 4);
    let cancel = AtomicBool::new(false);
    assert!(
        index
            .child_dir_sizes(Path::new(r"C:\w\app\node_modules"), none, &cancel)
            .is_none()
    );
    assert!(
        index
            .child_dir_sizes(Path::new(r"C:\w\jdocs"), none, &cancel)
            .is_none()
    );
    assert!(
        index
            .child_dir_sizes(Path::new(r"C:\other"), none, &cancel)
            .is_none()
    );
    cancel.store(true, Ordering::Relaxed);
    assert!(
        index
            .child_dir_sizes(Path::new(r"C:\w"), none, &cancel)
            .is_none()
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn folder_sizes_follow_the_delta() {
    let fs = size_tree();
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\w")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        true,
    );
    let file = |size| {
        Some(Seen {
            is_dir: false,
            hidden: false,
            cloud: false,
            attrs: 0,
            size,
            modified: 0,
        })
    };
    // Modified, deleted, a deleted folder, new files in an old and in a new folder, and a
    // change inside a folder that is walked anyway (not recorded: it can't count twice).
    let changes: Changes = vec![
        (PathBuf::from(r"C:\w\app\src\main.rs"), file(150)),
        (PathBuf::from(r"C:\w\app\src\lib.rs"), None),
        (PathBuf::from(r"C:\w\docs\old"), None),
        (PathBuf::from(r"C:\w\docs\new.pdf"), file(1)),
        (PathBuf::from(r"C:\w\fresh\a.txt"), file(2)),
        (PathBuf::from(r"C:\w\app\sys\s2.bin"), file(1000)),
        (PathBuf::from(r"C:\w\top2.txt"), file(1000)),
    ];
    let (index, delta) = with_changes(index, &changes);
    assert_eq!(
        from_index(&index, &fs, r"C:\w", Some(&delta)),
        [
            ("$Recycle.Bin".to_string(), 9, 1),
            ("app".to_string(), 4317 + 50 - 200, 5),
            ("docs".to_string(), 51, 2),
            ("fresh".to_string(), 2, 1),
        ]
    );
    // A removed folder (or one under it) has no size.
    assert!(
        index
            .child_dir_sizes(
                Path::new(r"C:\w\docs\old"),
                Some(&delta),
                &AtomicBool::new(false)
            )
            .is_none()
    );
}

}

mod speed {
//! Benchmarks, run by hand (`--ignored`).

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::Ordering;

use super::*;
use crate::index::search::{FORCE_FIRST_PASS, Needle};

/// Folder sizes from the index vs walking (`cargo test --release -p arke-core -- --ignored
/// --nocapture folder_size_speed`). Builds a tree under `%TEMP%` and removes it afterwards.
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn folder_size_speed() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let root = tmp_dir.path().to_path_buf();
    for top in 0..20 {
        for sub in 0..50 {
            let dir = root
                .join(format!("top{top:02}"))
                .join(format!("sub{sub:02}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..100 {
                std::fs::write(dir.join(format!("f{f:03}.txt")), [0u8; 10]).unwrap();
            }
        }
    }
    let fs = crate::fs::RealFs;
    let cancel = AtomicBool::new(false);
    let t = std::time::Instant::now();
    let mut walked = 0;
    for top in 0..20 {
        walked += crate::dirsize::dir_size(&fs, &root.join(format!("top{top:02}")), &cancel)
            .unwrap()
            .bytes;
    }
    let walk_time = t.elapsed();
    let t = std::time::Instant::now();
    let index = Index::build(
        &fs,
        std::slice::from_ref(&root),
        8,
        &cancel,
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let build_time = t.elapsed();
    let t = std::time::Instant::now();
    let sizes = index.child_dir_sizes(&root, None, &cancel).unwrap();
    let index_time = t.elapsed();
    let from_index: u64 = sizes.iter().map(|c| c.size.bytes).sum();
    assert_eq!(from_index, walked);
    println!(
        "{} files in 20 folders: walk {walk_time:?}, index pass {index_time:?} \
         (one-off build {build_time:?})",
        index.len()
    );
    // The pass over a large index, for a folder near the root.
    let mut big = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let top = big.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let mut dirs = vec![top];
    for i in 0..20_000u32 {
        let parent = dirs[(i as usize) / 20];
        dirs.push(big.push(parent, &format!("d{i}"), FLAG_DIR, 0, 0).unwrap());
    }
    for i in 0..3_000_000u32 {
        big.push(dirs[i as usize % dirs.len()], &format!("f{i}"), 0, 10, 0);
    }
    let t = std::time::Instant::now();
    let sizes = big
        .child_dir_sizes(Path::new(r"C:\"), None, &cancel)
        .unwrap();
    println!(
        "{} items: {} subfolders of C:\\ in {:?}",
        big.len(),
        sizes.len(),
        t.elapsed()
    );
    // What the Properties window asks for a whole drive: categories and space on disk too.
    let t = std::time::Instant::now();
    let (_, usage) = big
        .usage_below(Path::new(r"C:\"), None, 4096, &cancel)
        .unwrap();
    println!(
        "{} items: Properties usage of C:\\ ({} folders inside) in {:?}",
        big.len(),
        usage.len(),
        t.elapsed()
    );
}

/// Builds an index from `text`, one full path per line (a trailing `\` marks a folder; a path
/// that has children is a folder anyway). Sizes are made up from the name length. Returns the
/// index and its distinct names.
fn index_from_paths(text: &str) -> (Index, HashSet<&str>) {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut index = Index::default();
    index.reserve(lines.len(), text.len() / 4);
    // Every path added so far (slices of `text`) -> its id.
    let mut ids: HashMap<&str, u32> = HashMap::with_capacity(lines.len());
    let mut unique: HashSet<&str> = HashSet::new();
    for line in lines {
        let folder_line = line.ends_with('\\');
        let path = line.trim_end_matches('\\');
        let Some(cut) = path.find('\\') else {
            continue;
        };
        let root = &line[..=cut];
        let mut parent = if let Some(&id) = ids.get(root) {
            id
        } else {
            let Some(id) = index.push(NO_PARENT, root, FLAG_DIR, 0, 0) else {
                break;
            };
            index.roots.push(PathBuf::from(root));
            ids.insert(root, id);
            unique.insert(root);
            id
        };
        let parts: Vec<&str> = path[cut + 1..].split('\\').collect();
        let last = parts.len().saturating_sub(1);
        let mut start = cut + 1;
        for (k, part) in parts.into_iter().enumerate() {
            let end = start + part.len();
            let key = &path[..end];
            start = end + 1;
            if part.is_empty() {
                continue;
            }
            let folder = k < last || folder_line;
            if let Some(&id) = ids.get(key) {
                if folder {
                    index.nodes.owned()[id as usize].add_flags(FLAG_DIR);
                }
                parent = id;
                continue;
            }
            let (flags, size) = if folder {
                (FLAG_DIR, 0)
            } else {
                (0, part.len() as u64 * 1000)
            };
            let Some(id) = index.push(parent, part, flags, size, 0) else {
                break;
            };
            ids.insert(key, id);
            unique.insert(part);
            parent = id;
        }
    }
    index.dedup = None;
    index.shrink_to_fit();
    (index, unique)
}

/// Whole-index numbers from a real disk's paths, the same code on every branch, so runs can
/// be compared: set `ARKE_INDEX_BENCH_NAMES` to a UTF-8 file with one full path per line
/// (`index_from_paths`) and run `cargo test --release -p arke-core -- --ignored --nocapture
/// index_bench_from_paths`. Prints the sizes, build and load times, and per query the median
/// of 20 runs with a checksum of the hits (equal checksums: equal results).
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its numbers"
)]
fn index_bench_from_paths() {
    use std::fmt::Write as _;
    let Ok(list) = std::env::var("ARKE_INDEX_BENCH_NAMES") else {
        println!("set ARKE_INDEX_BENCH_NAMES to a file with one full path per line");
        return;
    };
    let text = std::fs::read_to_string(&list).unwrap();
    let mb = |bytes: usize| bytes as f64 / 1e6;

    let t = std::time::Instant::now();
    let (built, unique) = index_from_paths(&text);
    let build_time = t.elapsed();
    println!(
        "items {}, unique names {}, build {build_time:.2?} (includes parsing the list)",
        built.len(),
        unique.len()
    );
    println!(
        "memory: heap {:.1} MB (all columns), name storage {:.1} MB, nodes {:.1} MB",
        mb(built.heap_bytes()),
        mb(built.name_bytes()),
        mb(built.len() * size_of::<Node>())
    );

    let dir = std::env::temp_dir().join(format!("arke-index-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("index.bin");
    {
        let mut w = io::BufWriter::new(std::fs::File::create(&path).unwrap());
        built.write_to(&mut w).unwrap();
        w.flush().unwrap();
    }
    let file_size = std::fs::metadata(&path).unwrap().len();
    drop(built);
    let t = std::time::Instant::now();
    let index = Index::open(&path).unwrap();
    let load_time = t.elapsed();
    println!(
        "saved file {:.1} MB, load (map and validate, file cached) {load_time:.2?}",
        file_size as f64 / 1e6
    );

    // Longest name, ties broken by the text: the same "rare long name" on every branch.
    let longest = unique
        .iter()
        .copied()
        .max_by_key(|n| (n.len(), *n))
        .unwrap_or("x")
        .to_owned();
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    for text in ["a", "png", longest.as_str(), "報告", r"windows\dll"] {
        let query = q(text);
        let hits = index.find(&query, 100, false, threads);
        let mut listed = String::new();
        for h in &hits {
            let _ = writeln!(listed, "{}|{}", h.score, h.path.display());
        }
        let mut times: Vec<Duration> = (0..20)
            .map(|_| {
                let t = std::time::Instant::now();
                std::hint::black_box(index.find(&query, 100, false, threads));
                t.elapsed()
            })
            .collect();
        times.sort_unstable();
        println!(
            "{:>24}: {:>3} hits, checksum {:016x}, median {:>9.2?} ({threads} threads)",
            text.chars().take(24).collect::<String>(),
            hits.len(),
            name_hash(&listed),
            times[times.len() / 2]
        );
    }
    drop(index);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Where the first pass over the distinct names stops paying, from a real disk's paths (the
/// list `index_bench_from_paths` takes, `ARKE_INDEX_BENCH_NAMES`): `cargo test --release -p
/// arke-core -- --ignored --nocapture first_pass_crossover`. Per query of short terms: the
/// share of names the char mask lets through, the median of 20 runs with the first pass and
/// item by item, and which one `first_pass_pays` picks. [`BROAD_SHARE`] should sit where the
/// faster one changes.
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its numbers"
)]
fn first_pass_crossover() {
    let Ok(list) = std::env::var("ARKE_INDEX_BENCH_NAMES") else {
        println!("set ARKE_INDEX_BENCH_NAMES to a file with one full path per line");
        return;
    };
    let paths = std::fs::read_to_string(&list).unwrap();
    let (index, unique) = index_from_paths(&paths);
    println!("items {}, unique names {}", index.len(), unique.len());
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let letters: Vec<String> = ('a'..='z').map(String::from).collect();
    let more = [
        "ab",
        "er",
        "in",
        "st",
        "zq",
        "e s",
        "a ext:txt",
        "1",
        "_",
        ".",
    ];
    for text in letters.iter().map(String::as_str).chain(more) {
        let query = q(text);
        let (_, name) = split_query(query.text.trim());
        let (passed, sampled) = index.mask_share(Needle::new(name));
        let median = |on: Option<bool>| {
            let mut times: Vec<Duration> = (0..20)
                .map(|_| {
                    FORCE_FIRST_PASS.set(on);
                    let t = std::time::Instant::now();
                    std::hint::black_box(index.find(&query, 100, false, threads));
                    let took = t.elapsed();
                    FORCE_FIRST_PASS.set(None);
                    took
                })
                .collect();
            times.sort_unstable();
            times[times.len() / 2]
        };
        let (two_pass, per_item, auto) = (median(Some(true)), median(Some(false)), median(None));
        let picks = index.first_pass_pays(name, Some(Needle::new(name)));
        println!(
            "{text:>10}: mask share {:>5.1}%, first pass {two_pass:>9.2?}, item by item \
             {per_item:>9.2?}, picked {} ({auto:>9.2?})",
            100.0 * passed as f64 / sampled.max(1) as f64,
            if picks { "first pass" } else { "item by item" }
        );
    }
}

/// Query speed over many items (`cargo test -p arke-core -- --ignored --nocapture
/// index_speed`).
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn index_speed() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    // A CJK word keeps the non-ASCII match path in the measurement.
    let words = [
        "report",
        "photo",
        "季報告",
        "main",
        "readme",
        "cargo",
        "index",
        "src",
    ];
    for i in 0..2_000_000u32 {
        let name = format!(
            "{}_{i:07}.{}",
            words[i as usize % words.len()],
            ["txt", "rs", "jpg"][i as usize % 3]
        );
        index.push(root + i / 1000, &name, 0, u64::from(i), 1_700_000_000 + i);
    }
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    // Median of many runs: one keystroke is one query, so this is the per-keystroke latency.
    let median = |text: &str| {
        let query = q(text);
        let mut times: Vec<Duration> = (0..41)
            .map(|_| {
                let t = std::time::Instant::now();
                std::hint::black_box(index.find(&query, 50, false, threads));
                t.elapsed()
            })
            .collect();
        times.sort_unstable();
        times[times.len() / 2]
    };
    for text in [
        "r",
        "rp",
        "rprt",
        "季報",
        "main_00012",
        "zzzz",
        "ext:rs size:>1000000",
    ] {
        let hits = index.find(&q(text), 50, false, threads).len();
        println!(
            "{text:>22}: {hits:>2} hits, median {:>9.2?} ({threads} threads, {} items)",
            median(text),
            index.len()
        );
    }
    // A small index, where getting the scan going weighs the most.
    let small = Index {
        nodes: Column::Owned(index.nodes[..40_000].to_vec()),
        // index_speed's sizes are all small.
        sizes: Column::Owned(index.sizes[..40_000].to_vec()),
        mtimes: Column::Owned(index.mtimes[..40_000].to_vec()),
        attrs: Column::Owned(index.attrs[..40_000].to_vec()),
        names: Names::Owned(index.names.to_string()),
        name_marks: Column::Owned(index.name_marks.to_vec()),
        name_count: index.name_count,
        roots: index.roots.clone(),
        ..Index::default()
    };
    let zzzz = q("zzzz");
    let mut times: Vec<Duration> = (0..201)
        .map(|_| {
            let t = std::time::Instant::now();
            std::hint::black_box(small.find(&zzzz, 50, false, threads));
            t.elapsed()
        })
        .collect();
    times.sort_unstable();
    println!(
        "{:>22}: median {:>9.2?} ({} items)",
        "zzzz (small)",
        times[times.len() / 2],
        small.len()
    );
}

/// Comparing the folders of one batch of changes with a 4M-item index: one pass for all of them
/// (`cargo test --release -p arke-core -- --ignored --nocapture children_of_speed`).
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn children_of_speed() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let mut dirs = Vec::new();
    for d in 0..4000u32 {
        dirs.push(
            index
                .push(root, &format!("dir{d:04}"), FLAG_DIR, 0, 0)
                .unwrap(),
        );
    }
    for i in 0..4_000_000u32 {
        index.push(
            dirs[(i % 4000) as usize],
            &format!("file_{i:07}.txt"),
            0,
            1,
            0,
        );
    }
    for count in [1usize, 100, 2000] {
        let wanted: Vec<PathBuf> = (0..count)
            .map(|d| PathBuf::from(format!(r"C:\dir{:04}", d * 2 % 4000)))
            .collect();
        let t = std::time::Instant::now();
        let got = index.children_of(&wanted, &AtomicBool::new(false));
        println!(
            "children_of {count} folders in {} items: {:?} ({} children)",
            index.len(),
            t.elapsed(),
            got.iter().map(|(_, c)| c.len()).sum::<usize>()
        );
    }
}

/// Folding 100k changes into a 4M-item index, what replaces a full rebuild when the delta
/// fills up (`cargo test --release -p arke-core -- --ignored --nocapture merge_speed`).
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn merge_speed() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let mut dirs = Vec::new();
    for d in 0..4000u32 {
        dirs.push(
            index
                .push(root, &format!("dir{d:04}"), FLAG_DIR, 0, 0)
                .unwrap(),
        );
    }
    for i in 0..4_000_000u32 {
        index.push(
            dirs[(i % 4000) as usize],
            &format!("file_{i:07}.txt"),
            0,
            1,
            0,
        );
    }
    let seen = Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 7,
        modified: 0,
    };
    let mut changes: Changes = Vec::with_capacity(100_000);
    for i in 0..100_000u32 {
        let path = PathBuf::from(format!(r"C:\dir{:04}\file_{i:07}.txt", i % 4000));
        // Half changed in place, a quarter deleted, a quarter new.
        let seen = match i % 4 {
            0 | 1 => Some(seen),
            2 => None,
            _ => {
                changes.push((
                    PathBuf::from(format!(r"C:\dir{:04}\new_{i:07}.txt", i % 4000)),
                    Some(seen),
                ));
                continue;
            }
        };
        changes.push((path, seen));
    }
    let t = std::time::Instant::now();
    let (index, delta) = with_changes(index, &changes);
    println!("recorded {} changes: {:?}", changes.len(), t.elapsed());
    let t = std::time::Instant::now();
    let merged = index
        .merged(
            Some(&delta),
            None,
            &BuildRules::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
    println!(
        "merged {} changes into {} items: {:?} ({} items after, {} unplaced)",
        changes.len(),
        index.len(),
        t.elapsed(),
        merged.index.len(),
        merged.unplaced.len()
    );
}

/// Fast typing: four queries 2 ms apart, each on its own thread like the app's. Latency of
/// the last one, with the earlier ones left running or cancelled (`cargo test --release -p
/// arke-core -- --ignored --nocapture typing_burst_speed`).
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn typing_burst_speed() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    for i in 0..2_000_000u32 {
        let name = format!("{}_{i:07}.txt", ["report", "photo", "main"][i as usize % 3]);
        index.push(root + i / 1000, &name, 0, u64::from(i), 0);
    }
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let texts = ["r", "rp", "rpr", "rprt"].map(q);
    for cancel in [false, true] {
        let mut last: Vec<Duration> = (0..21)
            .map(|_| {
                let flags: Vec<AtomicBool> = texts.iter().map(|_| AtomicBool::new(false)).collect();
                std::thread::scope(|scope| {
                    let mut handles = Vec::new();
                    for (k, query) in texts.iter().enumerate() {
                        if cancel && k > 0 {
                            flags[k - 1].store(true, Ordering::Relaxed);
                        }
                        let flag = &flags[k];
                        let index = &index;
                        let started = std::time::Instant::now();
                        handles.push(scope.spawn(move || {
                            index.search(&Search {
                                query,
                                limit: 50,
                                show_hidden: false,
                                threads,
                                within: None,
                                collect_matched: false,
                                cancel: Some(flag),
                            });
                            started.elapsed()
                        }));
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    handles.pop().unwrap().join().unwrap()
                })
            })
            .collect();
        last.sort_unstable();
        println!(
            "typing burst, earlier queries {}: last query median {:>9.2?}",
            if cancel { "cancelled" } else { "left running" },
            last[last.len() / 2]
        );
    }
}

/// Cost of the final ranking (`crate::rank`) on top of a query over 1M items, with a full
/// visit history (`cargo test --release -p arke-core -- --ignored --nocapture rank_speed`).
#[test]
#[ignore = "benchmark; run manually"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn rank_speed() {
    use crate::frecency::Frecency;
    use crate::rank::{RankSignals, Stat, frecent_hits, merge};
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    // 1000 folders of 1000 files; many identical names, like README.md on a developer disk.
    let words = [
        "report",
        "photo",
        "readme",
        "main",
        "index",
        "季報告",
        "cargo",
        "notes",
    ];
    let mut dirs = Vec::new();
    for d in 0..1000u32 {
        dirs.push(
            index
                .push(root, &format!("dir{d:04}"), FLAG_DIR, 0, 0)
                .unwrap(),
        );
    }
    for i in 0..1_000_000u32 {
        let w = words[i as usize % words.len()];
        let name = if i % 7 == 0 {
            format!("{w}.md")
        } else {
            format!("{w}_{i:07}.txt")
        };
        index.push(
            dirs[(i / 1000) as usize],
            &name,
            0,
            u64::from(i),
            1_700_000_000 + i,
        );
    }
    let now = 1_800_000_000;
    let mut history = Frecency::default();
    for i in 0..crate::frecency::MAX_ITEMS as u32 {
        let w = words[i as usize % words.len()];
        history.record(
            Path::new(&format!(r"C:\dir{:04}\{w}.md", i % 1000)),
            false,
            now + u64::from(i) * 60,
        );
    }
    let snapshot = Arc::new(history.snapshot(now + 86_400));
    let signals = RankSignals::new(
        Some(Arc::clone(&snapshot)),
        Some(Path::new(r"C:\Users\me")),
        &[PathBuf::from(r"C:\Windows")],
    );
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let stat = |_: &Path| {
        Some(Stat {
            is_dir: false,
            size: 1,
            modified: None,
            hidden: false,
        })
    };
    for text in [
        "readme",
        "rprt",
        "季報",
        "main_00012",
        "notes ext:md",
        "zzzz",
    ] {
        let query = q(text);
        let mut search = Duration::MAX;
        let mut ranked = Duration::MAX;
        let mut out = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let hits = index.find(&query, 1000, false, threads);
            search = search.min(t.elapsed());
            let t = std::time::Instant::now();
            let extra = frecent_hits(&snapshot, &query, false, 32, |_| true, stat);
            out = merge(hits, extra, &query, &signals, 1000);
            ranked = ranked.min(t.elapsed());
        }
        println!(
            "{text:>14}: {:>4} hits, search {search:>9.2?}, rank {ranked:>9.2?}  {}",
            out.len(),
            out.first().map_or_default(|h| h.path.display().to_string())
        );
    }
}

/// Real disk (lists directories only, opens no files): `cargo test --release -p arke-core --
/// --ignored --nocapture real_drive_index`
#[test]
#[ignore = "benchmark; run manually (walks the whole local drive)"]
#[expect(
    clippy::print_stdout,
    reason = "a benchmark run by hand prints its timings"
)]
fn real_drive_index() {
    let roots: Vec<PathBuf> = std::env::var("ARKE_INDEX_ROOTS")
        .unwrap_or_else(|_| r"C:\".into())
        .split(';')
        .map(PathBuf::from)
        .collect();
    let threads = 8;
    let t = std::time::Instant::now();
    let index = Index::build(
        &crate::fs::RealFs,
        &roots,
        threads,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    println!(
        "build {roots:?}: {} items, {:.1} s, {:.0} MB (names {:.0} MB)",
        index.len(),
        t.elapsed().as_secs_f32(),
        index.heap_bytes() as f64 / 1e6,
        index.names.len() as f64 / 1e6
    );
    let mut bytes = Vec::new();
    let t = std::time::Instant::now();
    index.write_to(&mut bytes).unwrap();
    let back = Index::read_from(&mut bytes.as_slice()).unwrap();
    println!(
        "save+load: {:.0} MB, {:?} ({} items)",
        bytes.len() as f64 / 1e6,
        t.elapsed(),
        back.len()
    );
    let cpus = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    for text in [
        "cargo.toml",
        "rprt",
        "notepad",
        r"system32\drivers\etc",
        "zzzzqq",
        "ext:pdf size:>10mb",
        "dm:7d",
        "c",
        "ca",
        // Non-ASCII query path.
        "季報",
    ] {
        // Take the best of several runs (the first is affected by caching).
        let mut best = Duration::MAX;
        let mut hits = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            hits = index.find(&q(text), 50, false, cpus);
            best = best.min(t.elapsed());
        }
        println!(
            "{text:>24}: {:>2} hits, {:>8.2?}  {}",
            hits.len(),
            best,
            hits.first()
                .map_or_default(|h| h.path.display().to_string())
        );
    }
    // Narrow while typing: c -> ca -> car -> carg -> cargo.
    let mut within: Option<Vec<u32>> = None;
    for text in ["c", "ca", "car", "carg", "cargo"] {
        let narrowable = text.len() >= 3;
        let t = std::time::Instant::now();
        let query = q(text);
        let result = index.search(&Search {
            query: &query,
            limit: 50,
            show_hidden: false,
            threads: cpus,
            within: within.as_deref(),
            collect_matched: narrowable,
            cancel: None,
        });
        println!(
            "{text:>24}: {:>8.2?}  narrowed to {}",
            t.elapsed(),
            result.matched.as_ref().map_or(0, Vec::len)
        );
        within = result.matched;
    }
}

}

mod storage {
//! Tests of the name pool and the node layout.

use super::*;
use crate::fake::FakeFs;
use crate::index::persist::{validate, validate_on};
use crate::index::search::char_mask;
use crate::index::storage::{MASK_BYTES, NAME_CHUNK, pool_entry, push_entry};

/// Identical names are stored once in the pool and paths stay correct.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn identical_names_are_stored_once() {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\", vec![dir("a"), dir("b")]);
    fs.insert_dir(r"C:\a", vec![file("index.js"), file("package.json")]);
    fs.insert_dir(
        r"C:\b",
        vec![file("index.js"), file("package.json"), file("other.txt")],
    );
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let unique = [r"C:\", "a", "b", "index.js", "package.json", "other.txt"];
    // Each one once, after its one-byte length.
    assert_eq!(
        index.names.len(),
        unique.iter().map(|s| entry_bytes(s)).sum::<usize>()
    );
    let mut hits = paths(&find(&index, "index.js", 10, false));
    hits.sort();
    assert_eq!(hits, [r"C:\a\index.js", r"C:\b\index.js"]);
}

#[test]
fn nodes_pack_the_parent_and_flags_into_eight_bytes() {
    let all = FLAG_DIR | FLAG_HIDDEN | FLAG_LINK | FLAG_PRUNED;
    let root = Node::new(NO_PARENT, 3, FLAG_DIR | FLAG_PRUNED);
    assert_eq!(
        (root.parent(), root.flags(), root.name),
        (NO_PARENT, FLAG_DIR | FLAG_PRUNED, 3)
    );
    let mut last = Node::new(PARENT_MASK - 1, u32::MAX, 0);
    assert_eq!((last.parent(), last.flags()), (PARENT_MASK - 1, 0));
    last.add_flags(FLAG_HIDDEN | FLAG_LINK);
    assert_eq!(
        (last.parent(), last.flags(), last.name),
        (PARENT_MASK - 1, FLAG_HIDDEN | FLAG_LINK, u32::MAX)
    );
    let first = Node::new(0, 0, all);
    assert_eq!((first.parent(), first.flags()), (0, all));
    assert_eq!(
        MAX_ITEMS, PARENT_MASK as usize,
        "ids stay below the root mark"
    );
}

/// Names go into the pool with their char mask and length (one byte up to 126 bytes, three
/// above), each entry starting on a multiple of 4.
#[test]
fn names_round_trip_through_the_pool() {
    let one_byte = "a".repeat(126);
    let three_bytes = "b".repeat(127);
    let longest_windows_name = "報".repeat(255);
    let longest = "c".repeat(NAME_MAX);
    let names = [
        "",
        "x",
        "季報告.pdf",
        one_byte.as_str(),
        three_bytes.as_str(),
        longest_windows_name.as_str(),
        longest.as_str(),
        "\u{1F600} emoji.txt",
        // Every bit of the mask, the top four (`.` `_` `-` space) included.
        "abcdefghijklmnopqrstuvwxyz 0._-é",
    ];
    let mut pool = Names::default();
    let mut starts = Vec::new();
    for name in names {
        starts.push(u32::try_from(pool.len()).unwrap());
        push_entry(&mut pool, name);
    }
    for (name, &at) in names.iter().zip(&starts) {
        assert_eq!(name_entry(&pool, at), Some(*name), "{}", name.len());
    }
    assert_eq!(
        pool.len(),
        names.iter().map(|n| entry_bytes(n)).sum::<usize>()
    );
    for (name, &at) in names.iter().zip(&starts) {
        let entry = pool_entry(&pool, at as usize).unwrap();
        assert_eq!(entry.mask, char_mask(name), "{name}");
        assert_eq!(entry.next % 4, 0);
    }
    assert_eq!(
        char_mask(names[8]),
        u32::MAX,
        "the last name sets every bit"
    );
    // Malformed entries are refused rather than misread.
    assert_eq!(name_entry(&pool, u32::try_from(pool.len()).unwrap()), None);
    assert_eq!(name_entry(&pool, starts[2] + 2), None, "inside a character");
    let mut cut = Names::default();
    push_entry(&mut cut, "abc");
    cut.truncate(3);
    assert_eq!(name_entry(&cut, 0), None, "cut short");

    // Too long for the pool: skipped, nothing stored.
    let mut index = flat(1);
    let before = (index.len(), index.name_bytes());
    assert_eq!(index.push(0, &"x".repeat(NAME_MAX + 1), 0, 0, 0), None);
    assert_eq!((index.len(), index.name_bytes()), before);
    assert!(index.push(0, &longest, 0, 0, 0).is_some());
}

/// The pool is split into pieces of NAME_CHUNK names; a failed listing that cuts the pool
/// back counts its names again, so later names still land in the right piece.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn name_marks_follow_the_pool() {
    let mut index = flat(3 * NAME_CHUNK as u32 + 5);
    assert_eq!(index.name_count, 3 * NAME_CHUNK + 6, "root and files");
    assert_eq!(index.name_marks.len(), 4);
    assert_eq!(index.name_marks[0], 0);
    let check = |index: &Index, marks: &[u32], count: usize| {
        validate_on(3, &index.nodes, index.names.as_bytes(), marks, count)
    };
    check(&index, &index.name_marks, index.name_count).unwrap();
    same_both_ways(&index, &q("report_0004"), false);

    // Cut back into the second piece.
    let cut = NAME_CHUNK + 10;
    let names_at_cut = index.nodes[cut].name as usize;
    index.truncate(cut, names_at_cut);
    assert_eq!((index.name_count, index.name_marks.len()), (cut, 2));
    for i in 0..NAME_CHUNK as u32 {
        index.push(0, &format!("again_{i:07}.txt"), 0, 1, 0);
    }
    assert_eq!(index.name_count, cut + NAME_CHUNK);
    assert_eq!(index.name_marks.len(), 3);
    check(&index, &index.name_marks, index.name_count).unwrap();
    for text in ["again_0001", "report_00041", "report", "zz"] {
        same_both_ways(&index, &q(text), false);
    }
    let hits = find(&index, "again_0004095", 5, false);
    assert_eq!(
        paths(&hits).first().map(String::as_str),
        Some(r"C:\again_0004095.txt")
    );

    // A mark off its entry, one missing or extra, or a wrong name count: refused.
    let marks = index.name_marks.to_vec();
    let mut moved = marks.clone();
    moved[1] += 4;
    assert!(check(&index, &moved, index.name_count).is_err(), "moved");
    assert!(
        check(&index, &marks[..2], index.name_count).is_err(),
        "missing"
    );
    let mut extra = marks.clone();
    extra.push(u32::try_from(index.names.len()).unwrap());
    assert!(check(&index, &extra, index.name_count).is_err(), "extra");
    assert!(
        check(&index, &marks, index.name_count + 1).is_err(),
        "count"
    );
    // A node pointing inside an entry: refused.
    let mut nodes = index.nodes.to_vec();
    nodes[1].name += 4;
    assert!(validate_on(3, &nodes, index.names.as_bytes(), &marks, index.name_count).is_err());
    assert!(validate(&[], b"", &[], 0).is_ok());
    // Not UTF-8 in a name: refused, whatever the threads.
    let mut pool = index.names.as_bytes().to_vec();
    pool[MASK_BYTES + 1] = 0xFF;
    for threads in [1, 3] {
        assert!(validate_on(threads, &index.nodes, &pool, &marks, index.name_count).is_err());
    }
}

}

mod tree {
//! Tests of what the index holds below a folder (`items_under`, `children_of`).

use std::sync::atomic::Ordering;

use super::*;
use crate::fake::FakeFs;

/// The items below a folder come with the changes seen since the build, and without hidden
/// ones (or what's inside hidden folders) unless asked for.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn items_under_a_folder_include_changes_and_leave_out_hidden_ones() {
    let fs = FakeFs::new();
    let hidden = |e: Entry| Entry {
        attributes: 0x2,
        ..e
    };
    fs.insert_dir(r"\\nas\s", vec![dir("docs"), dir("other")]);
    fs.insert_dir(
        r"\\nas\s\docs",
        vec![file("a.txt"), file("gone.txt"), hidden(dir(".cache"))],
    );
    fs.insert_dir(r"\\nas\s\docs\.cache", vec![file("c.bin")]);
    fs.insert_dir(r"\\nas\s\other", vec![file("x.txt")]);
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"\\nas\s")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let seen = Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 7,
        modified: 0,
    };
    let changes: Changes = vec![
        (PathBuf::from(r"\\nas\s\docs\gone.txt"), None),
        (PathBuf::from(r"\\nas\s\docs\new.txt"), Some(seen)),
        (PathBuf::from(r"\\nas\s\docs\a.txt"), Some(seen)),
    ];
    let (index, delta) = with_changes(index, &changes);
    let cancel = AtomicBool::new(false);
    let items = |show_hidden: bool| {
        let mut items: Vec<(String, u64)> = collect_under(
            &index,
            Path::new(r"\\nas\s\docs"),
            Some(&delta),
            show_hidden,
            &cancel,
        )
        .unwrap()
        .0
        .into_iter()
        .map(|(rel, entry)| (rel, entry.size))
        .collect();
        items.sort();
        items
    };
    let own = |list: &[(&str, u64)]| -> Vec<(String, u64)> {
        list.iter().map(|(p, s)| ((*p).to_owned(), *s)).collect()
    };
    assert_eq!(items(false), own(&[("a.txt", 7), ("new.txt", 7)]));
    assert_eq!(
        items(true),
        own(&[
            (".cache", 0),
            (r".cache\c.bin", 1),
            ("a.txt", 7),
            ("new.txt", 7)
        ])
    );
    assert!(
        collect_under(
            &index,
            Path::new(r"\\nas\elsewhere"),
            Some(&delta),
            true,
            &cancel
        )
        .is_none()
    );
}

/// Items come one at a time: the consumer can stop the pass, and a cancelled pass hands over
/// nothing more. A small folder in a large index only gets its own items.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn items_under_stream_and_stop_when_asked() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let big = index.push(root, "big", FLAG_DIR, 0, 0).unwrap();
    let small = index.push(root, "small", FLAG_DIR, 0, 0).unwrap();
    for i in 0..1000 {
        index.push(big, &format!("f{i}.txt"), 0, 1, 0);
    }
    index.push(small, "one.txt", 0, 1, 0);
    let sub = index.push(small, "sub", FLAG_DIR, 0, 0).unwrap();
    for i in 0..1000 {
        index.push(big, &format!("g{i}.txt"), 0, 1, 0);
    }
    index.push(sub, "two.txt", 0, 1, 0);
    let overlay: Option<&Delta> = None;
    let cancel = AtomicBool::new(false);
    let (mut items, unindexed) =
        collect_under(&index, Path::new(r"C:\small"), overlay, false, &cancel).unwrap();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let rels: Vec<&str> = items.iter().map(|(rel, _)| rel.as_str()).collect();
    assert_eq!(rels, ["one.txt", "sub", r"sub\two.txt"]);
    assert!(unindexed.is_empty());

    let mut seen = 0;
    let stopped = index.items_under(Path::new(r"C:\"), overlay, false, &cancel, &mut |_, _| {
        seen += 1;
        if seen == 10 {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    assert!(stopped.is_none());
    assert_eq!(seen, 10, "nothing after the break");

    cancel.store(true, Ordering::Relaxed);
    assert!(collect_under(&index, Path::new(r"C:\"), overlay, false, &cancel).is_none());
}

/// What [`Index::items_under`] hands over below `dir`, sorted: each item's relative path with
/// what its entry says, and the folders the index doesn't enter.
fn under_sorted(
    index: &Index,
    dir: &str,
    delta: Option<&Delta>,
    show_hidden: bool,
) -> Option<Under<String>> {
    let mut items = Vec::new();
    let tree = index.items_under(
        Path::new(dir),
        delta,
        show_hidden,
        &AtomicBool::new(false),
        &mut |rel, e| {
            let shown = format!(
                "{} {:?} {} {:?} {:#x}",
                e.name, e.kind, e.size, e.modified, e.attributes
            );
            items.push((rel.to_owned(), shown));
            std::ops::ControlFlow::Continue(())
        },
    )?;
    items.sort();
    let mut unindexed = tree.unindexed;
    unindexed.sort();
    Some((items, unindexed))
}

/// Two copies of `index` (through a save), the second with its children table.
fn with_and_without_table(index: &Index) -> (Index, Index) {
    let mut bytes = Vec::new();
    index.write_to(&mut bytes).unwrap();
    let plain = Index::read_from(&mut bytes.as_slice()).unwrap();
    let mut table = Index::read_from(&mut bytes.as_slice()).unwrap();
    table.index_children();
    assert!(table.has_children() && !plain.has_children());
    (plain, table)
}

/// The children table changes the cost, nothing else: below every folder of generated trees
/// (deep and shallow, hidden folders, links, build folders, snapshots), with and without
/// changes since the build, in any letter case, and after the changes are merged in, the
/// items and the folders not entered are the same through the table as through the full
/// pass.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "generates the trees and the changes, then compares every folder"
)]
fn items_under_through_the_table_equals_the_full_pass() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % u64::try_from(n).unwrap()).unwrap()
    };
    let hidden = |e: Entry| Entry {
        attributes: e.attributes | 0x2,
        ..e
    };
    for round in 0..12 {
        let fs = FakeFs::new();
        let root = format!(r"C:\r{round}");
        let mut queue = vec![root.clone()];
        let mut dirs = vec![root.clone()];
        let mut files = Vec::new();
        while let Some(folder) = queue.pop() {
            let depth = folder.matches('\\').count();
            let mut entries = Vec::new();
            for k in 0..next(7) {
                let entry = match next(9) {
                    0..=2 if depth < 6 => dir(&format!("d{k}")),
                    3 if depth < 6 => hidden(dir(&format!("h{k}"))),
                    4 => Entry::new(
                        &*format!("l{k}"),
                        EntryKind::Link { is_dir: true },
                        0,
                        None,
                        0,
                    ),
                    5 if k == 0 => dir("node_modules"),
                    5 if k == 1 => dir("#snapshot"),
                    6 => hidden(file(&format!("f{k}.txt"))),
                    _ => Entry {
                        size: u64::try_from(next(1000)).unwrap(),
                        attributes: [0, 0x1, 0x20, 0x4 | 0x20][next(4)],
                        ..file(&format!("F{k}.Txt"))
                    },
                };
                let path = format!(r"{folder}\{}", entry.name);
                if entry.kind == EntryKind::Dir {
                    queue.push(path.clone());
                    dirs.push(path);
                } else {
                    files.push(path);
                }
                entries.push(entry);
            }
            fs.insert_dir(&folder, entries);
        }
        let built = Index::build(
            fs.as_ref(),
            &[PathBuf::from(&root)],
            2,
            &AtomicBool::new(false),
            &BuildProgress::default(),
            &|| {},
            true,
        );
        let (plain, table) = with_and_without_table(&built);
        // Changes since: new items (some in new folders, some hidden), changed and removed ones.
        let mut overlay: Changes = Vec::new();
        let seen_as = |is_dir: bool, hidden: bool, size: u64| Seen {
            is_dir,
            hidden,
            cloud: false,
            attrs: if hidden { 2 } else { 8 },
            size,
            modified: 7,
        };
        for k in 0..next(8) {
            let d = &dirs[next(dirs.len())];
            match next(5) {
                0 => overlay.push((
                    PathBuf::from(format!(r"{d}\new{k}.txt")),
                    Some(seen_as(false, false, 3)),
                )),
                1 => {
                    overlay.push((
                        PathBuf::from(format!(r"{d}\nd{k}")),
                        Some(seen_as(true, k % 2 == 0, 0)),
                    ));
                    overlay.push((
                        PathBuf::from(format!(r"{d}\nd{k}\in.txt")),
                        Some(seen_as(false, false, 1)),
                    ));
                }
                2 if !files.is_empty() => {
                    let f = &files[next(files.len())];
                    overlay.push((PathBuf::from(f), Some(seen_as(false, false, 99))));
                }
                3 if !files.is_empty() => {
                    let f = &files[next(files.len())];
                    overlay.push((PathBuf::from(f), None));
                }
                _ if dirs.len() > 1 => {
                    let gone = &dirs[1 + next(dirs.len() - 1)];
                    overlay.push((PathBuf::from(gone), None));
                }
                _ => {}
            }
        }
        let mut asked = dirs.clone();
        asked.extend(dirs.iter().map(|d| d.to_uppercase()));
        asked.push(format!(r"{root}\missing"));
        asked.push(format!(r"{root}\node_modules"));
        for d in &asked {
            for show_hidden in [false, true] {
                assert_eq!(
                    under_sorted(&table, d, None, show_hidden),
                    under_sorted(&plain, d, None, show_hidden),
                    "round {round}, {d}, hidden shown: {show_hidden}"
                );
            }
        }
        // The changes recorded in a delta (the table needed), then merged in: what is below a
        // folder is the same either way, and built again after the merge.
        let (table, delta) = with_changes(table, &overlay);
        let rules = BuildRules {
            skip_build_dirs: true,
            ..BuildRules::default()
        };
        let cancel = AtomicBool::new(false);
        let merged = table
            .merged(Some(&delta), None, &rules, &cancel)
            .unwrap()
            .index;
        let (merged_plain, merged_table) = with_and_without_table(&merged);
        for d in &asked {
            for show_hidden in [false, true] {
                let merged_items = under_sorted(&merged_table, d, None, show_hidden);
                assert_eq!(
                    merged_items,
                    under_sorted(&merged_plain, d, None, show_hidden),
                    "merged, round {round}, {d}"
                );
                // A folder made since the build isn't in the index the delta is over: walked.
                if let Some(with_delta) = under_sorted(&table, d, Some(&delta), show_hidden) {
                    assert_eq!(
                        Some(with_delta),
                        merged_items,
                        "with the delta, round {round}, {d}, hidden shown: {show_hidden}"
                    );
                }
            }
        }
    }
}

/// Through the table a folder is found by going down from its root by name, under any of the
/// index's roots, and only its subtree is visited: the full pass would stop at its first
/// check of a cancel set before it starts, the table never gets that far for a small folder.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_is_found_through_the_table() {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\a", vec![dir("deep"), file("top.txt")]);
    fs.insert_dir(r"C:\a\deep", vec![dir("deeper")]);
    fs.insert_dir(r"C:\a\deep\deeper", vec![file("x.txt"), file("y.txt")]);
    fs.insert_dir(r"D:\b", vec![dir("Shallow")]);
    fs.insert_dir(r"D:\b\Shallow", vec![file("z.txt")]);
    let built = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\a"), PathBuf::from(r"D:\b")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        false,
    );
    let (plain, table) = with_and_without_table(&built);
    let cancelled = AtomicBool::new(true);
    let names = |index: &Index, dir: &str| {
        let mut rels = Vec::new();
        index
            .items_under(Path::new(dir), None, false, &cancelled, &mut |rel, _| {
                rels.push(rel.to_owned());
                std::ops::ControlFlow::Continue(())
            })
            .map(|_| {
                rels.sort();
                rels
            })
    };
    assert_eq!(
        names(&table, r"C:\A\DEEP"),
        Some(vec![
            "deeper".to_owned(),
            r"deeper\x.txt".to_owned(),
            r"deeper\y.txt".to_owned()
        ])
    );
    assert_eq!(
        names(&table, r"d:\b\shallow"),
        Some(vec!["z.txt".to_owned()])
    );
    assert_eq!(
        names(&table, r"C:\a\top.txt"),
        Some(Vec::new()),
        "a file has no children"
    );
    assert_eq!(names(&table, r"C:\a\gone"), None);
    assert_eq!(
        names(&plain, r"C:\a\deep"),
        None,
        "the pass checks the cancel first"
    );
}

/// Changes go where they belong: an item inside a hidden folder stays hidden with it, a file
/// replaced by a folder is a folder, and a folder gone since the build has nothing to list.
/// Folders the index doesn't enter (build folders here) are handed back to be walked;
/// snapshots aren't.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn items_under_follow_changes_and_name_what_is_not_indexed() {
    let fs = FakeFs::new();
    let hidden = Entry {
        attributes: 0x2,
        ..dir(".cache")
    };
    fs.insert_dir(
        r"\\nas\s",
        vec![
            dir("docs"),
            hidden,
            file("swap"),
            dir("node_modules"),
            dir("#snapshot"),
        ],
    );
    fs.insert_dir(r"\\nas\s\docs", vec![file("a.txt")]);
    fs.insert_dir(r"\\nas\s\.cache", vec![]);
    fs.insert_dir(r"\\nas\s\node_modules", vec![file("lib.js")]);
    fs.insert_dir(r"\\nas\s\#snapshot", vec![file("old.txt")]);
    let index = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"\\nas\s")],
        2,
        &AtomicBool::new(false),
        &BuildProgress::default(),
        &|| {},
        true,
    );
    let seen = |is_dir: bool| Seen {
        is_dir,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 0,
        modified: 0,
    };
    let changes: Changes = vec![
        (PathBuf::from(r"\\nas\s\.cache\new.bin"), Some(seen(false))),
        (PathBuf::from(r"\\nas\s\swap"), Some(seen(true))),
    ];
    let (index, mut delta) = with_changes(index, &changes);
    let cancel = AtomicBool::new(false);
    let (items, unindexed) =
        collect_under(&index, Path::new(r"\\nas\s"), Some(&delta), false, &cancel).unwrap();
    let mut names: Vec<(String, EntryKind)> = items
        .iter()
        .map(|(rel, entry)| (rel.clone(), entry.kind))
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            ("#snapshot".to_owned(), EntryKind::Dir),
            ("docs".to_owned(), EntryKind::Dir),
            (r"docs\a.txt".to_owned(), EntryKind::File),
            ("node_modules".to_owned(), EntryKind::Dir),
            ("swap".to_owned(), EntryKind::Dir),
        ]
    );
    assert_eq!(unindexed, ["node_modules"]);
    delta.record(Path::new(r"\\nas\s\docs"), None);
    assert!(
        collect_under(
            &index,
            Path::new(r"\\nas\s\docs"),
            Some(&delta),
            false,
            &cancel
        )
        .is_none()
    );
}

/// The contents of several folders in one pass: names in any letter case find the folder,
/// nested folders and the root work, and folders the index lacks (or holds only as a file or
/// a link) are left out.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn children_of_finds_each_folder_once() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let users = index.push(root, "Users", FLAG_DIR, 0, 0).unwrap();
    let build = index.push(users, "build", FLAG_DIR, 0, 0).unwrap();
    index.push(build, "a.txt", 0, 1, 0).unwrap();
    let sub = index.push(build, "Sub", FLAG_DIR, 0, 0).unwrap();
    index.push(sub, "b.txt", 0, 1, 0).unwrap();
    index.push(users, "notes.txt", 0, 1, 0).unwrap();
    index
        .push(users, "link", FLAG_DIR | FLAG_LINK, 0, 0)
        .unwrap();
    let dirs = [
        PathBuf::from(r"C:\users\BUILD"),
        PathBuf::from(r"C:\Users\build\sub"),
        PathBuf::from(r"C:\"),
        PathBuf::from(r"C:\Users\missing"),
        PathBuf::from(r"C:\Users\notes.txt"),
        PathBuf::from(r"C:\Users\link"),
        PathBuf::from(r"D:\elsewhere"),
    ];
    let got = index.children_of(&dirs, &AtomicBool::new(false));
    let names = |d: &str| -> Option<Vec<(String, bool)>> {
        got.iter()
            .find(|(p, _)| p == Path::new(d))
            .map(|(_, c)| c.clone())
    };
    assert_eq!(
        names(r"C:\users\BUILD"),
        Some(vec![("a.txt".to_owned(), false), ("Sub".to_owned(), true)])
    );
    assert_eq!(
        names(r"C:\Users\build\sub"),
        Some(vec![("b.txt".to_owned(), false)])
    );
    assert_eq!(names(r"C:\"), Some(vec![("Users".to_owned(), true)]));
    assert_eq!(got.len(), 3, "{got:?}");
    // Through the children table (#2006): the same folders, without a pass over every node.
    index.index_children();
    assert_eq!(index.children_of(&dirs, &AtomicBool::new(false)), got);
}

/// The folders an index doesn't go into: hidden system folders, links, build folders; a path
/// inside one is found by the outermost, the folder itself and paths beside it aren't (#2009).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn pruned_folders_catch_what_is_inside_them() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    index
        .push(root, "$Extend", FLAG_DIR | FLAG_HIDDEN | FLAG_PRUNED, 0, 0)
        .unwrap();
    let users = index.push(root, "Users", FLAG_DIR, 0, 0).unwrap();
    index
        .push(users, "Link", FLAG_DIR | FLAG_LINK, 0, 0)
        .unwrap();
    let app = index.push(users, "app", FLAG_DIR, 0, 0).unwrap();
    index
        .push(app, "node_modules", FLAG_DIR | FLAG_PRUNED, 0, 0)
        .unwrap();
    // A cloud placeholder file has the pruned bit too, but isn't a folder.
    index.push(users, "cloud.docx", FLAG_CLOUD, 1, 0).unwrap();
    let pruned = index.pruned_folders();
    let of = |p: &str| pruned.folder_of(Path::new(p));
    assert_eq!(
        of(r"C:\$Extend\$Deleted\0001"),
        Some(PathBuf::from(r"c:\$extend"))
    );
    assert_eq!(
        of(r"C:\Users\APP\node_modules\x\y.js"),
        Some(PathBuf::from(r"c:\users\app\node_modules"))
    );
    assert_eq!(
        of(r"C:\Users\Link\x"),
        Some(PathBuf::from(r"c:\users\link"))
    );
    assert_eq!(of(r"C:\$Extend"), None, "the folder itself is recorded");
    assert_eq!(of(r"C:\Users\app\main.rs"), None);
    assert_eq!(of(r"C:\Users\cloud.docx\x"), None);
    assert_eq!(of(r"C:\Users\node_modules_old\x"), None);
    assert!(
        PrunedFolders::default()
            .folder_of(Path::new(r"C:\a\b"))
            .is_none()
    );
}

/// A folder of many children finds them by name through a table of its own, made once and
/// only for it: any letter case finds the first of that name, as a pass over them would, an
/// item taken out is passed over, and the delta finds and records a change there the same way.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_large_folder_finds_its_children_by_name() {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    let big = index.push(root, "big", FLAG_DIR, 0, 0).unwrap();
    let small = index.push(root, "small", FLAG_DIR, 0, 0).unwrap();
    index.push(small, "one.txt", 0, 1, 0).unwrap();
    for i in 0..20_000 {
        index.push(big, &format!("file-{i}.txt"), 0, 1, 0).unwrap();
    }
    // Two spellings of one name (a file system that tells letter case apart): the first listed
    // is found while it is there.
    let upper = index.push(big, "Twin.TXT", 0, 1, 0).unwrap();
    let lower = index.push(big, "twin.txt", 0, 1, 0).unwrap();
    index.index_children();
    let tables = |index: &Index| index.children.as_ref().unwrap().named.read().len();
    assert!(index.locate(Path::new(r"C:\SMALL\One.TXT")).is_some());
    assert_eq!(tables(&index), 0, "a small folder gets none");
    let id = index.locate(Path::new(r"c:\BIG\FILE-12345.txt")).unwrap();
    assert_eq!(index.path_of(id), PathBuf::from(r"C:\big\file-12345.txt"));
    assert_eq!(tables(&index), 1);
    assert_eq!(index.locate(Path::new(r"C:\big\TWIN.txt")), Some(upper));
    index.forget_one(upper);
    assert_eq!(index.locate(Path::new(r"C:\big\TWIN.txt")), Some(lower));
    assert!(index.locate(Path::new(r"C:\big\file-20000.txt")).is_none());

    let index = Arc::new(index);
    let mut delta = Delta::new(Arc::clone(&index));
    let item = index.locate(Path::new(r"C:\big\file-7.txt")).unwrap();
    assert_eq!(delta.find(Path::new(r"C:\big\FILE-7.TXT")), Some(item));
    let seen = Seen {
        is_dir: false,
        hidden: false,
        cloud: false,
        attrs: 0,
        size: 9,
        modified: 0,
    };
    delta.record(Path::new(r"C:\big\file-7.txt"), Some(&seen));
    assert_eq!(delta.look_now(item).map(|look| look.size), Some(9));
    assert_eq!(delta.find(Path::new(r"C:\big\file-7.txt")), Some(item));
    assert_eq!(tables(&index), 1, "kept, not made again");
}

}


fn q(text: &str) -> Query {
    Query::parse(text, Clock::default())
}

/// Bytes `name` takes in the pool: char mask, length prefix, name, its pinyin spellings (count,
/// char mask, each with a length prefix) when it has Han characters, padding to 4.
fn entry_bytes(name: &str) -> usize {
    let prefixed = |s: &str| (if s.len() < 127 { 1 } else { 3 }) + s.len();
    let spellings = crate::pinyin::spellings(name);
    let spelled = if spellings.is_empty() {
        0
    } else {
        1 + MASK_BYTES + spellings.iter().map(|s| prefixed(s)).sum::<usize>()
    };
    (MASK_BYTES + prefixed(name) + spelled).div_ceil(4) * 4
}

/// Test helper: parse the query, then search.
fn find(index: &Index, text: &str, limit: usize, show_hidden: bool) -> Vec<IndexHit> {
    index.find(&q(text), limit, show_hidden, 3)
}

/// Changes as the tests write them: paths with what a stat saw there, `None` for gone, in the
/// order they were seen.
type Changes = Vec<(PathBuf, Option<Seen>)>;

/// `index` installed (its children table made, as the index service installs one) with a
/// delta that has `changes` recorded in order, as the service records them by path; a folder
/// missing on the way is put in as a plain one.
fn with_changes(mut index: Index, changes: &[(PathBuf, Option<Seen>)]) -> (Arc<Index>, Delta) {
    if !index.has_children() {
        index.index_children();
    }
    let index = Arc::new(index);
    let mut delta = Delta::new(Arc::clone(&index));
    for (path, seen) in changes {
        delta.record_filling(path, seen.as_ref());
    }
    (index, delta)
}

/// A search of `index` and its `delta` together, as the index service runs one.
fn find_with(
    index: &Index,
    delta: &Delta,
    text: &str,
    limit: usize,
    show_hidden: bool,
) -> Vec<IndexHit> {
    let query = q(text);
    let mine = delta
        .search(&Search {
            query: &query,
            limit,
            show_hidden,
            threads: 3,
            within: None,
            collect_matched: false,
            cancel: None,
        })
        .hits;
    merge_hits(index.find(&query, limit, show_hidden, 3), mine, limit)
}

fn dir(name: &str) -> Entry {
    Entry::new(name, EntryKind::Dir, 0, None, 0)
}

fn file(name: &str) -> Entry {
    Entry::new(name, EntryKind::File, 1, None, 0)
}

fn sample() -> Index {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\",
        vec![dir("Users"), dir("$Recycle.Bin"), file("pagefile.sys")],
    );
    fs.insert_dir(r"C:\Users", vec![dir("me")]);
    fs.insert_dir(
        r"C:\Users\me",
        vec![
            dir("Documents"),
            dir("Pictures"),
            file("notes.txt"),
            Entry::new("secret.txt", EntryKind::File, 1, None, 0x2),
            Entry::new("link", EntryKind::Link { is_dir: true }, 0, None, 0),
        ],
    );
    fs.insert_dir(
        r"C:\Users\me\Documents",
        vec![file("季報告.pdf"), file("report.docx")],
    );
    fs.insert_dir(r"C:\Users\me\Pictures", vec![file("report-cover.png")]);
    fs.insert_dir(r"C:\$Recycle.Bin", vec![file("deleted-report.txt")]);
    fs.insert_dir(r"C:\Users\me\link", vec![file("inside-link.txt")]);
    let progress = BuildProgress::default();
    Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
        4,
        &AtomicBool::new(false),
        &progress,
        &|| {},
        false,
    )
}

fn paths(hits: &[IndexHit]) -> Vec<String> {
    hits.iter().map(|h| h.path.display().to_string()).collect()
}

fn all_paths(index: &Index) -> Vec<String> {
    let mut out: Vec<String> = (0..index.len())
        .map(|i| index.path_of(i as u32).display().to_string())
        .collect();
    out.sort();
    out
}

/// One listing item (`parent` is a position in the listing).
fn listed(parent: u32, name: &str, attributes: u32, size: u64) -> Listed {
    Listed {
        parent,
        name: name.into(),
        attributes,
        size,
        mtime: 1_700_000_000,
        link: false,
    }
}

/// What a subfolder holds per the index: its items by relative path, and the folders the
/// index doesn't enter.
type Under<T> = (Vec<(String, T)>, Vec<String>);

/// [`Index::items_under`] collected: each item's relative path and entry, and the folders it
/// doesn't have.
fn collect_under(
    index: &Index,
    dir: &Path,
    delta: Option<&Delta>,
    show_hidden: bool,
    cancel: &AtomicBool,
) -> Option<Under<Entry>> {
    let mut items = Vec::new();
    let tree = index.items_under(dir, delta, show_hidden, cancel, &mut |rel, entry| {
        items.push((rel.to_owned(), entry));
        std::ops::ControlFlow::Continue(())
    })?;
    Some((items, tree.unindexed))
}

/// Runs `f` with the first pass forced on or off ([`Index::first_pass_pays`] not asked).
fn forced_first_pass<T>(on: bool, f: impl FnOnce() -> T) -> T {
    FORCE_FIRST_PASS.set(Some(on));
    let out = f();
    FORCE_FIRST_PASS.set(None);
    out
}

/// Searches `index` twice: with the first pass over the distinct names, and item by item (the
/// narrowing path, given every id), and checks both give the same hits and matched ids.
fn same_both_ways(index: &Index, query: &Query, show_hidden: bool) -> Vec<IndexHit> {
    let all: Vec<u32> = (0..u32::try_from(index.len()).unwrap()).collect();
    let search = |within: Option<&[u32]>| {
        index.search(&Search {
            query,
            limit: 10_000,
            show_hidden,
            threads: 3,
            within,
            collect_matched: true,
            cancel: None,
        })
    };
    // The first pass even where it doesn't pay (a broad query), so it is checked everywhere.
    let two_pass = forced_first_pass(true, || search(None));
    let per_item = search(Some(&all));
    assert_eq!(two_pass.hits, per_item.hits, "{:?}", query.text);
    assert_eq!(two_pass.matched, per_item.matched, "{:?}", query.text);
    // A small limit keeps the best ones, in the same order (with a folder part a small limit
    // keeps fewer candidates, so it may differ: that's not about the passes).
    if !query.text.contains('\\') {
        let top = index.find(query, 5, show_hidden, 3);
        assert_eq!(top[..], two_pass.hits[..two_pass.hits.len().min(5)]);
    }
    two_pass.hits
}

/// An index of `n` files under one folder.
fn flat(n: u32) -> Index {
    let mut index = Index {
        roots: vec![PathBuf::from(r"C:\")],
        ..Index::default()
    };
    let root = index.push(NO_PARENT, r"C:\", FLAG_DIR, 0, 0).unwrap();
    for i in 0..n {
        index.push(root, &format!("report_{i:07}.txt"), 0, 1, 0);
    }
    index
}
