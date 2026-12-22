//! Tests of the index service: shared helpers here, the tests by topic in the modules below.

use super::*;
use crate::entry::{Entry, EntryKind};
use crate::fake::FakeFs;
use crate::index_query::Clock;
use crate::journal::FakeJournal;

mod build {
//! Tests of rebuilds: first builds, incremental rewalks, what is skipped, and why each started.

use std::time::SystemTime;

use super::*;
use crate::fs::WatchEvent;

/// Before the first index exists, searches see what the walk has found so far.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_first_build_is_searchable_before_it_ends() {
    let fs = FakeFs::new();
    let dir = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0);
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    fs.insert_dir(r"C:\", vec![dir("a"), dir("b"), dir("slow")]);
    fs.insert_dir(r"C:\a", vec![file("found.txt")]);
    fs.insert_dir(r"C:\b", vec![file("other.txt")]);
    fs.set_delay(r"C:\b", Duration::from_millis(50));
    fs.insert_dir(r"C:\slow", vec![file("late.txt")]);
    fs.hang(r"C:\slow");
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            threads: 3,
            ..opts(None)
        },
        || {},
    );
    wait("partial results", || {
        found(&svc, "found") == [r"C:\a\found.txt"]
    });
    assert!(svc.status().scanning.is_some(), "still walking");
    assert!(found(&svc, "late").is_empty());
    fs.release_all();
    wait("built", || ready(&svc));
    assert_eq!(found(&svc, "late"), [r"C:\slow\late.txt"]);
}

/// With `incremental`, a rewalk lists again only folders that may have changed; one the user
/// asks for lists everything.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn incremental_rebuilds_list_only_changed_folders() {
    let fs = FakeFs::new();
    let then = Some(std::time::UNIX_EPOCH + Duration::from_secs(1_000));
    let dir = |name: &str| Entry::new(name, EntryKind::Dir, 0, then, 0);
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    fs.insert_dir(r"C:\", vec![dir("a"), dir("b")]);
    fs.insert_dir(r"C:\a", vec![file("a.txt")]);
    fs.insert_dir(r"C:\b", vec![file("b.txt")]);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            incremental: true,
            refresh_after: Duration::from_hours(1),
            ..opts(None)
        },
        || {},
    );
    wait("built", || ready(&svc));
    let calls = fs.read_dir_calls();
    svc.shared.request_build(Rebuild::Stale);
    wait("rewalked", || svc.rebuilds() == 2 && ready(&svc));
    assert_eq!(
        fs.read_dir_calls() - calls,
        1,
        "only the root is listed again"
    );
    assert_eq!(found(&svc, "b.txt"), [r"C:\b\b.txt"]);
    svc.rebuild();
    wait("rebuilt", || svc.rebuilds() == 3 && ready(&svc));
    assert_eq!(fs.read_dir_calls() - calls, 4);
}

/// A rewalk while the share is offline keeps the index there is instead of an empty one.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_offline_share_keeps_its_index() {
    let fs = share_fs();
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, share_opts(None), || {});
    wait("built", || ready(&svc));
    fs.remove_dir(Path::new(r"\\nas\s"));
    svc.rebuild();
    wait("rewalked", || {
        svc.rebuilds() >= 2 && !svc.shared.building.load(Ordering::Acquire)
    });
    assert_eq!(svc.status().count, Some(3));
    assert_eq!(found(&svc, "plan"), [r"\\nas\s\docs\plan.txt"]);
}

/// Rewalks are incremental, but at least once a week a full walk catches what they can't
/// see (files changed in place in folders taken over).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn incremental_rewalks_still_walk_fully_every_week() {
    let fs = share_fs();
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, share_opts(None), || {});
    wait("built", || ready(&svc));
    let calls = fs.read_dir_calls();
    let week_ago = crate::index::unix_secs(SystemTime::now()) - FULL_WALK_EVERY.as_secs();
    *svc.shared.last_full_walk.lock() = Some(week_ago);
    svc.shared.request_build(Rebuild::Stale);
    wait("rewalked", || svc.rebuilds() == 2 && ready(&svc));
    assert_eq!(fs.read_dir_calls() - calls, 2, "everything listed again");
    let calls = fs.read_dir_calls();
    svc.shared.request_build(Rebuild::Stale);
    wait("refreshed", || svc.rebuilds() == 3 && ready(&svc));
    assert_eq!(fs.read_dir_calls() - calls, 1, "then incremental again");
}

/// Skip build folders: `node_modules` and Rust `target` are not entered (the folder itself is
/// findable); a `target` without `Cargo.toml` is indexed normally. Watch events inside are
/// ignored.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn skips_build_folders_when_asked() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\proj",
        vec![
            Entry::new("node_modules", EntryKind::Dir, 0, None, 0),
            Entry::new("target", EntryKind::Dir, 0, None, 0),
            Entry::new("Cargo.toml", EntryKind::File, 1, None, 0),
            Entry::new("main-report.rs", EntryKind::File, 1, None, 0),
        ],
    );
    fs.insert_dir(
        r"C:\proj\node_modules",
        vec![Entry::new("lib-report.js", EntryKind::File, 1, None, 0)],
    );
    fs.insert_dir(
        r"C:\proj\target",
        vec![Entry::new("build-report.o", EntryKind::File, 1, None, 0)],
    );
    fs.insert_dir(
        r"C:\photos",
        vec![Entry::new("target", EntryKind::Dir, 0, None, 0)],
    );
    fs.insert_dir(
        r"C:\photos\target",
        vec![Entry::new("trip-report.jpg", EntryKind::File, 1, None, 0)],
    );
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            skip_build_dirs: true,
            ..opts(None)
        },
        || {},
    );
    wait("index built", || ready(&svc));
    let mut hits = found(&svc, "report");
    hits.sort();
    assert_eq!(
        hits,
        [
            r"C:\photos\target\trip-report.jpg",
            r"C:\proj\main-report.rs"
        ]
    );
    assert_eq!(found(&svc, "node_modules"), [r"C:\proj\node_modules"]);

    fs.add_file(Path::new(r"C:\proj\target"), "new-report.o", 1);
    fs.add_file(Path::new(r"C:\proj"), "new-report.md", 1);
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![
            PathBuf::from(r"C:\proj\target\new-report.o"),
            PathBuf::from(r"C:\proj\new-report.md"),
        ]),
    );
    wait("new file in project", || {
        found(&svc, "new-report").len() == 1
    });
    assert_eq!(found(&svc, "new-report"), [r"C:\proj\new-report.md"]);
}

/// Excluded folders: findable themselves, contents not indexed (case-insensitive), watch events
/// inside ignored. Changing the exclusions invalidates the saved index.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn excluded_folders_are_not_indexed_and_invalidate_the_cache() {
    let (_, cache, _tmp) = temp_cache("excluded");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\",
        vec![
            Entry::new("Games", EntryKind::Dir, 0, None, 0),
            Entry::new("Work", EntryKind::Dir, 0, None, 0),
        ],
    );
    fs.insert_dir(
        r"C:\Games",
        vec![Entry::new("level-report.dat", EntryKind::File, 1, None, 0)],
    );
    fs.insert_dir(
        r"C:\Work",
        vec![Entry::new("q3-report.docx", EntryKind::File, 1, None, 0)],
    );
    let excluded = |list: &[&str]| IndexOptions {
        excluded: list.iter().map(PathBuf::from).collect(),
        ..opts(Some(cache.clone()))
    };
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            excluded(&[r"c:\games\"]),
            || {},
        );
        wait("index built", || ready(&svc));
        assert_eq!(found(&svc, "report"), [r"C:\Work\q3-report.docx"]);
        assert_eq!(found(&svc, "games"), [r"C:\Games"]);
        fs.add_file(Path::new(r"C:\Games"), "new-report.sav", 1);
        fs.add_file(Path::new(r"C:\Work"), "new-report.md", 1);
        fs.emit(
            Path::new(r"C:\"),
            &WatchEvent::Changed(vec![
                PathBuf::from(r"C:\Games\new-report.sav"),
                PathBuf::from(r"C:\Work\new-report.md"),
            ]),
        );
        wait("new file", || !found(&svc, "new-report").is_empty());
        assert_eq!(found(&svc, "new-report"), [r"C:\Work\new-report.md"]);
    }
    // Removing the exclusion while closed: the folder is listed again (by a rebuild, or without
    // one when the checkpoint says which exclusions the index followed).
    let svc = IndexService::start(fs, excluded(&[]), || {});
    wait("rebuild", || found(&svc, "level-report").len() == 1);
    drop(svc);
}

/// Leaving a folder out while the index is in use takes what is inside it out of the index there
/// is, without a rebuild, and the folder can come back the same way.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn exclusions_change_while_the_index_answers() {
    let (_, cache, _tmp) = temp_cache("live-excluded");
    let fs = FakeFs::new();
    let dir = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0);
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    fs.insert_dir(r"C:\", vec![dir("Games"), dir("Work")]);
    fs.insert_dir(r"C:\Games", vec![file("level-report.dat")]);
    fs.insert_dir(r"C:\Work", vec![file("q3-report.docx")]);
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let can_build = Arc::clone(&allowed);
    let options = IndexOptions {
        can_build: Arc::new(move || can_build.load(Ordering::Relaxed)),
        refresh_after: Duration::from_hours(1),
        ..opts(Some(cache))
    };
    let svc = IndexService::start(fs, options, || {});
    wait("index built", || ready(&svc));
    assert_eq!(found(&svc, "report").len(), 2);
    let built = svc.rebuilds();

    // Not even a build allowed: leaving a folder out needs none.
    allowed.store(false, Ordering::Relaxed);
    svc.set_excluded(vec![PathBuf::from(r"C:\Games")]);
    wait("left out", || {
        found(&svc, "report") == [r"C:\Work\q3-report.docx"]
    });
    assert_eq!(
        found(&svc, "games"),
        [r"C:\Games"],
        "the folder itself stays"
    );
    assert_eq!(svc.rebuilds(), built, "no rebuild");
    svc.set_excluded(vec![PathBuf::from(r"c:\games\")]);
    assert_eq!(svc.rebuilds(), built, "the same folder: nothing to do");

    // Added back: listed again, no rebuild either.
    svc.set_excluded(Vec::new());
    wait("back again", || found(&svc, "report").len() == 2);
    assert_eq!(svc.rebuilds(), built);
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn exclusion_rules_compare_paths_loosely() {
    let rules = BuildRules {
        skip_build_dirs: false,
        excluded: vec![PathBuf::from(r"D:\Media\"), PathBuf::from(r"E:\")],
        ..BuildRules::default()
    };
    assert!(rules.is_inside_excluded(Path::new(r"d:\media\a.mp4")));
    assert!(!rules.is_inside_excluded(Path::new(r"D:\Media")));
    assert!(!rules.is_inside_excluded(Path::new(r"D:\Media2\a.mp4")));
    assert!(rules.is_inside_excluded(Path::new(r"E:\x")));
    assert_eq!(BuildRules::default().fingerprint(), 0);
    let same = BuildRules {
        skip_build_dirs: true,
        excluded: vec![PathBuf::from(r"e:\"), PathBuf::from(r"d:\media")],
        ..BuildRules::default()
    };
    assert_eq!(rules.fingerprint(), same.fingerprint());
    assert_ne!(rules.fingerprint(), 0);
}

/// Tight resources (`can_build` says no): no walk, status shows deferred; catches up once
/// allowed.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn defers_building_while_resources_are_tight() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let ok = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&ok);
    let svc = IndexService::start(
        fs,
        IndexOptions {
            can_build: Arc::new(move || gate.load(Ordering::Relaxed)),
            ..opts(None)
        },
        || {},
    );
    wait("deferred", || svc.status().waiting);
    assert_eq!(svc.status().count, None, "no walk");
    ok.store(true, Ordering::Relaxed);
    wait("builds once resources allow", || {
        ready(&svc) && !svc.status().waiting
    });
    assert_eq!(found(&svc, "report"), [r"C:\a\report.docx"]);
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn serves_the_cached_index_while_rebuilding() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let dir = tmp_dir.path().to_path_buf();
    let cache = dir.join("index.bin");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\old",
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    {
        let svc = IndexService::start(fs, opts(Some(cache.clone())), || {});
        wait("first build", || ready(&svc));
    }
    assert!(cache.exists());

    // Second start: disk changed and the walk hangs, so the saved index answers with old data.
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\new",
        vec![Entry::new("new-report.txt", EntryKind::File, 1, None, 0)],
    );
    fs.hang(r"C:\");
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(Some(cache)), || {});
    wait("cache loaded", || svc.status().count.is_some());
    assert!(svc.status().scanning.is_some(), "rebuilding meanwhile");
    assert_eq!(found(&svc, "report"), [r"C:\old\old-report.txt"]);

    // Rebuild done: swapped for the new one (a moment after the status says so).
    fs.release_all();
    wait("the new index", || {
        ready(&svc) && found(&svc, "report") == [r"C:\new\new-report.txt"]
    });
    drop(svc);
}

/// A rebuild asked for while one runs isn't dropped: it follows the running one (a journal gap
/// during a merge used to leave the drive with no change source until restart).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_rebuild_asked_for_during_one_follows_it() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("first build", || ready(&svc));
    let before = svc.rebuilds();
    fs.set_delay(r"C:\a", Duration::from_millis(200));
    svc.rebuild();
    wait("rebuilding", || svc.status().scanning.is_some());
    svc.rebuild();
    wait("both rebuilds ran", || svc.rebuilds() == before + 2);
    wait("done", || ready(&svc));
}

/// #1242: a rebuild that reaches its memory budget is let go: the index it was to replace keeps
/// serving, and it is tried again later.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_rebuild_past_its_memory_budget_keeps_the_index() {
    let me = Path::new(r"C:\Users\me");
    let fs = FakeFs::new();
    fs.insert_dir(
        me,
        (0..50_000)
            .map(|i| Entry::new(format!("f{i}.txt").as_str(), EntryKind::File, 1, None, 0))
            .collect(),
    );
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("first build", || ready(&svc));
    let items = svc.shared.index.read().as_ref().map(|i| i.len());
    fs.add_file(me, "new.txt", 1);
    // SAFETY: nextest runs each test in a process of its own, and this one reads the variable
    // only on the rebuild it starts next.
    unsafe { std::env::set_var("ARKE_INDEX_BUDGET_MB", "1") };
    svc.rebuild();
    wait("let go and scheduled again", || {
        !svc.shared.building.load(Ordering::Acquire) && svc.shared.scheduled.lock().is_some()
    });
    // SAFETY: as above.
    unsafe { std::env::remove_var("ARKE_INDEX_BUDGET_MB") };
    assert_eq!(svc.last_rebuild(), Some(Rebuild::Requested));
    assert_eq!(
        svc.shared.index.read().as_ref().map(|i| i.len()),
        items,
        "the index it was to replace serves on"
    );
    assert_eq!(found(&svc, "f49999.txt"), [r"C:\Users\me\f49999.txt"]);
}

/// Every rebuild carries its reason (it goes into the log line): first build, too many
/// changes at once, asked for, settings changed. Too many changes since the build no longer
/// rebuild: they are folded into the index without walking.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn rebuilds_say_why() {
    let (_, cache, _tmp) = temp_cache("reasons");
    let me = Path::new(r"C:\Users\me");
    let fs = FakeFs::new();
    fs.insert_dir(
        me,
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            opts(Some(cache.clone())),
            || {},
        );
        wait("first build", || ready(&svc));
        assert_eq!(svc.last_rebuild(), Some(Rebuild::NoIndex));

        // Changes trickle in until the delta holds more than OVERLAY_MAX records: merged, not
        // walked again.
        let walked = fs.read_dir_calls();
        for i in 0..=OVERLAY_MAX {
            let name = format!("note-{i}.txt");
            fs.add_file(me, &name, 1);
            fs.emit(
                Path::new(r"C:\"),
                &WatchEvent::Changed(vec![me.join(&name)]),
            );
            wait("change recorded", || {
                svc.merges() > 0 || found(&svc, &format!("note-{i}.txt")).len() == 1
            });
        }
        wait("merged", || svc.merges() == 1 && ready(&svc));
        assert_eq!(fs.read_dir_calls(), walked, "no rewalk");
        assert_eq!(svc.last_rebuild(), Some(Rebuild::NoIndex));
        assert_eq!(svc.shared.delta.read().as_ref().map(|d| d.len()), Some(0));
        assert_eq!(found(&svc, "note-20.txt"), [r"C:\Users\me\note-20.txt"]);

        // More than BURST_MAX at once: rebuilt.
        let burst: Vec<PathBuf> = (0..=BURST_MAX)
            .map(|i| {
                let name = format!("burst-{i}.txt");
                fs.add_file(me, &name, 1);
                me.join(name)
            })
            .collect();
        fs.emit(Path::new(r"C:\"), &WatchEvent::Changed(burst));
        wait("burst rebuild", || {
            svc.last_rebuild() == Some(Rebuild::TooManyChanges(BURST_MAX + 1))
        });
        wait("rebuilt", || {
            ready(&svc) && found(&svc, "burst-3.txt").contains(&r"C:\Users\me\burst-3.txt".into())
        });
        svc.rebuild();
        wait("asked", || svc.last_rebuild() == Some(Rebuild::Requested));
        wait("rebuilt", || ready(&svc));
    }
    // Saved with build folders indexed; now they are skipped: brought in line, no rebuild.
    let skipping = |skip_build_dirs| {
        IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            IndexOptions {
                skip_build_dirs,
                // Fresh enough to be used as it is.
                refresh_after: Duration::from_hours(24),
                ..opts(Some(cache.clone()))
            },
            || {},
        )
    };
    fs.insert_dir(
        me.join("node_modules"),
        vec![Entry::new("left-pad.js", EntryKind::File, 1, None, 0)],
    );
    let svc = skipping(true);
    wait("loaded", || ready(&svc));
    assert_eq!(svc.last_rebuild(), None);
    svc.rebuild();
    wait("rebuilt skipping them", || {
        svc.last_rebuild() == Some(Rebuild::Requested) && ready(&svc)
    });
    drop(svc);
    // Saved with build folders skipped; now they are gone into: listed again, unless how much
    // they hold isn't known, as for a walk, which doesn't count what it skips: rebuilt then.
    let svc = skipping(false);
    wait("settings rebuild", || ready(&svc));
    assert_eq!(svc.last_rebuild(), Some(Rebuild::SettingsChanged));
    drop(svc);
    assert_eq!(
        Rebuild::OverlayFull(100_001).to_string(),
        "100001 changes since the last build"
    );
    assert_eq!(Rebuild::JournalGap.to_string(), "journal gap");
}

}

mod cache {
//! Tests of the saved index files: using a fresh one, choosing between the two, refusing old ones.

use super::*;
use crate::index::Seen;
use crate::index_service::cache::{alt_path, save, usable_caches};

/// Passive mode (network location not opened yet): loads the saved results but never walks or
/// watches.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn passive_mode_only_reads_the_cache() {
    let (_, cache, _tmp) = temp_cache("passive");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\nas",
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    {
        let svc = IndexService::start(fs, opts(Some(cache.clone())), || {});
        wait("first build", || ready(&svc));
    }
    let fs = FakeFs::new();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            passive: true,
            ..opts(Some(cache))
        },
        || {},
    );
    wait("cache loaded", || ready(&svc));
    assert_eq!(found(&svc, "report"), [r"C:\nas\old-report.txt"]);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(fs.read_dir_calls(), 0, "no walk");
    assert_eq!(fs.watcher_count(Path::new(r"C:\")), 0, "no watch");
    drop(svc);
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_fresh_cache_is_used_without_rescanning() {
    let tmp_dir = tempfile::tempdir().unwrap();
    let dir = tmp_dir.path().to_path_buf();
    let cache = dir.join("index.bin");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\old",
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    {
        let svc = IndexService::start(fs, opts(Some(cache.clone())), || {});
        wait("first build", || ready(&svc));
    }
    // Saved index still fresh: no rewalk (stale contents until a watch event or periodic
    // rebuild).
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\new",
        vec![Entry::new("new-report.txt", EntryKind::File, 1, None, 0)],
    );
    let mut options = opts(Some(cache.clone()));
    options.refresh_after = Duration::from_hours(24);
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options, || {});
    wait("cache loaded", || ready(&svc));
    assert_eq!(found(&svc, "report"), [r"C:\old\old-report.txt"]);
    assert_eq!(fs.read_dir_calls(), 0, "no walk");
    // Manual rebuild: the mapped file can't be overwritten, so write the alternate, switch,
    // delete the old.
    svc.rebuild();
    wait("rebuild done", || {
        found(&svc, "report") == [r"C:\new\new-report.txt"]
    });
    wait("switched to alt file", || {
        dir.join("index.alt.bin").exists() && !cache.exists()
    });
    drop(svc);
    // Next start loads the newer file.
    let mut options = opts(Some(cache));
    options.refresh_after = Duration::from_hours(24);
    let svc = IndexService::start(FakeFs::new(), options, || {});
    wait("new cache loaded", || ready(&svc));
    assert_eq!(found(&svc, "report"), [r"C:\new\new-report.txt"]);
    drop(svc);
}

/// An index of `C:\old\old-report.txt`, and a newer one that also has `new-report.txt`.
fn older_and_newer() -> (Index, Index) {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\old",
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    let older = Index::build(
        fs.as_ref(),
        &[PathBuf::from(r"C:\")],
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
        size: 1,
        modified: 0,
    };
    let mut older = older;
    older.index_children();
    let older = Arc::new(older);
    let mut delta = Delta::new(Arc::clone(&older));
    delta.record(Path::new(r"C:\old\new-report.txt"), Some(&seen));
    let newer = older
        .merged(
            Some(&delta),
            None,
            &BuildRules::default(),
            &AtomicBool::new(false),
        )
        .unwrap()
        .index;
    drop(delta);
    let older = Arc::try_unwrap(older).expect("the delta was its only other holder");
    assert!(newer.built_at() > older.built_at());
    (older, newer)
}

fn start_fresh(cache: &Path) -> IndexService {
    let mut options = opts(Some(cache.to_path_buf()));
    options.refresh_after = Duration::from_hours(24);
    IndexService::start(FakeFs::new(), options, || {})
}

/// Black-tech #6: which saved file to load is decided from the headers alone, newest first
/// whatever its name; only that one is opened.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn loads_the_newer_saved_file_by_its_header() {
    let dir = std::env::temp_dir().join(format!("arke-index-newer-{}", std::process::id()));
    let cache = dir.join("index.bin");
    let (older, newer) = older_and_newer();
    // The newer one under the alternate name, so the order can't come from the names.
    save(&cache, &older).unwrap();
    save(&alt_path(&cache), &newer).unwrap();
    let (picked, missing) = usable_caches(&cache, |_| true);
    assert_eq!(picked, [alt_path(&cache), cache.clone()]);
    assert_eq!(missing, Rebuild::NoIndex);
    let (picked, missing) = usable_caches(&cache, |_| false);
    assert!(picked.is_empty());
    assert_eq!(missing, Rebuild::SettingsChanged);
    let (picked, missing) = usable_caches(&dir.join("none.bin"), |_| true);
    assert!(picked.is_empty());
    assert_eq!(missing, Rebuild::NoIndex);

    let svc = start_fresh(&cache);
    wait("newer loaded", || ready(&svc));
    let mut hits = found(&svc, "report");
    hits.sort();
    assert_eq!(hits, [r"C:\old\new-report.txt", r"C:\old\old-report.txt"]);
    assert!(!cache.exists(), "the older one is deleted");
    drop(svc);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A newer file that is damaged past its header: the older one is opened instead.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn falls_back_to_the_older_file_when_the_newer_is_damaged() {
    let dir = std::env::temp_dir().join(format!("arke-index-damaged-{}", std::process::id()));
    let cache = dir.join("index.bin");
    let (older, newer) = older_and_newer();
    save(&cache, &older).unwrap();
    let alt = alt_path(&cache);
    save(&alt, &newer).unwrap();
    // Break a name in the pool: the header still reads, validation fails.
    let mut bytes = std::fs::read(&alt).unwrap();
    let needle = b"new-report.txt";
    let at = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap();
    bytes[at] = 0xFF;
    std::fs::write(&alt, &bytes).unwrap();
    assert!(Index::read_header(&alt).is_ok());
    assert_eq!(usable_caches(&cache, |_| true).0, [alt, cache.clone()]);

    let svc = start_fresh(&cache);
    wait("older loaded", || ready(&svc));
    assert_eq!(found(&svc, "report"), [r"C:\old\old-report.txt"]);
    drop(svc);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file saved by a version with the previous format is rebuilt and replaced.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_index_saved_in_the_previous_format_is_rebuilt() {
    let dir = std::env::temp_dir().join(format!("arke-index-oldformat-{}", std::process::id()));
    let cache = dir.join("index.bin");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\docs",
        vec![Entry::new("report.txt", EntryKind::File, 1, None, 0)],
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
    save(&cache, &index).unwrap();
    let mut bytes = std::fs::read(&cache).unwrap();
    bytes[..8].copy_from_slice(b"ARKEIDX7");
    std::fs::write(&cache, &bytes).unwrap();
    let walked = fs.read_dir_calls();

    let mut options = opts(Some(cache.clone()));
    options.refresh_after = Duration::from_hours(24);
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options, || {});
    wait("rebuilt", || ready(&svc));
    assert_eq!(svc.last_rebuild(), Some(Rebuild::Unreadable));
    assert!(fs.read_dir_calls() > walked, "walked again");
    assert_eq!(found(&svc, "report"), [r"C:\docs\report.txt"]);
    wait("saved in the current format", || {
        Index::read_header(&cache).is_ok()
    });
    drop(svc);
    let _ = std::fs::remove_dir_all(&dir);
}

}

mod changes {
//! Tests of recording changes from folder watches and the journal.

use super::*;
use crate::fs::WatchEvent;

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn builds_in_background_then_follows_changes() {
    let fs = FakeFs::new();
    let me = Path::new(r"C:\Users\me");
    fs.insert_dir(
        me,
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("index built", || ready(&svc));
    assert_eq!(found(&svc, "report"), [r"C:\Users\me\report.docx"]);

    // Created: watch event -> background stat -> searchable.
    fs.add_file(me, "new-report.md", 1);
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![me.join("new-report.md")]),
    );
    wait("new file appears", || found(&svc, "new-report").len() == 1);

    // Deleted: no longer found.
    fs.remove(me, "report.docx");
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![me.join("report.docx")]),
    );
    wait("deleted file gone", || {
        !found(&svc, "report")
            .iter()
            .any(|p| p.ends_with("report.docx"))
    });

    // Changes inside the recycle bin are ignored.
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![PathBuf::from(r"C:\$Recycle.Bin\S-1\$R1.docx")]),
    );
    std::thread::sleep(Duration::from_millis(50));
    assert!(found(&svc, "$R1").is_empty());
}

/// Without the journal, what the watcher saw while Arke ran is saved with the index: a file
/// added then is found after a restart that loads the saved index as is (fresh enough, no
/// walk), whether a periodic checkpoint or the one at quit (`save_changes`) has it.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn watched_changes_are_found_after_a_restart() {
    let (dir, cache, _tmp) = temp_cache("watched");
    let me = Path::new(r"C:\Users\me");
    let fs = FakeFs::new();
    fs.insert_dir(
        me,
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let fresh = || IndexOptions {
        refresh_after: Duration::from_hours(24),
        ..opts(Some(cache.clone()))
    };
    let add = |name: &str| {
        fs.add_file(me, name, 1);
        fs.emit(Path::new(r"C:\"), &WatchEvent::Changed(vec![me.join(name)]));
    };
    {
        let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, fresh(), || {});
        wait("index built", || ready(&svc));
        add("new-report.md");
        wait("new file appears", || found(&svc, "new-report").len() == 1);
        wait("periodic checkpoint", || svc.checkpoint_is_current());
        assert!(dir.join("index.delta").exists());
        // Just before quitting: the periodic one would wait, the one at quit doesn't.
        add("late-note.txt");
        wait("late file appears", || found(&svc, "late-note").len() == 1);
        // Skipped while the stat of a change is still being applied: asked again then.
        wait("saved at quit", || {
            svc.save_changes();
            svc.checkpoint_is_current()
        });
    }
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, fresh(), || {});
    wait("loaded", || ready(&svc));
    assert_eq!(svc.last_rebuild(), None, "the saved index, as is, no walk");
    assert_eq!(found(&svc, "new-report"), [r"C:\Users\me\new-report.md"]);
    assert_eq!(found(&svc, "late-note"), [r"C:\Users\me\late-note.txt"]);
    assert_eq!(found(&svc, "report.docx"), [r"C:\Users\me\report.docx"]);
}

/// Temporary files made and deleted since the build leave no removal records behind; a file
/// the index has stays gone, and a new folder removed with what it held leaves nothing in
/// search.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn removals_of_what_the_index_never_had_are_dropped() {
    let fs = FakeFs::new();
    let me = Path::new(r"C:\Users\me");
    fs.insert_dir(
        me,
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("index built", || ready(&svc));
    // Items of the delta taken out again (made and deleted since the build).
    let removed = || svc.shared.delta.read().as_ref().map_or(0, |d| d.dead_len());
    let emit = |paths: Vec<PathBuf>| fs.emit(Path::new(r"C:\"), &WatchEvent::Changed(paths));

    // A folder made after the build, with a file in it, then removed: its record stays, so the
    // file inside isn't found.
    let made = me.join("made");
    fs.add_entry(me, Entry::new("made", EntryKind::Dir, 0, None, 0));
    fs.insert_dir(
        &made,
        vec![Entry::new("inside.txt", EntryKind::File, 1, None, 0)],
    );
    emit(vec![made.clone(), made.join("inside.txt")]);
    wait("inside found", || found(&svc, "inside").len() == 1);
    fs.remove(me, "made");
    fs.remove_dir(&made);
    emit(vec![made]);
    wait("the removed folder's file gone", || {
        found(&svc, "inside").is_empty()
    });
    // The indexed file is deleted too.
    fs.remove(me, "report.docx");
    emit(vec![me.join("report.docx")]);
    wait("the indexed file gone", || found(&svc, "report").is_empty());

    // Temporary files: made, seen, deleted.
    for i in 0..6 {
        let name = format!("~tmp{i}.tmp");
        fs.add_file(me, &name, 1);
        emit(vec![me.join(&name)]);
        wait("seen", || found(&svc, &format!("~tmp{i}")).len() == 1);
        fs.remove(me, &name);
        emit(vec![me.join(&name)]);
        wait("gone", || found(&svc, &format!("~tmp{i}")).is_empty());
    }
    wait("the temporary ones forgotten", || removed() <= 2);
    assert!(
        found(&svc, "report").is_empty(),
        "the indexed file stays gone"
    );
    assert!(
        found(&svc, "inside").is_empty(),
        "nothing of the removed folder"
    );
    assert!(found(&svc, "~tmp").is_empty());
}

/// #310: renamed to change only the case, reported under the old spelling (which Windows
/// still finds). Search shows the name it has now, once.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_case_only_rename_is_found_under_its_new_name() {
    let fs = FakeFs::new();
    let me = Path::new(r"C:\Users\me");
    fs.insert_dir(
        me,
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("index built", || ready(&svc));
    fs.remove(me, "report.docx");
    fs.add_file(me, "Report.docx", 1);
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![me.join("report.docx")]),
    );
    wait("the new spelling", || {
        found(&svc, "report") == [r"C:\Users\me\Report.docx"]
    });
}

/// A folder replaced by a new one at the same path (`rm -rf build && mkdir build`, or an
/// updater moving a new `app` in place of the old one): the journal reports the folder itself,
/// but not the old contents, whose records name a parent that no longer exists. None of the
/// old contents may come back, after catching up or live.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_replaced_at_the_same_path_leaves_nothing_behind() {
    let (_, cache, _tmp) = temp_cache("replaced");
    let me = Path::new(r"C:\Users\me");
    let build = me.join("build");
    let app = me.join("app");
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    let fs = FakeFs::new();
    fs.insert_dir(
        &build,
        vec![
            file("old-report.txt"),
            Entry::new("sub", EntryKind::Dir, 0, None, 0),
        ],
    );
    fs.insert_dir(build.join("sub"), vec![file("old-nested-report.txt")]);
    fs.insert_dir(&app, vec![file("old-app-report.txt")]);
    let journal = FakeJournal::new(5);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc));
        wait("journal caught up", || svc.status().live);
        assert_eq!(found(&svc, "report").len(), 3);
    }
    // While Arke is closed: `build` is deleted and made again, `app` is swapped for a new
    // folder moved in under the same name.
    fs.remove_dir(&build);
    journal.push(&build, false);
    fs.insert_dir(&build, vec![file("new-report.txt")]);
    journal.push(&build, false);
    journal.push(build.join("new-report.txt"), false);
    fs.remove_dir(&app);
    fs.insert_dir(&app, vec![file("new-app-report.txt")]);
    journal.push(&app, true);

    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("offline changes replayed", || {
        let f = found(&svc, "report");
        f.iter().any(|p| p.ends_with("new-report.txt"))
            && f.iter().any(|p| p.ends_with("new-app-report.txt"))
    });
    // Give any leftover a chance to show (the drain runs after a short settle).
    std::thread::sleep(Duration::from_millis(400));
    let mut f = found(&svc, "report");
    f.sort();
    assert_eq!(
        f,
        [
            app.join("new-app-report.txt").display().to_string(),
            build.join("new-report.txt").display().to_string(),
        ],
        "the old contents are gone after catching up"
    );

    // While running: replaced once more.
    fs.remove_dir(&build);
    journal.push(&build, false);
    fs.insert_dir(&build, vec![file("third-report.txt")]);
    journal.push(&build, false);
    journal.push(build.join("third-report.txt"), false);
    wait("live replacement", || {
        found(&svc, "report")
            .iter()
            .any(|p| p.ends_with("third-report.txt"))
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !found(&svc, "report")
            .iter()
            .any(|p| p.ends_with(r"build\new-report.txt")),
        "the previous contents are gone live too"
    );
    drop(svc);
}

/// Lost watch events soon after a rebuild schedule one for later instead of being ignored
/// (until the next daily refresh, changes they hid stayed missing).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn lost_watch_events_soon_after_a_rebuild_are_caught_up_later() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let mut o = opts(None);
    o.refresh_after = Duration::from_hours(24);
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, o, || {});
    wait("first build", || ready(&svc));
    // A change the watcher missed, then its overflow, right after the build.
    fs.add_file(Path::new(r"C:\a"), "missed-report.txt", 1);
    fs.emit(Path::new(r"C:\"), &WatchEvent::Rescan);
    wait("caught up once the gap is up", || {
        found(&svc, "missed-report").len() == 1
    });
    assert_eq!(svc.last_rebuild(), Some(Rebuild::WatchOverflow));
}

/// #884: a folder reported changed over and over (a program adding to it every few seconds) is
/// listed again to find what left it at most once per wait, not on every change; what left is
/// still found once the wait is over.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_changing_all_the_time_is_listed_once_per_wait() {
    let me = Path::new(r"C:\Users\me");
    let big = me.join("big");
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    let fs = FakeFs::new();
    fs.insert_dir(me, vec![Entry::new("big", EntryKind::Dir, 0, None, 0)]);
    fs.insert_dir(&big, vec![file("alpha.txt"), file("beta.txt")]);
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("index built", || ready(&svc));
    let folder_changed = || fs.emit(Path::new(r"C:\"), &WatchEvent::Changed(vec![big.clone()]));

    // Gone without a record of its own: found by listing the folder.
    fs.remove(&big, "beta.txt");
    folder_changed();
    wait("beta gone", || found(&svc, "beta").is_empty());

    // Listed a moment ago (as a folder of a million entries would make it wait): more changes
    // come, and none lists it before its turn.
    svc.shared
        .relist_after
        .lock()
        .insert(big.clone(), Instant::now() + Duration::from_secs(1));
    let calls = fs.read_dir_calls();
    fs.remove(&big, "alpha.txt");
    for _ in 0..5 {
        folder_changed();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(fs.read_dir_calls(), calls, "not listed before its turn");
    assert_eq!(found(&svc, "alpha").len(), 1, "not yet");
    wait("alpha gone once its turn came", || {
        found(&svc, "alpha").is_empty()
    });
    assert_eq!(
        fs.read_dir_calls() - calls,
        1,
        "listed once for all the changes"
    );
}

/// Linux's tree watch running out of inotify watches: the status says so and the index isn't
/// current, but nothing is rebuilt for it (a walk would only watch as much again), the folders
/// still watched keep working, and the next walk watches again and clears it.
#[test]
#[cfg_attr(windows, ignore = "written with Unix paths")]
fn a_partial_watch_is_shown_and_not_rebuilt_for() {
    let root = Path::new("/data");
    let fs = FakeFs::new();
    fs.insert_dir(
        root,
        vec![Entry::new("plan.txt", EntryKind::File, 1, None, 0)],
    );
    let o = IndexOptions {
        roots: vec![root.to_path_buf()],
        refresh_after: Duration::from_hours(24),
        ..opts(None)
    };
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, o, || {});
    wait("index built", || ready(&svc));
    assert!(!svc.status().partial);

    fs.emit(root, &WatchEvent::Partial);
    wait("shown", || svc.status().partial);
    fs.add_file(root, "new-plan.txt", 1);
    fs.emit(root, &WatchEvent::Changed(vec![root.join("new-plan.txt")]));
    wait("a watched change still arrives", || {
        found(&svc, "new-plan").len() == 1
    });
    assert_eq!(svc.last_rebuild(), Some(Rebuild::NoIndex), "not rebuilt");

    svc.rebuild();
    wait("watched again by the walk", || {
        !svc.status().partial && svc.last_rebuild() == Some(Rebuild::Requested)
    });
}

/// #2009, #2007: a change inside a folder the build doesn't go into is dropped before it is
/// stat'ed, by the same rules the build went by: a hidden system folder, and with "skip build
/// folders" a `bin` beside a `.csproj`. Nothing of them is recorded or counted, and a batch of
/// nothing but such changes starts no thread (#2006).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn changes_inside_folders_the_build_skips_are_dropped() {
    let fs = FakeFs::new();
    let hidden_system = 0x2 | 0x4;
    let proj = Path::new(r"C:\proj");
    fs.insert_dir(
        r"C:\",
        vec![
            Entry::new("$Extend", EntryKind::Dir, 0, None, hidden_system),
            Entry::new("proj", EntryKind::Dir, 0, None, 0),
        ],
    );
    fs.insert_dir(
        r"C:\$Extend",
        vec![Entry::new(
            "$Deleted",
            EntryKind::Dir,
            0,
            None,
            hidden_system,
        )],
    );
    fs.insert_dir(
        proj,
        vec![
            Entry::new("app.csproj", EntryKind::File, 1, None, 0),
            Entry::new("bin", EntryKind::Dir, 0, None, 0),
        ],
    );
    fs.insert_dir(
        proj.join("bin"),
        vec![Entry::new("app.dll", EntryKind::File, 1, None, 0)],
    );
    let o = IndexOptions {
        skip_build_dirs: true,
        ..opts(None)
    };
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, o, || {});
    wait("index built", || ready(&svc));
    assert!(found(&svc, "app.dll").is_empty(), "the build skipped bin");

    // Inside a build folder: dropped as it comes, so nothing is queued and no thread starts.
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![proj.join(r"bin\new.dll")]),
    );
    assert!(!svc.shared.draining.load(Ordering::Acquire));
    assert!(svc.shared.pending.lock().is_empty());

    // Inside a hidden system folder: dropped before the stat. Then a change that is recorded,
    // to know the batch went through.
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![PathBuf::from(r"C:\$Extend\$Deleted\00000001")]),
    );
    fs.add_file(proj, "readme.txt", 1);
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![proj.join("readme.txt")]),
    );
    wait("the recorded change found", || {
        found(&svc, "readme").len() == 1
    });
    assert_eq!(
        svc.shared.delta.read().as_ref().map(|d| d.len()),
        Some(1),
        "only the readme"
    );
    assert_eq!(svc.hot_folders(0, 10), [(proj.to_path_buf(), 1)]);
}

}

mod checkpoint {
//! Tests of checkpoints: resuming from them, and how often they are written.

use super::*;

/// Checkpoints are saved periodically while running. If the journal overwrites the build-time
/// position while closed, the next start resumes from the checkpoint instead of rebuilding,
/// and earlier recorded changes are kept.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn checkpoints_avoid_rebuilding_after_the_journal_wraps() {
    let (dir, cache, _tmp) = temp_cache("checkpoint");
    let fs = FakeFs::new();
    let a = Path::new(r"C:\a");
    fs.insert_dir(
        a,
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(1);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc) && svc.status().live);
        fs.add_file(a, "new-report.txt", 1);
        journal.push(a.join("new-report.txt"), false);
        wait("followed new file", || found(&svc, "new-report").len() == 1);
        wait("checkpoint saved", || dir.join("index.delta").exists());
        // Wait for it to write the latest position (checkpoints are spaced out by
        // CHECKPOINT_MAX_AGE).
        wait("checkpoint with the change", || svc.checkpoint_is_current());
    }
    // While closed: the journal wraps and the build-time position is gone.
    journal.forget_all();
    let walked = fs.read_dir_calls();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("cache loaded, journal resumed", || {
        ready(&svc) && svc.status().live
    });
    assert_eq!(fs.read_dir_calls(), walked, "no rewalk");
    assert_eq!(
        found(&svc, "new-report"),
        [r"C:\a\new-report.txt"],
        "checkpoint changes survive"
    );
    // Later changes are followed as usual.
    fs.add_file(a, "later-report.txt", 1);
    journal.push(a.join("later-report.txt"), false);
    wait("later changes", || found(&svc, "later-report").len() == 1);
    drop(svc);
}

/// With the journal: a merge saves an index that already holds the changes, a checkpoint for
/// it follows, and a restart after the journal wrapped picks both up without a rewalk.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn merged_changes_survive_a_restart() {
    let (_, cache, _tmp) = temp_cache("merge");
    let a = Path::new(r"C:\a");
    let fs = FakeFs::new();
    fs.insert_dir(
        a,
        vec![Entry::new("gone-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(9);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc) && svc.status().live);
        fs.remove(a, "gone-report.txt");
        journal.push(a.join("gone-report.txt"), false);
        for i in 0..=OVERLAY_MAX {
            let name = format!("new-report-{i}.txt");
            fs.add_file(a, &name, 1);
            journal.push(a.join(&name), false);
            wait("applied", || {
                svc.merges() > 0 || found(&svc, &name).len() == 1
            });
        }
        wait("merged", || svc.merges() == 1 && ready(&svc));
        wait("checkpoint for the merged index", || {
            svc.checkpoint_is_current()
        });
    }
    journal.forget_all();
    let walked = fs.read_dir_calls();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("resumed", || ready(&svc) && svc.status().live);
    assert_eq!(fs.read_dir_calls(), walked, "no rewalk");
    assert_eq!(svc.last_rebuild(), None);
    assert!(found(&svc, "gone-report").is_empty());
    assert_eq!(
        svc.search("new-report", Clock::default(), 100, false).len(),
        OVERLAY_MAX + 1
    );
    drop(svc);
}

/// Steady churn (a change every few ms, like a build running) no longer rewrites the
/// checkpoint at every tick: it is written once enough changed or the last one is old
/// enough, and the final state still makes it to disk.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn checkpoints_are_spaced_out_under_steady_churn() {
    let (_, cache, _tmp) = temp_cache("churn");
    let a = Path::new(r"C:\a");
    let fs = FakeFs::new();
    fs.insert_dir(
        a,
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(4);
    let started;
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc) && svc.status().live);
        started = Instant::now();
        let mut i = 0;
        while started.elapsed() < Duration::from_millis(1600) {
            let name = format!("tmp-{}.obj", i % 15);
            fs.add_file(a, &name, i);
            journal.push(a.join(&name), false);
            i += 1;
            // Long enough for each change to be applied (checkpoints wait for that).
            std::thread::sleep(Duration::from_millis(30));
        }
        let ticks = started.elapsed().as_millis() / CHECKPOINT_EVERY.as_millis();
        let (writes, _) = svc.checkpoint_writes();
        // Before: one per tick that found the queue empty (over 10 here). Now: the first,
        // then one per `max_age` (about 4).
        assert!(
            writes <= 7,
            "{writes} checkpoints in {ticks} ticks under steady churn"
        );
        // The last changes still reach the disk soon after things calm down.
        fs.add_file(a, "last-report.txt", 1);
        journal.push(a.join("last-report.txt"), false);
        wait("final checkpoint", || svc.checkpoint_is_current());
    }
    // A restart after the journal wrapped resumes from that checkpoint: nothing rewalked,
    // nothing lost.
    journal.forget_all();
    let walked = fs.read_dir_calls();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("resumed", || ready(&svc) && svc.status().live);
    assert_eq!(fs.read_dir_calls(), walked, "no rewalk");
    assert_eq!(found(&svc, "last-report"), [r"C:\a\last-report.txt"]);
    assert_eq!(svc.last_rebuild(), None);
    drop(svc);
}

/// Changes to a few files in `dir`, one every few ms (faster than they settle), until dropped:
/// a busy system drive, where the queue of changes to stat is hardly ever empty.
struct Churn {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Churn {
    fn start(fs: &Arc<FakeFs>, journal: &Arc<FakeJournal>, dir: &Path) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (fs, journal, dir, stopped) = (
            Arc::clone(fs),
            Arc::clone(journal),
            dir.to_path_buf(),
            Arc::clone(&stop),
        );
        let thread = std::thread::spawn(move || {
            let mut i = 0u64;
            while !stopped.load(Ordering::Relaxed) {
                let name = format!("tmp-{}.obj", i % 5);
                fs.add_file(&dir, &name, i);
                journal.push(dir.join(&name), false);
                i += 1;
                std::thread::sleep(Duration::from_millis(4));
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Churn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// #1389: with changes coming faster than they settle, the queue was never empty when a
/// checkpoint was due, so none was written: the one on disk kept its old position, and every
/// start replayed from there. Now the checkpoint moves on while changes keep coming, a restart
/// resumes from it and finds what changed while closed (even after the journal wrapped past the
/// build-time position), and the checkpoint moves on again.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn checkpoints_move_on_while_changes_keep_coming() {
    let (_, cache, _tmp) = temp_cache("busy");
    let root = Path::new(r"C:\");
    let a = Path::new(r"C:\a");
    let fs = FakeFs::new();
    fs.insert_dir(
        a,
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(6);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc) && svc.status().live);
        let churn = Churn::start(&fs, &journal, a);
        fs.add_file(a, "kept-report.txt", 1);
        journal.push(a.join("kept-report.txt"), false);
        let after_kept = journal.cursor(root).expect("position");
        wait("followed", || found(&svc, "kept-report").len() == 1);
        wait(
            "checkpoint past the change while changes keep coming",
            || svc.checkpointed(0).is_some_and(|c| c.usn >= after_kept.usn),
        );
        drop(churn);
        wait("checkpoint with the last change", || {
            svc.checkpoint_is_current()
        });
    }
    // While closed: the journal wraps past the build-time position, and a file is added.
    journal.forget_all();
    fs.add_file(a, "closed-report.txt", 1);
    journal.push(a.join("closed-report.txt"), false);
    let after_closed = journal.cursor(root).expect("position");

    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("resumed from the checkpoint", || {
        ready(&svc) && svc.status().live
    });
    wait("the change made while closed replayed", || {
        found(&svc, "closed-report").len() == 1
    });
    assert_eq!(found(&svc, "closed-report"), [r"C:\a\closed-report.txt"]);
    assert_eq!(found(&svc, "kept-report"), [r"C:\a\kept-report.txt"]);
    assert_eq!(svc.last_rebuild(), None, "no rebuild");
    let churn = Churn::start(&fs, &journal, a);
    fs.add_file(a, "later-report.txt", 1);
    journal.push(a.join("later-report.txt"), false);
    let after_later = journal.cursor(root).expect("position");
    assert!(after_later.usn > after_closed.usn);
    wait("followed after the restart", || {
        found(&svc, "later-report").len() == 1
    });
    wait("checkpoint moves on after the restart", || {
        svc.checkpointed(0)
            .is_some_and(|c| c.usn >= after_later.usn)
    });
    drop(churn);
    drop(svc);
}

/// Write volume of checkpoints over a day on a busy developer disk, old rule against new.
/// Model from the field log: about 37 changes/s, rebuilt at 100k changes (every ~45 min), a
/// checkpoint costing ~100 bytes per recorded change.
#[test]
fn checkpoint_policy_cuts_daily_writes() {
    let tick = Duration::from_mins(2);
    let per_tick = 37 * 120;
    let simulate = |due: &dyn Fn(u64, Option<Duration>) -> bool| {
        let (mut overlay, mut bytes, mut since, mut changed) = (0u64, 0u64, None, 0u64);
        for _ in 0..(24 * 30) {
            overlay += per_tick;
            changed += per_tick;
            since = since.map(|s: Duration| s + tick);
            if overlay > 100_000 {
                // Rebuild: the overlay starts over.
                overlay = 0;
                changed = 0;
                continue;
            }
            if due(changed, since) {
                bytes += overlay * 100;
                changed = 0;
                since = Some(Duration::ZERO);
            }
        }
        bytes
    };
    let policy = CheckpointPolicy::DEFAULT;
    let before = simulate(&|_, _| true);
    let after = simulate(&|changes, age| policy.due(changes, true, age));
    // About 3.6 GB a day before, 0.8 GB after.
    assert!(
        after * 4 <= before,
        "before {} MB/day, after {} MB/day",
        before >> 20,
        after >> 20
    );
    assert!(policy.due(1, false, None), "first one in a run right away");
    assert!(!policy.due(0, false, Some(Duration::from_hours(5))));
    assert!(policy.due(policy.records, true, Some(Duration::ZERO)));
    assert!(!policy.due(1, true, Some(Duration::ZERO)));
    assert!(policy.due(1, true, Some(policy.max_age)));
    assert!(!policy.due(0, true, Some(policy.max_age)));
    assert!(policy.due(0, true, Some(policy.position_age)));
}

}

mod compare {
//! A search of an index with changes since its build (the delta) finds just what a search of a
//! fresh build of the same files finds: every kind of query, and words typed letter by letter
//! (each narrowing the one before).

use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::index::IndexHit;

/// The clock the queries run at (`dm:` counts back from it).
const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn when(days_ago: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs((NOW - days_ago * DAY) as u64)
}

fn f(name: &str, size: u64, days_ago: i64) -> Entry {
    Entry::new(name, EntryKind::File, size, Some(when(days_ago)), 0)
}

fn d(name: &str) -> Entry {
    Entry::new(name, EntryKind::Dir, 0, Some(when(30)), 0)
}

const KB: u64 = 1024;
const MB: u64 = 1024 * 1024;

fn files() -> Arc<FakeFs> {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\",
        vec![
            d("docs"),
            d("photos"),
            d("music"),
            d("code"),
            d("old"),
            f("report-2026.pdf", 700 * KB, 4),
        ],
    );
    fs.insert_dir(
        r"C:\docs",
        vec![
            f("report.docx", 30 * KB, 2),
            f("Report final.pdf", 2 * MB, 40),
            f("notes.txt", KB, 0),
            f("季報告.xlsx", 50 * KB, 5),
            f("budget.xlsx", 20 * MB, 100),
            d("sub"),
        ],
    );
    fs.insert_dir(
        r"C:\docs\sub",
        vec![f("deep-report.md", 2 * KB, 1), f("readme.txt", 0, 1)],
    );
    fs.insert_dir(
        r"C:\photos",
        vec![
            f("IMG_0001.jpg", 3 * MB, 3),
            f("IMG_0002.JPG", 4 * MB, 400),
            f("cover.png", 500 * KB, 1),
            f("holiday.mp4", 200 * MB, 10),
            d("raw"),
        ],
    );
    fs.insert_dir(r"C:\photos\raw", vec![f("dsc0001.nef", 25 * MB, 3)]);
    fs.insert_dir(
        r"C:\music",
        vec![f("song.mp3", 5 * MB, 60), f("album.zip", 80 * MB, 1)],
    );
    fs.insert_dir(
        r"C:\code",
        vec![f("main.rs", 4 * KB, 0), f("app.exe", 12 * MB, 0)],
    );
    fs.insert_dir(
        r"C:\old",
        vec![
            f("archive.7z", 1024 * MB, 800),
            f("report-old.doc", 10 * KB, 900),
        ],
    );
    fs
}

/// Every change a day brings, made to `fs` and told to `journal` as one read of it.
fn change(fs: &FakeFs, journal: &FakeJournal) {
    use crate::journal::Change;
    let at = |p: &str| Change::at(p, false);
    // A new file, one gone, one grown and touched.
    fs.add_entry(Path::new(r"C:\docs"), f("new-report.pdf", 3 * MB, 0));
    fs.remove(Path::new(r"C:\docs"), "notes.txt");
    fs.add_entry(Path::new(r"C:\photos"), f("cover.png", 5 * MB, 0));
    // A file renamed, and one renamed in letter case only.
    fs.remove(Path::new(r"C:\code"), "main.rs");
    fs.add_entry(Path::new(r"C:\code"), f("lib.rs", 4 * KB, 0));
    fs.remove(Path::new(r"C:\photos"), "IMG_0002.JPG");
    fs.add_entry(Path::new(r"C:\photos"), f("img_0002.jpg", 4 * MB, 400));
    // A new folder with a file, a folder deleted with what it holds, a folder renamed.
    fs.insert_dir(r"C:\music\live", vec![f("live-report.mp3", 6 * MB, 2)]);
    fs.remove_dir(Path::new(r"C:\docs\sub"));
    fs.rename_dir(Path::new(r"C:\old"), Path::new(r"C:\archive-old"));
    journal.push_batch(vec![
        at(r"C:\docs\new-report.pdf"),
        at(r"C:\docs\notes.txt"),
        at(r"C:\photos\cover.png"),
        at(r"C:\code\main.rs"),
        at(r"C:\code\lib.rs"),
        at(r"C:\photos\IMG_0002.JPG"),
        at(r"C:\photos\img_0002.jpg"),
        at(r"C:\music\live"),
        at(r"C:\music\live\live-report.mp3"),
        at(r"C:\docs\sub"),
    ]);
    journal.push_rename(r"C:\old", r"C:\archive-old");
}

/// Every hit of `query` with its score, best first; hits of equal score by path, since which of
/// those comes first follows where each item sits (the main index or the delta), not the query.
fn hits(svc: &IndexService, query: &str) -> Vec<(i64, String)> {
    let clock = Clock {
        now: NOW,
        utc_offset: 0,
    };
    let found = svc.search(query, clock, 1000, false);
    let scores: Vec<i64> = found.iter().map(|h| i64::from(h.score())).collect();
    assert!(
        scores.windows(2).all(|w| w[0] >= w[1]),
        "{query:?}: not best first {scores:?}"
    );
    // What a hit says of its item too: its size and when it was written.
    let seen = |h: &IndexHit| {
        let secs = h
            .modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        format!("{} ({} B, {secs:?})", h.path.display(), h.size)
    };
    let mut out: Vec<(i64, String)> = found
        .iter()
        .map(|h| (i64::from(h.score()), seen(h)))
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    out
}

/// The paths of `hits`.
fn paths_of(hits: &[(i64, String)]) -> Vec<&str> {
    hits.iter()
        .map(|(_, p)| p.split(" (").next().unwrap_or(p))
        .collect()
}

const QUERIES: &[&str] = &[
    "report",
    "REPORT",
    "repo",
    "report final",
    "new report",
    "'report.docx",
    "'report",
    "rprt",
    "report*",
    "*report*",
    "*.pdf",
    "*.*",
    "img_000?.jpg",
    "a*z",
    "ext:pdf",
    "ext:pdf;docx",
    "ext:jpg",
    "type:image",
    "type:video;audio",
    "type:archive",
    "type:document",
    "type:code",
    "type:app",
    "type:folder",
    "folder:",
    "folder: o",
    "file: report",
    "size:>1mb",
    "size:1mb..10mb",
    "size:large",
    "size:empty",
    "size:huge",
    "dm:today",
    "dm:7d",
    "dm:>2026-01-01",
    "ext:pdf dm:7d",
    "type:image size:>1mb",
    r"docs\report",
    r"music\live",
    r"archive-old\report",
    r"old\report",
    "季",
    "季報告",
    "notes",
    "sub",
    "deep",
    "main",
    "lib",
    "live",
    "cover size:>4mb",
];

/// What the index with its delta finds is what a fresh build finds, query by query, each with
/// the same score; and so for words typed a letter at a time, each search narrowing the one
/// before.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_delta_finds_what_a_fresh_build_finds() {
    let (_, cache, _tmp) = temp_cache("compare");
    let fs = files();
    let journal = FakeJournal::new(7);
    let changed = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("first build", || ready(&changed) && changed.status().live);
    let built = changed.rebuilds();
    change(&fs, &journal);
    wait("changes recorded", || {
        paths_of(&hits(&changed, "live-report")) == [r"C:\music\live\live-report.mp3"]
            && paths_of(&hits(&changed, "report-old")) == [r"C:\archive-old\report-old.doc"]
            && hits(&changed, "notes").is_empty()
    });
    assert_eq!(
        changed.rebuilds(),
        built,
        "the changes are in the delta, no rebuild"
    );

    let fresh = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
    wait("fresh build", || ready(&fresh));

    let differ = compare(&changed, &fresh, "running");
    assert!(
        differ.is_empty(),
        "{} differ:\n{}",
        differ.len(),
        differ.join("\n")
    );

    // Started again: the saved index with its log of changes read back gives the same.
    drop(changed);
    let again = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    // Live as soon as the journal has said what it holds; what it brings again from the saved
    // positions is put in a moment later, so wait for the changes themselves too.
    wait("started again", || {
        ready(&again)
            && again.status().live
            && paths_of(&hits(&again, "live-report")) == [r"C:\music\live\live-report.mp3"]
            && paths_of(&hits(&again, "report-old")) == [r"C:\archive-old\report-old.doc"]
            && hits(&again, "notes").is_empty()
    });
    let differ = compare(&again, &fresh, "started again");
    assert!(
        differ.is_empty(),
        "{} differ:\n{}",
        differ.len(),
        differ.join("\n")
    );
    drop(again);
    drop(fresh);
}

/// The queries where `changed` and `fresh` don't find the same, each with both answers.
fn compare(changed: &IndexService, fresh: &IndexService, when: &str) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut check = |what: String, query: &str| {
        let (got, want) = (hits(changed, query), hits(fresh, query));
        if got != want {
            wrong.push(format!(
                "{when}, {what}\n  delta: {got:?}\n  fresh: {want:?}"
            ));
        }
    };
    for query in QUERIES {
        check(format!("{query:?}"), query);
    }
    // Typed a letter at a time: each search narrows the matches of the one before.
    for word in ["report", "live-report", "img", "季報告"] {
        let chars: Vec<char> = word.chars().collect();
        for n in 1..=chars.len() {
            let typed: String = chars[..n].iter().collect();
            check(format!("typed {typed:?}"), &typed);
        }
    }
    wrong
}

}

mod folders {
//! Tests of what the service answers about a folder: its items and sizes.

use super::*;
use crate::fs::WatchEvent;

fn items(svc: &IndexService) -> Option<usize> {
    let mut count = 0;
    svc.items_under(
        Path::new(r"\\nas\s"),
        false,
        &AtomicBool::new(false),
        &mut |_, _| {
            count += 1;
            std::ops::ControlFlow::Continue(())
        },
    )
    .map(|_| count)
}

/// A search may take a folder's items from the index only while the index is known to be
/// current: walked in this run with the watcher working. Not once the watcher lost events
/// (until a rewalk after watching again), and not for a saved index loaded at startup
/// before the rewalk that catches up on changes made meanwhile.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn items_come_from_the_index_only_while_it_is_current() {
    let (_, cache, _tmp) = temp_cache("current");
    let fs = share_fs();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        share_opts(Some(cache.clone())),
        || {},
    );
    wait("built", || ready(&svc));
    assert_eq!(items(&svc), Some(2));
    fs.emit(Path::new(r"\\nas\s"), &WatchEvent::Rescan);
    assert_eq!(items(&svc), None, "the watcher lost events");
    wait("rewalked", || svc.rebuilds() == 2 && ready(&svc));
    assert_eq!(items(&svc), Some(2), "watched again and walked");
    drop(svc);

    // Started again with the saved index: not current until the catch-up rewalk ends.
    fs.hang(r"\\nas\s");
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        share_opts(Some(cache)),
        || {},
    );
    wait("loaded", || svc.status().count.is_some());
    assert!(svc.status().scanning.is_some(), "catching up");
    assert_eq!(items(&svc), None);
    fs.release_all();
    wait("caught up", || ready(&svc));
    assert_eq!(items(&svc), Some(2));
    assert_eq!(svc.last_rebuild(), Some(Rebuild::Resumed));
    drop(svc);
}

/// An index cut off at the item limit never stands in for a walk: folders it didn't get to
/// would look empty.
#[test]
fn a_truncated_index_is_not_used_for_items() {
    let svc = IndexService::start(
        share_fs() as Arc<dyn Fs>,
        IndexOptions {
            max_items: Some(2),
            ..share_opts(None)
        },
        || {},
    );
    wait("built", || ready(&svc));
    assert_eq!(items(&svc), None);
}

/// Below a local drive the index stands in for a search's walk too (#563): the search lists
/// only the folders the index doesn't enter and finds what a walk finds. Once the index
/// isn't known to be current, the search walks, and still finds it all.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_search_below_a_local_drive_takes_the_index() {
    use crate::index::ItemSink;
    use crate::search::{SearchResults, SearchService, TreeSource};
    let fs = FakeFs::new();
    let dir = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0);
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    fs.insert_dir(r"C:\", vec![dir("work")]);
    fs.insert_dir(
        r"C:\work",
        vec![dir("docs"), dir("node_modules"), file("plan.txt")],
    );
    fs.insert_dir(r"C:\work\docs", vec![file("plan-b.txt")]);
    fs.insert_dir(r"C:\work\node_modules", vec![file("plan-lib.js")]);
    let svc = Arc::new(IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            roots: vec![PathBuf::from(r"C:\")],
            skip_build_dirs: true,
            ..share_opts(None)
        },
        || {},
    ));
    wait("built", || ready(&svc));
    let source: TreeSource = {
        let svc = Arc::clone(&svc);
        Arc::new(
            move |dir: &Path, show_hidden: bool, cancel: &AtomicBool, found: &mut ItemSink<'_>| {
                svc.items_under(dir, show_hidden, cancel, found)
            },
        )
    };
    let (tx, rx) = flume::unbounded::<SearchResults>();
    let search = SearchService::with_index(
        Arc::clone(&fs) as Arc<dyn Fs>,
        Arc::new(move |r| {
            let _ = tx.send(r);
        }),
        Some(source),
    );
    let find = |what: &str| {
        let g = search.start(PathBuf::from(r"C:\work"), false, what, Clock::default());
        let r = loop {
            let r = rx.recv_timeout(Duration::from_secs(5)).expect("no result");
            if r.generation == g && !r.searching {
                break r;
            }
        };
        let mut found: Vec<String> = r.hits.iter().map(|h| h.rel.to_string()).collect();
        found.sort();
        found
    };
    let all = [r"docs\plan-b.txt", r"node_modules\plan-lib.js", "plan.txt"];
    let listed = fs.read_dir_calls();
    assert_eq!(find("plan"), all);
    assert_eq!(
        fs.read_dir_calls() - listed,
        1,
        "only node_modules is listed"
    );

    fs.emit(Path::new(r"C:\"), &WatchEvent::Rescan);
    assert_eq!(find("plan"), all, "walked");
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn folder_sizes_come_from_the_index_only_when_journaled_and_live() {
    let (_, cache, _tmp) = temp_cache("sizes");
    let me = Path::new(r"C:\Users\me");
    let fs = FakeFs::new();
    fs.insert_dir(
        me.join("docs"),
        vec![Entry::new("a.txt", EntryKind::File, 10, None, 0)],
    );
    let cancel = AtomicBool::new(false);
    let sizes = |svc: &IndexService| {
        svc.child_dir_sizes(me, &cancel)
            .map(|v| v.into_iter().map(|(n, s)| (n, s.bytes)).collect::<Vec<_>>())
    };
    {
        // Watching only: changes made while closed may be missing, so walk instead.
        let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts(None), || {});
        wait("built", || ready(&svc));
        assert_eq!(sizes(&svc), None);
    }
    let journal = FakeJournal::new(3);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("journal caught up", || ready(&svc) && svc.status().live);
    assert_eq!(sizes(&svc), Some(vec![("docs".to_string(), 10)]));
    // A live change shows up without a walk.
    fs.add_file(&me.join("docs"), "b.txt", 5);
    journal.push(me.join("docs").join("b.txt"), false);
    let calls = fs.read_dir_calls();
    wait("live change", || {
        sizes(&svc) == Some(vec![("docs".to_string(), 15)])
    });
    assert_eq!(fs.read_dir_calls(), calls, "answered from the index");
    drop(svc);
}

/// The service lists other people's profile folders without contents, so an index built from
/// its listing has nothing in them: a count of the profiles folder walks them (`Default` can
/// be read, Bob's can't: "at least"), one inside them is walked instead. An index built by a
/// walk has what could be read already and counts it once.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn hidden_profiles_count_from_the_index() {
    use crate::dirsize::Profiles;
    use crate::journal::{LISTED_ROOT, Listed};
    let (dir, cache, _tmp) = temp_cache("profiles");
    let fs = FakeFs::new();
    let file = |name: &str, size| Entry::new(name, EntryKind::File, size, None, 0);
    let folder = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0x10);
    fs.insert_dir(
        r"C:\Users",
        vec![folder("me"), folder("Default"), folder("Bob")],
    );
    fs.insert_dir(r"C:\Users\me", vec![file("mine.txt", 10)]);
    // Bob's folder can't be listed (not in the fake).
    fs.insert_dir(r"C:\Users\Default", vec![file("NTUSER.DAT", 300)]);
    let profiles = Profiles {
        dir: PathBuf::from(r"C:\Users"),
        mine: Some(PathBuf::from(r"C:\Users\me")),
    };
    let cancel = AtomicBool::new(false);
    let item = |parent, name: &str, dir: bool, size| Listed {
        parent,
        name: name.into(),
        attributes: if dir { 0x10 } else { 0x20 },
        size,
        mtime: 0,
        link: false,
    };
    for listed in [true, false] {
        let _ = std::fs::remove_dir_all(&dir);
        let journal = FakeJournal::new(3);
        if listed {
            journal.set_listing(
                r"C:\",
                vec![
                    item(LISTED_ROOT, "Users", true, 0),
                    item(0, "me", true, 0),
                    item(0, "Default", true, 0),
                    item(0, "Bob", true, 0),
                    item(1, "mine.txt", false, 10),
                ],
            );
        }
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("journal caught up", || ready(&svc) && svc.status().live);
        let users = svc
            .usage_below(
                Path::new(r"C:\users"),
                0,
                Some(&profiles),
                &cancel,
                &mut |_| {},
            )
            .expect("from the index");
        assert_eq!(users.usage.bytes, 310, "listed: {listed}");
        if listed {
            assert!(users.usage.partial, "Bob's can't be read");
        }
        let mine = svc
            .usage_below(
                Path::new(r"C:\Users\me"),
                0,
                Some(&profiles),
                &cancel,
                &mut |_| {},
            )
            .expect("from the index");
        assert_eq!((mine.usage.bytes, mine.usage.partial), (10, false));
        let inside = svc.usage_below(
            Path::new(r"C:\Users\Default"),
            0,
            Some(&profiles),
            &cancel,
            &mut |_| {},
        );
        assert_eq!(inside, None, "walked instead");
        drop(svc);
    }
}

/// Build folders the index skips are walked together after its part: the totals are those of
/// a full walk, the running totals grow while that goes on (starting from the index's part),
/// a count with nothing skipped doesn't report, and cancelling gives up.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn usage_below_walks_skipped_folders_together_and_reports() {
    let (_, cache, _tmp) = temp_cache("unindexed");
    let fs = FakeFs::new();
    let file = |name: &str, size| Entry::new(name, EntryKind::File, size, None, 0);
    let folder = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0x10);
    fs.insert_dir(r"C:\", vec![folder("proj"), folder("docs")]);
    fs.insert_dir(
        r"C:\proj",
        vec![
            file("main.rs", 10),
            file("Cargo.toml", 1),
            folder("target"),
            folder("sub"),
        ],
    );
    fs.insert_dir(r"C:\proj\target", vec![file("a.o", 1000), folder("deep")]);
    fs.insert_dir(r"C:\proj\target\deep", vec![file("b.o", 200)]);
    fs.insert_dir(
        r"C:\proj\sub",
        vec![file("s.rs", 5), folder("node_modules")],
    );
    fs.insert_dir(r"C:\proj\sub\node_modules", vec![file("x.js", 30)]);
    fs.insert_dir(r"C:\docs", vec![file("a.pdf", 50)]);
    fs.set_delay(r"C:\proj\target", Duration::from_millis(350));
    let journal = FakeJournal::new(3);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            skip_build_dirs: true,
            ..journal_opts(&cache, &journal)
        },
        || {},
    );
    wait("journal caught up", || ready(&svc) && svc.status().live);
    let cancel = AtomicBool::new(false);
    let mut reports: Vec<crate::dirsize::Space> = Vec::new();
    let space = svc
        .usage_below(Path::new(r"C:\"), 4096, None, &cancel, &mut |s| {
            reports.push(s.clone());
        })
        .expect("from the index");
    let walk = crate::dirsize::usage(&*fs, Path::new(r"C:\"), 4096, &cancel, &mut |_| {}).unwrap();
    assert_eq!(space.usage, walk.usage, "same as walking everything");
    let by_name = |s: &crate::dirsize::Space| {
        let mut v: Vec<_> = s.children.iter().map(|(p, b)| (p.clone(), *b)).collect();
        v.sort();
        v
    };
    assert_eq!(by_name(&space), by_name(&walk));
    assert!(
        !reports.is_empty(),
        "reported while walking the skipped folders"
    );
    assert!(reports.iter().all(|r| r.usage.bytes <= space.usage.bytes));
    assert!(
        reports.iter().all(|r| r.usage.bytes >= 66),
        "the index part is in it"
    );
    assert!(
        reports
            .windows(2)
            .all(|w| w[0].usage.bytes <= w[1].usage.bytes)
    );

    // Nothing skipped below: no report.
    let mut quiet = 0;
    let docs = svc
        .usage_below(Path::new(r"C:\docs"), 0, None, &cancel, &mut |_| quiet += 1)
        .expect("from the index");
    assert_eq!((docs.usage.bytes, quiet), (50, 0));

    // Cancelled during the walk: gives up.
    let stop = AtomicBool::new(false);
    let stopped = svc.usage_below(Path::new(r"C:\"), 0, None, &stop, &mut |_| {
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(stopped, None);
    drop(svc);
}

/// Built from the service's listing, the index counts the build folders it skips: a whole
/// drive is counted without walking anything, the same as walking it. One that changes after
/// the build is walked when counted (so the change counts) and that walk stands in from then
/// on, until it changes again; a restart that resumes from a checkpoint still knows it
/// changed.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn skipped_build_folders_count_from_the_listing_and_follow_changes() {
    let (dir, cache, _tmp) = temp_cache("skipped-totals");
    let fs = FakeFs::new();
    let file = |name: &str, size| Entry::new(name, EntryKind::File, size, None, 0);
    let folder = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0x10);
    fs.insert_dir(r"C:\", vec![folder("proj"), folder("docs")]);
    fs.insert_dir(
        r"C:\proj",
        vec![
            file("main.rs", 10),
            file("Cargo.toml", 1),
            folder("target"),
            folder("sub"),
        ],
    );
    fs.insert_dir(r"C:\proj\target", vec![file("a.o", 1000), folder("deep")]);
    fs.insert_dir(r"C:\proj\target\deep", vec![file("b.o", 200)]);
    fs.insert_dir(
        r"C:\proj\sub",
        vec![file("s.rs", 5), folder("node_modules")],
    );
    fs.insert_dir(r"C:\proj\sub\node_modules", vec![file("x.js", 30)]);
    fs.insert_dir(r"C:\docs", vec![file("a.pdf", 50)]);
    let journal = FakeJournal::new(3);
    journal.set_listing_from(fs.as_ref(), r"C:\");
    let options = || IndexOptions {
        skip_build_dirs: true,
        ..journal_opts(&cache, &journal)
    };
    let cancel = AtomicBool::new(false);
    let walk =
        || crate::dirsize::usage(&*fs, Path::new(r"C:\"), 4096, &cancel, &mut |_| {}).unwrap();
    let by_name = |s: &crate::dirsize::Space| {
        let mut v: Vec<_> = s.children.iter().map(|(p, b)| (p.clone(), *b)).collect();
        v.sort();
        v
    };
    let target = Path::new(r"C:\proj\target");
    {
        let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options(), || {});
        wait("journal caught up", || ready(&svc) && svc.status().live);
        let count = || {
            svc.usage_below(Path::new(r"C:\"), 4096, None, &cancel, &mut |_| {})
                .expect("from the index")
        };
        let want = walk();
        let calls = fs.read_dir_calls();
        let space = count();
        assert_eq!(fs.read_dir_calls(), calls, "nothing walked");
        assert_eq!(space.usage, want.usage);
        assert_eq!(by_name(&space), by_name(&want));
        let sizes = svc.child_dir_sizes(Path::new(r"C:\proj"), &cancel).unwrap();
        assert_eq!(fs.read_dir_calls(), calls, "folder sizes too");
        assert!(sizes.contains(&(
            "target".to_string(),
            crate::dirsize::DirSize {
                bytes: 1200,
                files: 2,
                partial: false,
            }
        )));

        // A build writes into target: it is walked once, then its walk counts.
        fs.add_file(target, "c.o", 7);
        journal.push(target.join("c.o"), false);
        let want = walk();
        let calls = fs.read_dir_calls();
        let space = count();
        assert_eq!(space.usage, want.usage, "the change counts");
        assert_eq!(by_name(&space), by_name(&want));
        assert_eq!(
            fs.read_dir_calls(),
            calls + 2,
            "target and target\\deep walked"
        );
        let calls = fs.read_dir_calls();
        assert_eq!(count().usage, want.usage);
        assert_eq!(fs.read_dir_calls(), calls, "the walk stands in");
        // Gone from node_modules: walked again for the change.
        fs.remove(Path::new(r"C:\proj\sub\node_modules"), "x.js");
        journal.push(r"C:\proj\sub\node_modules\x.js", false);
        let want = walk();
        assert_eq!(count().usage, want.usage);
        wait("checkpoint with the changes", || {
            svc.checkpoint_is_current()
        });
        assert!(dir.join("index.delta").exists());
    }
    // Closed, the journal wraps: the next start resumes from the checkpoint, which says
    // target changed after the build (its walk wasn't kept).
    journal.forget_all();
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options(), || {});
    wait("resumed", || ready(&svc) && svc.status().live);
    let want = walk();
    let calls = fs.read_dir_calls();
    let space = svc
        .usage_below(Path::new(r"C:\"), 4096, None, &cancel, &mut |_| {})
        .expect("from the index");
    assert_eq!(space.usage, want.usage, "no stale totals after the restart");
    assert_eq!(
        fs.read_dir_calls(),
        calls + 3,
        "target, its deep and node_modules walked"
    );
    drop(svc);
}

}

mod hot {
//! Tests of the index status data: changes per folder over the last hour, and each root's
//! item count and last change (#884).

use super::*;
use crate::fs::WatchEvent;
use crate::index_service::HOT_FOLDERS_KEPT;
use crate::index_service::hot::HotFolders;

/// A table counting over a 60 s window (slices of 5 s) from `start`.
fn table(start: Instant) -> HotFolders {
    HotFolders::new(Duration::from_secs(60), start)
}

#[test]
fn changes_are_counted_per_folder_with_a_threshold_and_a_maximum() {
    let start = Instant::now();
    let mut hot = table(start);
    let counts = [(r"C:\a", 50), (r"C:\b", 30), (r"C:\c", 20), (r"C:\d", 5)];
    for (dir, n) in counts {
        for _ in 0..n {
            hot.add(Path::new(dir), start);
        }
    }
    let at = start + Duration::from_secs(1);
    // Most changed first, only those above the threshold (not equal to it).
    assert_eq!(
        hot.busiest(20, 10, at),
        [(PathBuf::from(r"C:\a"), 50), (PathBuf::from(r"C:\b"), 30)]
    );
    assert_eq!(hot.busiest(19, 10, at).len(), 3);
    assert_eq!(hot.busiest(0, 10, at).len(), 4);
    // At most `max`, keeping the busiest.
    assert_eq!(
        hot.busiest(0, 2, at),
        [(PathBuf::from(r"C:\a"), 50), (PathBuf::from(r"C:\b"), 30)]
    );
    assert!(hot.busiest(0, 0, at).is_empty());
    assert!(hot.busiest(50, 10, at).is_empty());
}

#[test]
fn old_counts_age_out_of_the_window() {
    let start = Instant::now();
    let mut hot = table(start);
    let dir = Path::new(r"C:\busy");
    for _ in 0..10 {
        hot.add(dir, start);
    }
    // Half a window later, more.
    let later = start + Duration::from_secs(30);
    for _ in 0..4 {
        hot.add(dir, later);
    }
    let total = |hot: &HotFolders, at: Instant| hot.busiest(0, 1, at).first().map(|(_, n)| *n);
    assert_eq!(total(&hot, later), Some(14), "both still inside the window");
    // Past the window for the first ten, not for the last four.
    assert_eq!(total(&hot, start + Duration::from_secs(70)), Some(4));
    // Past the window for all.
    assert_eq!(total(&hot, start + Duration::from_secs(120)), None);
    // And a change after a long quiet time starts from nothing.
    hot.add(dir, start + Duration::from_secs(300));
    assert_eq!(total(&hot, start + Duration::from_secs(301)), Some(1));
}

#[test]
fn the_table_stays_small_and_keeps_the_busiest() {
    let start = Instant::now();
    let mut hot = table(start);
    let busy = Path::new(r"C:\busy");
    for _ in 0..100 {
        hot.add(busy, start);
    }
    for i in 0..HOT_FOLDERS_KEPT * 3 {
        hot.add(Path::new(&format!(r"C:\once\{i}")), start);
        assert!(hot.len() <= HOT_FOLDERS_KEPT);
    }
    assert_eq!(hot.busiest(50, 5, start), [(busy.to_path_buf(), 100)]);
}

/// Each drive's busiest folders are listed, however much busier the system drive is.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn busiest_folders_are_listed_for_every_drive() {
    let (a, b, x) = (
        PathBuf::from(r"C:\a"),
        PathBuf::from(r"C:\b"),
        PathBuf::from(r"D:\x"),
    );
    let fs = FakeFs::new();
    for dir in [&a, &b, &x] {
        fs.insert_dir(dir, Vec::new());
    }
    let options = IndexOptions {
        roots: vec![PathBuf::from(r"C:\"), PathBuf::from(r"D:\")],
        ..opts(None)
    };
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options, || {});
    wait("index built", || ready(&svc));
    let emit = |dir: &Path, count: usize| {
        let root = dir.ancestors().last().unwrap_or(dir).to_path_buf();
        for i in 0..count {
            let name = format!("file{i}.txt");
            fs.add_file(dir, &name, 1);
            fs.emit(&root, &WatchEvent::Changed(vec![dir.join(&name)]));
        }
    };
    emit(&a, 6);
    emit(&b, 4);
    emit(&x, 1);
    let total = || svc.hot_folders(0, 10).iter().map(|(_, n)| *n).sum::<u32>();
    wait("changes counted", || total() == 11);
    assert_eq!(svc.hot_folders(0, 2), [(a.clone(), 6), (b, 4)]);
    assert_eq!(svc.hot_folders_per_root(0, 1), [(a, 6), (x, 1)]);
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_service_counts_what_it_records_but_not_excluded_folders() {
    let me = Path::new(r"C:\Users\me");
    let (busy, quiet, skipped) = (me.join("busy"), me.join("quiet"), me.join("skipped"));
    let fs = FakeFs::new();
    fs.insert_dir(
        me,
        vec![
            Entry::new("busy", EntryKind::Dir, 0, None, 0),
            Entry::new("quiet", EntryKind::Dir, 0, None, 0),
            Entry::new("skipped", EntryKind::Dir, 0, None, 0),
        ],
    );
    for dir in [&busy, &quiet, &skipped] {
        fs.insert_dir(dir, Vec::new());
    }
    let options = IndexOptions {
        excluded: vec![skipped.clone()],
        ..opts(None)
    };
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options, || {});
    wait("index built", || ready(&svc));
    let emit = |dir: &Path, count: usize| {
        for i in 0..count {
            let name = format!("file{i}.txt");
            fs.add_file(dir, &name, 1);
            fs.emit(
                Path::new(r"C:\"),
                &WatchEvent::Changed(vec![dir.join(&name)]),
            );
        }
    };
    // Fewer than the test build's OVERLAY_MAX (20) in all, or the changes are merged.
    emit(&busy, 12);
    emit(&quiet, 3);
    emit(&skipped, 12);
    let total = || svc.hot_folders(0, 10).iter().map(|(_, n)| *n).sum::<u32>();
    wait("changes counted", || total() == 15);
    assert_eq!(
        svc.hot_folders(0, 10),
        [(busy.clone(), 12), (quiet, 3)],
        "nothing counted for the excluded folder"
    );
    // The threshold and the maximum, through the service.
    assert_eq!(svc.hot_folders(3, 10), [(busy.clone(), 12)]);
    assert_eq!(svc.hot_folders(0, 1), [(busy, 12)]);
    assert!(svc.hot_folders(12, 10).is_empty());
    // Two hours later they're all gone.
    let later = Instant::now() + Duration::from_hours(2);
    assert!(svc.hot_folders_at(0, 10, later).is_empty());
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn each_root_has_its_item_count_and_time_of_the_last_change() {
    let me = Path::new(r"C:\Users\me");
    let fs = FakeFs::new();
    fs.insert_dir(
        me,
        vec![
            Entry::new("a.txt", EntryKind::File, 1, None, 0),
            Entry::new("b.txt", EntryKind::File, 1, None, 0),
        ],
    );
    fs.insert_dir(Path::new(r"D:\"), Vec::new());
    let options = IndexOptions {
        roots: vec![PathBuf::from(r"C:\"), PathBuf::from(r"D:\")],
        ..opts(None)
    };
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, options, || {});
    wait("index built", || ready(&svc));
    // Counted in the background: first without the numbers, then with them.
    wait("counted", || {
        svc.root_status().iter().all(|r| r.items.is_some())
    });
    let first = svc.root_status();
    assert_eq!(first[0].root, PathBuf::from(r"C:\"));
    assert_eq!(first[1].root, PathBuf::from(r"D:\"));
    let c_items = first[0].items.expect("counted");
    assert!(
        c_items >= 4,
        "C:\\ holds Users, me and two files: {c_items}"
    );
    assert!(first[1].items.expect("counted") <= 1, "D:\\ is empty");
    let built = first[0].changed_at.expect("an index was built");
    assert_eq!(first[1].changed_at, Some(built), "nothing changed since");

    // A change under C:\ moves its time (and only its time).
    fs.add_file(me, "c.txt", 1);
    fs.emit(
        Path::new(r"C:\"),
        &WatchEvent::Changed(vec![me.join("c.txt")]),
    );
    wait("C changed", || {
        svc.root_status()[0].changed_at.is_some_and(|at| at > built)
    });
    let after = svc.root_status();
    assert_eq!(after[1].changed_at, Some(built), "D:\\ didn't change");
    assert_eq!(
        after[0].items,
        Some(c_items),
        "counted for the index as built"
    );
}

}

mod journal {
//! Tests of following the change journal, across restarts and gaps.

use super::*;
use crate::index_service::journal::gap_wait;

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn journal_catches_up_on_changes_made_while_closed() {
    let (_, cache, _tmp) = temp_cache("catchup");
    let me = Path::new(r"C:\Users\me");
    let fs = FakeFs::new();
    fs.insert_dir(
        me,
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(7);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc));
        wait("journal caught up", || svc.status().live);
        assert_eq!(fs.watcher_count(Path::new(r"C:\")), 0, "journal, no watch");
    }
    // While Arke is closed: add one, delete one, move a folder in.
    fs.add_file(me, "new-report.md", 1);
    journal.push(me.join("new-report.md"), false);
    fs.remove(me, "report.docx");
    journal.push(me.join("report.docx"), false);
    fs.insert_dir(
        me.join("moved"),
        vec![Entry::new("inner-report.txt", EntryKind::File, 1, None, 0)],
    );
    journal.push(me.join("moved"), true);

    let calls = fs.read_dir_calls();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("offline changes replayed", || {
        let f = found(&svc, "report");
        f.iter().any(|p| p.ends_with("new-report.md"))
            && f.iter().any(|p| p.ends_with("inner-report.txt"))
            && !f.iter().any(|p| p.ends_with("report.docx"))
    });
    assert!(svc.status().live);
    assert_eq!(
        fs.read_dir_calls() - calls,
        1,
        "only the moved-in folder was listed, no rewalk"
    );

    // While running: the journal delivers live.
    fs.add_file(me, "live-report.txt", 1);
    journal.push(me.join("live-report.txt"), false);
    wait("live change", || found(&svc, "live-report").len() == 1);
    drop(svc);
}

#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn journal_gaps_trigger_a_rebuild() {
    let (_, cache, _tmp) = temp_cache("gap");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(1);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc));
    }
    // Journal recreated while closed (new ID): saved position doesn't connect, so rebuild.
    journal.recreate(2);
    fs.add_file(Path::new(r"C:\a"), "unlogged-report.txt", 1);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("found after rebuild", || found(&svc, "unlogged").len() == 1);
    wait("following new journal", || svc.status().live);

    // Journal cleared while running: rebuild too.
    let calls = journal.follow_calls();
    fs.add_file(Path::new(r"C:\a"), "second-report.txt", 1);
    journal.recreate(3);
    wait("second rebuild", || found(&svc, "second-report").len() == 1);
    wait("journal refollowed", || journal.follow_calls() > calls);
    drop(svc);
}

/// #343: the index service going away (stopped, updated) isn't a journal gap. Following
/// starts again from the last position, which still gets the changes made meanwhile, and
/// nothing is walked again.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_service_going_away_is_followed_again_not_rebuilt() {
    let (_, cache, _tmp) = temp_cache("refollow");
    let fs = FakeFs::new();
    let a = Path::new(r"C:\a");
    fs.insert_dir(
        a,
        vec![Entry::new("old-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(1);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("first build", || ready(&svc) && svc.status().live);
    let walked = fs.read_dir_calls();
    let calls = journal.follow_calls();
    let rebuilds = svc.rebuilds();

    journal.disconnect();
    // Changed while the service is away: still in the journal.
    fs.add_file(a, "meanwhile-report.txt", 1);
    journal.push(a.join("meanwhile-report.txt"), false);
    wait("followed again", || journal.follow_calls() > calls);
    wait("the change made meanwhile", || {
        found(&svc, "meanwhile-report").len() == 1
    });
    wait("live again", || svc.status().live);
    assert_eq!(fs.read_dir_calls(), walked, "nothing walked again");
    assert_eq!(svc.rebuilds(), rebuilds, "no rebuild");
    drop(svc);
}

/// What the index has under folder `dir`, as paths relative to it, sorted (none when it doesn't
/// have the folder).
fn under(svc: &IndexService, dir: &Path) -> Vec<String> {
    let mut rels = Vec::new();
    svc.items_under(dir, true, &AtomicBool::new(false), &mut |rel, _| {
        rels.push(rel.to_owned());
        std::ops::ControlFlow::Continue(())
    });
    rels.sort();
    rels
}

/// A folder far larger than a rebuild's limit renamed and moved elsewhere, as the index service
/// pairs it: what it holds is found at its new place and not the old, folder sizes follow, and
/// nothing is listed again or rebuilt. Then changes inside it land where it is now, also one made
/// just before it moved.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_renamed_folder_moves_without_listing_it() {
    let (_, cache, _tmp) = temp_cache("rename");
    let fs = FakeFs::new();
    let big = Path::new(r"C:\data\big");
    let count = 10 * BURST_MAX;
    fs.insert_many(big, count);
    fs.insert_dir(
        big.join("sub"),
        vec![Entry::new("deep-report.txt", EntryKind::File, 7, None, 0)],
    );
    fs.insert_dir(
        r"C:\other",
        vec![Entry::new("keep.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(3);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("first build", || ready(&svc) && svc.status().live);
    let listed = fs.read_dir_calls();
    let rebuilds = svc.rebuilds();

    // Changed inside it, then moved, in one read of the journal: the change is reported at the
    // old place.
    fs.add_file(&big.join("sub"), "late-report.txt", 3);
    let moved = Path::new(r"C:\other\moved");
    fs.rename_dir(big, moved);
    journal.push_batch(vec![
        crate::journal::Change::at(big.join(r"sub\late-report.txt"), false),
        crate::journal::Change::renamed(big, moved),
    ]);
    wait("found where it is now", || {
        found(&svc, "deep-report") == [r"C:\other\moved\sub\deep-report.txt"]
    });
    wait("the change before the move, where it is now", || {
        found(&svc, "late-report") == [r"C:\other\moved\sub\late-report.txt"]
    });
    assert_eq!(fs.read_dir_calls(), listed, "nothing listed again");
    assert_eq!(svc.rebuilds(), rebuilds, "no rebuild");
    assert_eq!(
        found(&svc, "file_000123"),
        [r"C:\other\moved\file_000123.txt"]
    );
    assert_eq!(
        found(&svc, r"moved\file_000123"),
        [r"C:\other\moved\file_000123.txt"],
        "by the folder it is in now"
    );
    assert!(
        found(&svc, r"big\file_000123").is_empty(),
        "not the old one"
    );

    // Sizes and the items under a folder go by where it is now.
    let cancel = AtomicBool::new(false);
    let sizes = svc
        .child_dir_sizes(Path::new(r"C:\other"), &cancel)
        .unwrap();
    let files = u64::try_from(count).unwrap();
    assert_eq!(
        sizes
            .iter()
            .map(|(name, size)| (name.as_str(), size.files, size.bytes))
            .collect::<Vec<_>>(),
        [("moved", files + 2, files * (files - 1) / 2 + 7 + 3)]
    );
    let data = svc.child_dir_sizes(Path::new(r"C:\data"), &cancel).unwrap();
    assert!(data.is_empty(), "nothing left where it was: {data:?}");
    assert_eq!(
        under(&svc, &moved.join("sub")),
        ["deep-report.txt", "late-report.txt"]
    );
    assert_eq!(under(&svc, big), Vec::<String>::new());

    // Changed again where it is now.
    fs.add_file(moved, "new-report.txt", 1);
    journal.push(moved.join("new-report.txt"), false);
    wait("a change inside it", || {
        found(&svc, "new-report") == [r"C:\other\moved\new-report.txt"]
    });
    assert_eq!(fs.read_dir_calls(), listed);
    drop(svc);
}

/// Moved into a folder the rules leave out, a folder is taken out with what it holds, without
/// listing it; moved out of one again, it is listed, it alone.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_moved_into_an_excluded_one_is_taken_out() {
    let (_, cache, _tmp) = temp_cache("rename-excluded");
    let fs = FakeFs::new();
    let big = Path::new(r"C:\data\big");
    fs.insert_many(big, 10);
    let vault = Path::new(r"C:\vault");
    fs.insert_dir(
        vault,
        vec![Entry::new("secret.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(4);
    let opts = IndexOptions {
        excluded: vec![vault.to_path_buf()],
        ..journal_opts(&cache, &journal)
    };
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, opts, || {});
    wait("first build", || ready(&svc) && svc.status().live);
    assert_eq!(found(&svc, "file_000003").len(), 1);
    let listed = fs.read_dir_calls();

    let hidden = vault.join("big");
    fs.rename_dir(big, &hidden);
    journal.push_rename(big, &hidden);
    wait("taken out", || found(&svc, "file_000003").is_empty());
    assert_eq!(fs.read_dir_calls(), listed, "nothing listed");

    let back = Path::new(r"C:\data\back");
    fs.rename_dir(&hidden, back);
    journal.push_rename(&hidden, back);
    wait("listed where it is now", || {
        found(&svc, "file_000003") == [r"C:\data\back\file_000003.txt"]
    });
    assert_eq!(fs.listings_of(back), 1, "the folder moved out, listed once");
    assert_eq!(fs.read_dir_calls(), listed + 1, "it alone");
    drop(svc);
}

/// A folder made since the build lives only in the delta: excluded then, what it holds is taken
/// out all the same, without a rebuild, and the folder itself is still found.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_made_since_the_build_is_left_out_when_excluded() {
    let (_, cache, _tmp) = temp_cache("exclude-new");
    let fs = FakeFs::new();
    fs.insert_many(Path::new(r"C:\data\old"), 3);
    let journal = FakeJournal::new(4);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("first build", || ready(&svc) && svc.status().live);
    let built = svc.rebuilds();

    let later = Path::new(r"C:\data\later");
    fs.insert_dir(
        later,
        vec![Entry::new("late-report.txt", EntryKind::File, 1, None, 0)],
    );
    journal.push_batch(vec![
        crate::journal::Change::at(later, false),
        crate::journal::Change::at(later.join("late-report.txt"), false),
    ]);
    wait("recorded", || found(&svc, "late-report").len() == 1);

    svc.set_excluded(vec![later.to_path_buf()]);
    wait("left out", || found(&svc, "late-report").is_empty());
    assert_eq!(
        found(&svc, "later"),
        [r"C:\data\later"],
        "the folder itself stays"
    );
    assert_eq!(svc.rebuilds(), built, "no rebuild");
    drop(svc);
}

/// A folder the index doesn't go into (hidden and system) inside a folder that moves: the folders
/// left out are known by where they are now, so a folder of that name made again where the old
/// one was has its changes kept.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_folder_left_out_moves_along_with_its_folder() {
    let (_, cache, _tmp) = temp_cache("rename-pruned");
    let fs = FakeFs::new();
    let big = Path::new(r"C:\data\big");
    fs.insert_dir(
        big,
        vec![
            Entry::new("sys", EntryKind::Dir, 0, None, 0x2 | 0x4),
            Entry::new("big-report.txt", EntryKind::File, 1, None, 0),
        ],
    );
    fs.insert_dir(
        big.join("sys"),
        vec![Entry::new("inner.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(5);
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("first build", || ready(&svc) && svc.status().live);
    let moved = Path::new(r"C:\data\moved");
    fs.rename_dir(big, moved);
    journal.push_rename(big, moved);
    wait("moved", || {
        found(&svc, "big-report") == [r"C:\data\moved\big-report.txt"]
    });
    // A plain folder where the one left out was.
    fs.insert_dir(
        big.join("sys"),
        vec![Entry::new("later-report.txt", EntryKind::File, 1, None, 0)],
    );
    journal.push_batch(vec![
        crate::journal::Change::at(big, false),
        crate::journal::Change::at(big.join("sys"), false),
        crate::journal::Change::at(big.join(r"sys\later-report.txt"), false),
    ]);
    wait("kept where the old one was", || {
        found(&svc, "later-report") == [r"C:\data\big\sys\later-report.txt"]
    });
    drop(svc);
}

/// A service slow to answer (one asked again in an older version) while the start resumes a
/// saved index and its log: an exclusion set meanwhile is brought in line once the start is
/// done, changes are followed, and the index doesn't stay "updating".
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_exclusion_set_while_the_start_waits_for_the_service_is_aligned() {
    let (_, cache, _tmp) = temp_cache("slow-service");
    let fs = FakeFs::new();
    let hot = Path::new(r"C:\data\hot");
    let keep = Path::new(r"C:\keep");
    fs.insert_dir(
        hot,
        vec![Entry::new("hot-report.txt", EntryKind::File, 1, None, 0)],
    );
    fs.insert_dir(
        keep,
        vec![Entry::new("keep-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(6);
    {
        let svc = IndexService::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            journal_opts(&cache, &journal),
            || {},
        );
        wait("first build", || ready(&svc) && svc.status().live);
        // A change, so there is a log of changes to resume with.
        fs.add_file(keep, "logged-report.txt", 1);
        journal.push(keep.join("logged-report.txt"), false);
        wait("the change", || found(&svc, "logged-report").len() == 1);
        svc.save_changes();
    }
    journal.hold_cursor();
    let asked = journal.cursor_calls();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("the start asks the service", || {
        journal.cursor_calls() > asked
    });
    assert!(svc.status().scanning.is_some(), "held while it waits");
    svc.set_excluded(vec![hot.to_path_buf()]);
    journal.release_cursor();
    wait("following", || svc.status().live);
    wait("the exclusion brought in line", || {
        found(&svc, "hot-report").is_empty()
    });
    wait("not updating", || svc.status().scanning.is_none());
    assert_eq!(found(&svc, "logged-report"), [r"C:\keep\logged-report.txt"]);
    assert_eq!(svc.rebuilds(), 0, "resumed, not rebuilt");
    fs.add_file(keep, "live-report.txt", 1);
    journal.push(keep.join("live-report.txt"), false);
    wait("a change now", || found(&svc, "live-report").len() == 1);
    drop(svc);
}

/// A drive that doesn't answer when its watch is opened (a network, cloud or virtual one): the
/// start goes on without the watch after a while instead of holding the index for good (shown as
/// updating), an exclusion is brought in line, and the watch is kept once the drive answers.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_drive_slow_to_watch_does_not_hold_the_start() {
    let (_, cache, _tmp) = temp_cache("slow-watch");
    let fs = FakeFs::new();
    let root = Path::new(r"X:\");
    fs.insert_dir(
        r"X:\hot",
        vec![Entry::new("hot-report.txt", EntryKind::File, 1, None, 0)],
    );
    fs.insert_dir(
        r"X:\keep",
        vec![Entry::new("keep-report.txt", EntryKind::File, 1, None, 0)],
    );
    let drive_opts = || IndexOptions {
        roots: vec![root.to_path_buf()],
        refresh_after: Duration::from_hours(1),
        ..opts(Some(cache.clone()))
    };
    {
        let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, drive_opts(), || {});
        wait("first build", || ready(&svc));
    }
    fs.hang_watch(root);
    let svc = IndexService::start(Arc::clone(&fs) as Arc<dyn Fs>, drive_opts(), || {});
    wait("started without the watch", || ready(&svc));
    assert_eq!(svc.rebuilds(), 0, "the saved index, not walked again");
    svc.set_excluded(vec![PathBuf::from(r"X:\hot")]);
    wait("brought in line", || found(&svc, "hot-report").is_empty());
    assert_eq!(found(&svc, "keep-report"), [r"X:\keep\keep-report.txt"]);
    fs.release(root);
    wait("watched once it answers", || fs.watcher_count(root) == 1);
    drop(svc);
}

/// A step that holds the index long is logged once, with the step: here the start waiting for a
/// journal position from a service that doesn't answer.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_start_held_long_says_where_it_waits() {
    let (_, cache, _tmp) = temp_cache("held-long");
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![Entry::new("a-report.txt", EntryKind::File, 1, None, 0)],
    );
    let journal = FakeJournal::new(8);
    journal.hold_cursor();
    let svc = IndexService::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        journal_opts(&cache, &journal),
        || {},
    );
    wait("held long and said so", || {
        let step = svc.shared.step.lock();
        step.warned && step.what == "start: asking the index service for journal positions"
    });
    journal.release_cursor();
    wait("built", || ready(&svc));
    drop(svc);
}

/// Journal gaps that keep coming back wait longer each time, up to a limit.
#[test]
fn repeated_journal_gaps_wait_longer() {
    assert_eq!(gap_wait(0), GAP_FIRST_DELAY);
    assert_eq!(gap_wait(1), GAP_BACKOFF);
    assert_eq!(gap_wait(2), GAP_BACKOFF * 2);
    assert_eq!(gap_wait(3), GAP_BACKOFF * 4);
    assert_eq!(gap_wait(50), GAP_BACKOFF_MAX);
}

}

mod left_out {
//! Tests of roots that can't be listed (#1499): the rest is indexed, and nothing rebuilds over and
//! over because of them.

use std::io;

use super::*;
use crate::fs::WatchEvent;
use crate::index::RootFailure;
use crate::index_service::left_out::retry_wait;

/// `C:\work\report.txt`, and `S:\logs\report-log.txt` on a second drive.
fn two_drives() -> Arc<FakeFs> {
    let fs = FakeFs::new();
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    fs.insert_dir(r"C:\work", vec![file("report.txt")]);
    fs.insert_dir(r"S:\logs", vec![file("report-log.txt")]);
    fs
}

fn start(fs: &Arc<FakeFs>, cache: Option<&Path>) -> IndexService {
    let options = IndexOptions {
        roots: vec![PathBuf::from(r"C:\"), PathBuf::from(r"S:\")],
        refresh_after: Duration::from_hours(1),
        ..opts(cache.map(Path::to_path_buf))
    };
    IndexService::start(Arc::clone(fs) as Arc<dyn Fs>, options, || {})
}

fn idle(svc: &IndexService) -> bool {
    !svc.shared.building.load(Ordering::Acquire)
}

/// A drive there is no permission to list: the other one is indexed and saved without it, the
/// next start takes that index as it is, and the drive is indexed once it can be read.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_drive_without_permission_is_left_out_and_the_rest_saved() {
    let (_, cache, _tmp) = temp_cache("denied");
    let s = Path::new(r"S:\");
    let fs = two_drives();
    fs.fail(s, io::ErrorKind::PermissionDenied);
    {
        let svc = start(&fs, Some(&cache));
        wait("built without it", || ready(&svc));
        assert_eq!(found(&svc, "report"), [r"C:\work\report.txt"]);
        assert_eq!(svc.shared.root_failure(1), Some(RootFailure::Denied));
        assert!(
            svc.shared.watch_alive.load(Ordering::Acquire),
            "the other one is watched as usual"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(svc.rebuilds(), 1, "not tried again by itself");
    }
    {
        let svc = start(&fs, Some(&cache));
        wait("loaded", || ready(&svc));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(svc.rebuilds(), 0, "no rebuild because of it");
        assert_eq!(found(&svc, "report"), [r"C:\work\report.txt"]);

        fs.stop_failing(s);
        svc.drives_changed();
        // Both drives, a folder in each and a file in each. (No search meanwhile: one could hold
        // on to the old file, which goes as the new index comes in.)
        wait("indexed now", || svc.status().count == Some(6));
        assert_eq!(found(&svc, "report-log"), [r"S:\logs\report-log.txt"]);
        assert_eq!(svc.last_rebuild(), Some(Rebuild::RootReadable));
        assert_eq!(fs.watcher_count(s), 1, "and watched");
    }
    let svc = start(&fs, Some(&cache));
    wait("loaded with both", || ready(&svc));
    assert_eq!(found(&svc, "report").len(), 2);
    assert_eq!(svc.rebuilds(), 0);
}

/// A drive left out of the saved index that can be read at the next start is indexed then.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_drive_left_out_is_indexed_at_the_next_start() {
    let (_, cache, _tmp) = temp_cache("denied-start");
    let s = Path::new(r"S:\");
    let fs = two_drives();
    fs.fail(s, io::ErrorKind::PermissionDenied);
    {
        let svc = start(&fs, Some(&cache));
        wait("built without it", || ready(&svc));
    }
    fs.stop_failing(s);
    let svc = start(&fs, Some(&cache));
    wait("indexed now", || found(&svc, "report-log").len() == 1);
    assert_eq!(svc.last_rebuild(), Some(Rebuild::RootReadable));
}

/// A drive that is away during a rebuild keeps what the index had of it, changes seen since that
/// walk included, also after a restart; once it is back it is indexed again by itself.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_drive_that_is_away_keeps_its_items() {
    let (_, cache, _tmp) = temp_cache("away");
    let (work, logs) = (Path::new(r"C:\work"), Path::new(r"S:\logs"));
    let s = Path::new(r"S:\");
    let fs = two_drives();
    {
        let svc = start(&fs, Some(&cache));
        wait("built", || ready(&svc));
        fs.add_file(logs, "second-log.txt", 1);
        fs.emit(s, &WatchEvent::Changed(vec![logs.join("second-log.txt")]));
        wait("change recorded", || found(&svc, "second-log").len() == 1);

        fs.fail(s, io::ErrorKind::NotConnected);
        fs.add_file(work, "new-report.txt", 1);
        svc.rebuild();
        wait("the other drive is rebuilt", || {
            ready(&svc) && found(&svc, "new-report").len() == 1
        });
        assert_eq!(svc.shared.root_failure(1), Some(RootFailure::Away));
        assert_eq!(found(&svc, "report-log"), [r"S:\logs\report-log.txt"]);
        assert_eq!(found(&svc, "second-log"), [r"S:\logs\second-log.txt"]);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(svc.rebuilds(), 2, "only looked at, not rebuilt");
        svc.save_changes();
    }
    let svc = start(&fs, Some(&cache));
    wait("loaded", || ready(&svc));
    assert_eq!(found(&svc, "report-log"), [r"S:\logs\report-log.txt"]);
    assert_eq!(found(&svc, "second-log"), [r"S:\logs\second-log.txt"]);
    assert_eq!(svc.rebuilds(), 0);

    fs.add_file(logs, "third-log.txt", 1);
    fs.stop_failing(s);
    wait("back", || found(&svc, "third-log").len() == 1);
    assert_eq!(svc.last_rebuild(), Some(Rebuild::RootReadable));
}

/// After a build that could list nothing, what asks for a rebuild by itself waits, longer after
/// each failure; one the user asks for doesn't.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn rebuilds_wait_after_one_that_failed() {
    let (c, s) = (Path::new(r"C:\"), Path::new(r"S:\"));
    let fs = two_drives();
    fs.fail(c, io::ErrorKind::NotConnected);
    fs.fail(s, io::ErrorKind::PermissionDenied);
    let svc = start(&fs, None);
    // The waits before: 50, 100, 200, 400 and 800 ms. The next one is 1.6 s.
    wait("failed a few times", || {
        svc.shared.left_out.lock().failures == 6 && idle(&svc)
    });
    let tried = svc.rebuilds();
    for i in 0..20 {
        let count = OVERLAY_MAX + i;
        svc.shared.request_build(Rebuild::OverlayFull(count));
        svc.shared.request_build(Rebuild::TooManyChanges(count));
        svc.shared.request_build(Rebuild::JournalGap);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(svc.rebuilds(), tried, "they wait");
    assert_eq!(svc.status().count, None, "no empty index in its place");
    svc.rebuild();
    wait("asked for", || svc.rebuilds() == tried + 1 && idle(&svc));

    fs.stop_failing(c);
    svc.drives_changed();
    wait("built", || ready(&svc));
    assert_eq!(found(&svc, "report"), [r"C:\work\report.txt"]);
}

#[test]
fn each_failure_doubles_the_wait_up_to_a_limit() {
    assert_eq!(retry_wait(1), ROOT_RETRY);
    assert_eq!(retry_wait(2), ROOT_RETRY * 2);
    assert_eq!(retry_wait(3), ROOT_RETRY * 4);
    assert_eq!(retry_wait(u32::MAX), ROOT_RETRY_MAX);
}

/// Only a missing permission leaves a drive out; anything else means it is away for now.
#[test]
fn only_access_denied_counts_as_denied() {
    let of = |kind: io::ErrorKind| RootFailure::of(&io::Error::from(kind));
    assert_eq!(of(io::ErrorKind::PermissionDenied), RootFailure::Denied);
    assert_eq!(of(io::ErrorKind::NotFound), RootFailure::Away);
    assert_eq!(of(io::ErrorKind::NotConnected), RootFailure::Away);
    #[cfg(windows)]
    {
        let code = |code: u32| RootFailure::of(&io::Error::from_raw_os_error(code.cast_signed()));
        // ERROR_ACCESS_DENIED, also as the HRESULT listings fail with.
        assert_eq!(code(5), RootFailure::Denied);
        assert_eq!(code(0x8007_0005), RootFailure::Denied);
        // ERROR_PATH_NOT_FOUND, ERROR_NOT_READY, ERROR_IO_DEVICE.
        assert_eq!(code(3), RootFailure::Away);
        assert_eq!(code(21), RootFailure::Away);
        assert_eq!(code(1117), RootFailure::Away);
    }
}

}

mod search {
//! Tests of queries: cancelling and narrowing.

use super::*;
use crate::index_query::NameMatch;
use crate::index_service::search::{can_narrow, can_store, refines};

/// A cancelled query returns nothing instead of partial results.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn cancelled_searches_return_nothing() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    let svc = IndexService::start(fs, opts(None), || {});
    wait("built", || ready(&svc));
    let run = |cancel: bool| {
        svc.search_until(
            "report",
            Clock::default(),
            NameMatch::Any,
            10,
            false,
            &AtomicBool::new(cancel),
        )
        .map(|hits| hits.len())
    };
    assert_eq!(run(false), Some(1));
    assert_eq!(run(true), None);
}

/// Narrowing while typing (#396): a similar search never searches within an exact one's
/// matches (that would miss names with the letters spread out), while an exact search can
/// search within a similar one's (it keeps every fuzzy match, exact names included).
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn similar_searches_dont_narrow_from_exact_ones() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\a",
        vec![
            Entry::new("report.txt", EntryKind::File, 1, None, 0),
            Entry::new("r_e_p_o_r_t.txt", EntryKind::File, 1, None, 0),
        ],
    );
    let svc = IndexService::start(fs, opts(None), || {});
    wait("built", || ready(&svc));
    let run = |input: &str, names: NameMatch| {
        let cancel = AtomicBool::new(false);
        let hits = svc.search_until(input, Clock::default(), names, 10, false, &cancel);
        let mut found: Vec<String> = hits
            .unwrap_or_default()
            .iter()
            .filter_map(|h| Some(h.path.file_name()?.to_string_lossy().into_owned()))
            .collect();
        found.sort();
        found
    };
    assert_eq!(run("repo", NameMatch::Exact), ["report.txt"]);
    assert_eq!(run("report", NameMatch::Similar), ["r_e_p_o_r_t.txt"]);
    assert_eq!(run("report.", NameMatch::Exact), ["report.txt"]);
    assert_eq!(run("report.t", NameMatch::Similar), ["r_e_p_o_r_t.txt"]);
}

#[test]
fn narrowing_only_follows_plain_extensions() {
    assert!(refines("car", "carg"));
    assert!(refines("car ", "car go"));
    assert!(!refines("carg", "car"));
    assert!(!refines("", "a"));
    assert!(!can_store("ca"), "too short");
    assert!(!can_store("cargo t"), "last term too short");
    assert!(can_store("cargo toml"));
    assert!(can_narrow("cargo t"), "can search within cargo results");
    assert!(!can_narrow("ext:rs"));
    assert!(!can_narrow(r"src\main"));
    assert!(!can_narrow("!test"));
}

}

mod set {
//! Tests of the index of a set of drives: a saved file per drive, added and removed drives, merges
//! of one drive, and an index of several drives saved before.

use super::*;
use crate::fs::WatchEvent;
use crate::index::IndexHit;
use crate::index_query::NameMatch;
use crate::index_service::set::{drive_file, newest_header};

/// Two drives, `C:\Users\me` with a report and `D:\data` with a sheet.
fn two_drives() -> Arc<FakeFs> {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\Users\me",
        vec![Entry::new("report.docx", EntryKind::File, 1, None, 0)],
    );
    fs.insert_dir(
        r"D:\data",
        vec![Entry::new("sheet.xlsx", EntryKind::File, 1, None, 0)],
    );
    fs
}

/// Options of a set over `roots`, saved at `cache`; a saved index stays fresh for the test.
fn set_opts(cache: &Path, roots: &[&str]) -> IndexOptions {
    IndexOptions {
        roots: roots.iter().map(PathBuf::from).collect(),
        refresh_after: Duration::from_hours(1),
        ..opts(Some(cache.to_path_buf()))
    }
}

fn found_in(set: &IndexSet, query: &str) -> Vec<String> {
    let mut out: Vec<String> = set
        .search(query, Clock::default(), 10, false)
        .iter()
        .map(|h| h.path.display().to_string())
        .collect();
    out.sort();
    out
}

/// Waits until both drives' items are found.
fn wait_both(set: &IndexSet) {
    wait("both drives", || {
        found_in(set, "report.docx").len() == 1 && found_in(set, "sheet.xlsx").len() == 1
    });
    wait("ready", || {
        let s = set.status();
        s.count.is_some() && s.scanning.is_none()
    });
}

/// When the newest index saved at `file` (or its alternate, which a merge writes while `file` is
/// mapped) was built.
fn built_at(file: &Path) -> std::time::SystemTime {
    newest_header(file).unwrap().1.built_at
}

/// Each drive is indexed and saved on its own, and searched as one.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn each_drive_has_its_own_file() {
    let (dir, cache, _tmp) = temp_cache("set-files");
    let fs = two_drives();
    let set = IndexSet::start(fs, set_opts(&cache, &[r"C:\", r"D:\"]), || {});
    wait_both(&set);
    for (root, name) in [(r"C:\", "index-drive-c.bin"), (r"D:\", "index-drive-d.bin")] {
        let file = drive_file(&cache, Path::new(root));
        assert_eq!(file, dir.join(name));
        assert_eq!(
            Index::read_header(&file).unwrap().roots,
            [PathBuf::from(root)]
        );
    }
    assert!(!cache.exists(), "no file of all drives");
    assert_eq!(set.rebuilds(), 2);
    assert_eq!(
        set.root_status()
            .iter()
            .map(|s| s.root.clone())
            .collect::<Vec<_>>(),
        [PathBuf::from(r"C:\"), PathBuf::from(r"D:\")]
    );
}

/// A drive added later is built alone: the other's index is loaded as it was saved. A drive gone
/// leaves the others as they were, and its file stays for when it comes back.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn adding_or_removing_a_drive_leaves_the_others() {
    let (_, cache, _tmp) = temp_cache("set-add");
    let fs = two_drives();
    let c = drive_file(&cache, Path::new(r"C:\"));
    let d = drive_file(&cache, Path::new(r"D:\"));
    {
        let set = IndexSet::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            set_opts(&cache, &[r"C:\"]),
            || {},
        );
        wait("C:", || found_in(&set, "report.docx").len() == 1);
        assert!(!d.exists());
    }
    let c_built = built_at(&c);
    {
        let set = IndexSet::start(
            Arc::clone(&fs) as Arc<dyn Fs>,
            set_opts(&cache, &[r"C:\", r"D:\"]),
            || {},
        );
        wait_both(&set);
        assert_eq!(set.rebuilds(), 1, "only D: built");
        assert_eq!(built_at(&c), c_built, "C: not written again");
        assert!(d.exists());
    }
    let d_built = built_at(&d);
    let set = IndexSet::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        set_opts(&cache, &[r"C:\"]),
        || {},
    );
    wait("C: alone", || found_in(&set, "report.docx").len() == 1);
    assert!(found_in(&set, "sheet.xlsx").is_empty());
    assert_eq!(set.rebuilds(), 0);
    assert_eq!(built_at(&c), c_built);
    assert_eq!(built_at(&d), d_built, "kept while the drive is away");
}

/// Changes on one drive merge into its file alone; the other drive's file isn't written.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_merge_rewrites_only_its_drive() {
    let (_, cache, _tmp) = temp_cache("set-merge");
    let fs = two_drives();
    let me = Path::new(r"C:\Users\me");
    let set = IndexSet::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        set_opts(&cache, &[r"C:\", r"D:\"]),
        || {},
    );
    wait_both(&set);
    let c = drive_file(&cache, Path::new(r"C:\"));
    let d = drive_file(&cache, Path::new(r"D:\"));
    let (c_built, d_built) = (built_at(&c), built_at(&d));
    for i in 0..=OVERLAY_MAX {
        let name = format!("note-{i}.txt");
        fs.add_file(me, &name, 1);
        fs.emit(
            Path::new(r"C:\"),
            &WatchEvent::Changed(vec![me.join(&name)]),
        );
        wait("change recorded", || {
            set.merges() > 0 || found_in(&set, &name).len() == 1
        });
    }
    wait("merged", || set.merges() == 1);
    wait("C: written", || built_at(&c) > c_built);
    assert_eq!(built_at(&d), d_built, "D: not written");
    assert_eq!(set.rebuilds(), 2, "the first builds only");
    // A fuzzy query: `note-13.txt` has the letters of `note-3.txt` in order too.
    assert!(found_in(&set, "note-3.txt").contains(&r"C:\Users\me\note-3.txt".to_owned()));
    assert_eq!(found_in(&set, "sheet.xlsx"), [r"D:\data\sheet.xlsx"]);
}

/// Saves an index of both drives as one file, as before 0.14.1.
fn saved_together(fs: &Arc<FakeFs>, cache: &Path) {
    let svc = IndexService::start(
        Arc::clone(fs) as Arc<dyn Fs>,
        set_opts(cache, &[r"C:\", r"D:\"]),
        || {},
    );
    wait("saved together", || {
        ready(&svc) && found(&svc, "sheet").len() == 1
    });
}

/// An index of several drives saved before is used as it is, without a rebuild; its next merge
/// writes a file per drive, and the drives go on from those.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_index_saved_together_is_used_then_split_at_a_merge() {
    let (_, cache, _tmp) = temp_cache("set-upgrade");
    let fs = two_drives();
    saved_together(&fs, &cache);
    let together = built_at(&cache);
    let me = Path::new(r"C:\Users\me");
    let set = IndexSet::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        set_opts(&cache, &[r"C:\", r"D:\"]),
        || {},
    );
    wait_both(&set);
    assert_eq!(set.rebuilds(), 0, "used as it is");
    let c = drive_file(&cache, Path::new(r"C:\"));
    let d = drive_file(&cache, Path::new(r"D:\"));
    assert!(!c.exists() && !d.exists());
    for i in 0..=OVERLAY_MAX {
        let name = format!("note-{i}.txt");
        fs.add_file(me, &name, 1);
        fs.emit(
            Path::new(r"C:\"),
            &WatchEvent::Changed(vec![me.join(&name)]),
        );
        wait("change recorded", || {
            c.exists() || found_in(&set, &name).len() == 1
        });
    }
    wait("split", || c.exists() && d.exists());
    assert!(built_at(&c) > together && built_at(&d) > together);
    // Each drive's own index now, its own items only.
    let c_index = Index::open(&c).unwrap();
    assert_eq!(c_index.roots(), [PathBuf::from(r"C:\")]);
    let d_index = Index::open(&d).unwrap();
    assert_eq!(d_index.roots(), [PathBuf::from(r"D:\")]);
    assert_eq!(d_index.len(), 3, r"D:\, data, sheet.xlsx");
    drop((c_index, d_index));
    wait_both(&set);
    // A fuzzy query: `note-13.txt` has the letters of `note-3.txt` in order too.
    wait("notes", || {
        found_in(&set, "note-3.txt").contains(&r"C:\Users\me\note-3.txt".to_owned())
    });
    assert_eq!(set.rebuilds(), 0, "split, not walked");
    drop(set);
    // The next start takes the drives' files and lets the one of both go.
    let set = IndexSet::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        set_opts(&cache, &[r"C:\", r"D:\"]),
        || {},
    );
    wait_both(&set);
    assert_eq!(set.rebuilds(), 0);
    assert!(!cache.exists(), "the file of both drives is gone");
}

/// An index of several drives saved before, one of which is gone at a start: split into a file
/// per drive at once, without walking either.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn an_index_saved_together_is_split_when_a_drive_goes() {
    let (_, cache, _tmp) = temp_cache("set-gone");
    let fs = two_drives();
    saved_together(&fs, &cache);
    let walked = fs.read_dir_calls();
    let set = IndexSet::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        set_opts(&cache, &[r"C:\"]),
        || {},
    );
    wait("C:", || found_in(&set, "report.docx").len() == 1);
    assert!(found_in(&set, "sheet.xlsx").is_empty());
    assert_eq!(set.rebuilds(), 0, "split, not walked");
    assert_eq!(fs.read_dir_calls(), walked);
    assert!(!cache.exists());
    let d = drive_file(&cache, Path::new(r"D:\"));
    assert_eq!(
        Index::open(&d).unwrap().len(),
        3,
        "kept for when D: is back"
    );
}

/// The drives are searched at once, and the best hits of all come back as one list: the same
/// as each drive's best put together, best first, at most `limit`.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn the_drives_are_searched_at_once_best_first() {
    let (_, cache, _tmp) = temp_cache("set-search");
    let fs = FakeFs::new();
    let file = |name: &str| Entry::new(name, EntryKind::File, 1, None, 0);
    fs.insert_dir(
        r"C:\Users\me",
        vec![file("report.docx"), file("old-report-draft.docx")],
    );
    fs.insert_dir(
        r"D:\data",
        vec![file("report.txt"), file("quarterly-report-final.pdf")],
    );
    let set = IndexSet::start(fs, set_opts(&cache, &[r"C:\", r"D:\"]), || {});
    wait("both drives", || found_in(&set, "report").len() == 4);
    let cancel = AtomicBool::new(false);
    for limit in [1, 2, 3, 10] {
        let together = set
            .search_until(
                "report",
                Clock::default(),
                NameMatch::Any,
                limit,
                false,
                &cancel,
            )
            .unwrap();
        let mut each: Vec<IndexHit> = set
            .parts()
            .iter()
            .flat_map(|part| {
                part.search_until(
                    "report",
                    Clock::default(),
                    NameMatch::Any,
                    limit,
                    false,
                    &cancel,
                )
                .unwrap()
            })
            .collect();
        each.sort_by_key(|hit| std::cmp::Reverse(hit.score()));
        each.truncate(limit);
        assert_eq!(together, each, "limit {limit}");
        assert!(
            together.windows(2).all(|w| w[0].score() >= w[1].score()),
            "best first"
        );
    }
}

/// Whether two drives' first builds run at once: each drive's folder hangs, and a build that
/// reached its own while the other's hangs ran beside it.
fn built_at_once(drives: Vec<RootDrive>) -> bool {
    let (_, cache, _tmp) = temp_cache("set-turns");
    let fs = two_drives();
    let (c, d) = (Path::new(r"C:\Users\me"), Path::new(r"D:\data"));
    fs.hang(c);
    fs.hang(d);
    let set = IndexSet::start(
        Arc::clone(&fs) as Arc<dyn Fs>,
        IndexOptions {
            drives,
            ..set_opts(&cache, &[r"C:\", r"D:\"])
        },
        || {},
    );
    let listed = || fs.listings_of(c) + fs.listings_of(d);
    wait("a build reached its folder", || listed() >= 1);
    // Time for the other to get there too, unless it waits for its turn.
    std::thread::sleep(Duration::from_millis(200));
    let at_once = listed() >= 2;
    fs.release_all();
    wait_both(&set);
    at_once
}

/// Drives on different disks build at once; the partitions of one hard disk take turns; drives
/// without a seek penalty build at once, as one build of all of them went.
#[test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn drives_build_at_once_unless_they_share_a_hard_disk() {
    let seeking = |disk: &str| RootDrive::Seeking(disk.to_owned());
    assert!(built_at_once(vec![seeking("disk0"), seeking("disk1")]));
    assert!(built_at_once(vec![
        RootDrive::Parallel,
        RootDrive::Parallel
    ]));
    assert!(!built_at_once(vec![seeking("disk0"), seeking("disk0")]));
}

}


/// Records past which a test's (small) index is due for a merge ([`merge_policy::records_due`]).
const OVERLAY_MAX: usize = merge_policy::MERGE_FLOOR;
/// Records at once past which a test's index is rebuilt instead ([`merge_policy::burst_limit`]).
const BURST_MAX: usize = 2 * merge_policy::MERGE_FLOOR;

fn wait(what: &str, ok: impl Fn() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(5), "timeout: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn opts(cache: Option<PathBuf>) -> IndexOptions {
    IndexOptions {
        roots: vec![PathBuf::from(r"C:\")],
        drives: Vec::new(),
        cache,
        threads: 2,
        thread_init: Arc::new(|| {}),
        refresh_after: Duration::ZERO,
        journal: None,
        can_build: Arc::new(|| true),
        skip_build_dirs: false,
        passive: false,
        excluded: Vec::new(),
        defaults: crate::index::DefaultExclusions::default(),
        max_items: None,
        incremental: false,
        private_bytes: || None,
    }
}

fn found(svc: &IndexService, query: &str) -> Vec<String> {
    svc.search(query, Clock::default(), 10, false)
        .iter()
        .map(|h| h.path.display().to_string())
        .collect()
}

fn ready(svc: &IndexService) -> bool {
    let s = svc.status();
    s.count.is_some() && s.scanning.is_none()
}

fn share_opts(cache: Option<PathBuf>) -> IndexOptions {
    IndexOptions {
        roots: vec![PathBuf::from(r"\\nas\s")],
        incremental: true,
        refresh_after: Duration::from_hours(1),
        ..opts(cache)
    }
}

fn share_fs() -> Arc<FakeFs> {
    let fs = FakeFs::new();
    let then = Some(std::time::UNIX_EPOCH + Duration::from_secs(1_000));
    fs.insert_dir(
        r"\\nas\s",
        vec![Entry::new("docs", EntryKind::Dir, 0, then, 0)],
    );
    fs.insert_dir(
        r"\\nas\s\docs",
        vec![Entry::new("plan.txt", EntryKind::File, 1, None, 0)],
    );
    fs
}

fn journal_opts(cache: &Path, journal: &Arc<FakeJournal>) -> IndexOptions {
    let mut o = opts(Some(cache.to_path_buf()));
    // With a journal the saved index's age doesn't matter.
    o.refresh_after = Duration::ZERO;
    o.journal = Some(Arc::clone(journal) as Arc<dyn Journal>);
    o
}

/// A folder of its own and the index file in it; the folder goes when the last is dropped.
fn temp_cache(tag: &str) -> (PathBuf, PathBuf, tempfile::TempDir) {
    let tmp = tempfile::Builder::new()
        .prefix(&format!("arke-journal-{tag}-"))
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let cache = dir.join("index.bin");
    (dir, cache, tmp)
}
