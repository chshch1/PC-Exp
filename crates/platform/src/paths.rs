//! Where Arke keeps its files: the one place that reads the variables naming the user's folders
//! for programs, and adds Arke's own folder to them.
//!
//! - **Roaming**: what the user would want on another PC: settings, saved workspaces, the shelf,
//!   folder views, search history, trusted host keys. `%APPDATA%\Arke` on Windows,
//!   `$XDG_CONFIG_HOME/arke` (`~/.config/arke`) elsewhere.
//! - **Local**: what belongs to this PC: the log, recycle bin usage records.
//!   `%LOCALAPPDATA%\Arke` on Windows, `$XDG_STATE_HOME/arke` (`~/.local/state/arke`) elsewhere.
//! - **Cache**: what Arke rebuilds: the search index, thumbnails, menu pictures, downloaded
//!   updates. The local folder on Windows, `$XDG_CACHE_HOME/arke` (`~/.cache/arke`) elsewhere.
//! - **Temp** (`%TEMP%\Arke`, `$TMPDIR/arke`): downloads from remote places.
//!
//! The variables are read on every call, never cached, so a process started with them pointing at
//! a temp profile (the live checks and the crash log test do this) keeps all of its files there.
//! Every function gives `None` when the variable isn't set (elsewhere than on Windows: when
//! neither it nor `$HOME` is, as the XDG spec falls back to `$HOME`), and does no file system
//! access after the first call (see below), so it is safe to call from any thread. Callers that
//! must stay out of the real profile in tests (`cfg!(test)`) check that themselves.
//!
//! **Portable mode** (#345): when a file named `portable` or a folder named `data` sits next to
//! Arke's executable, every file above (the roaming, local and cache ones) goes in that `data`
//! folder instead, side by side, and the variables are not looked at. That is found once per
//! process (a look at two names in the executable's folder, on the first call), since it doesn't
//! move while it runs. [`portable_dir`] says whether it is on; what else portable mode turns off
//! is the app's to decide.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The folder name under each root.
#[cfg(windows)]
pub const APP_DIR: &str = "Arke";
/// The folder name under each root.
#[cfg(not(windows))]
pub const APP_DIR: &str = "arke";

/// The roaming root itself (`%APPDATA%`, `$XDG_CONFIG_HOME`), for what lives outside Arke's
/// folder, like the Start menu shortcuts.
pub fn roaming_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        xdg_root("XDG_CONFIG_HOME", ".config")
    }
}

/// The local root itself (`%LOCALAPPDATA%`, `$XDG_STATE_HOME`), for what lives outside Arke's
/// folder, like other programs' install folders.
pub(crate) fn local_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        xdg_root("XDG_STATE_HOME", ".local/state")
    }
}

/// The cache root itself: the local root on Windows, `$XDG_CACHE_HOME` elsewhere.
fn cache_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        local_root()
    }
    #[cfg(not(windows))]
    {
        xdg_root("XDG_CACHE_HOME", ".cache")
    }
}

/// An XDG base directory: `$var`, or `fallback` in the home folder when it isn't set.
#[cfg(not(windows))]
fn xdg_root(var: &str, fallback: &str) -> Option<PathBuf> {
    xdg_root_of(std::env::var_os(var), std::env::var_os("HOME"), fallback)
}

/// [`xdg_root`] from the values read. A relative `value` counts as unset, as the spec says.
#[cfg(not(windows))]
fn xdg_root_of(
    value: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    fallback: &str,
) -> Option<PathBuf> {
    value
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            home.filter(|home| !home.is_empty())
                .map(|home| PathBuf::from(home).join(fallback))
        })
}

/// The user's home folder: `%USERPROFILE%` on Windows, `$HOME` elsewhere. The root of the system
/// drive (or of the file system) when the variable isn't set.
pub fn home() -> PathBuf {
    #[cfg(windows)]
    let (var, root) = ("USERPROFILE", "C:\\");
    #[cfg(not(windows))]
    let (var, root) = ("HOME", "/");
    std::env::var_os(var).map_or_else(|| PathBuf::from(root), PathBuf::from)
}

/// The folder next to `arke.exe` that holds everything in portable mode.
pub const PORTABLE_DATA_DIR: &str = "data";

/// Names of the marker file that turns portable mode on without a `data` folder (the second for
/// a file Explorer shows without its extension).
const PORTABLE_MARKERS: [&str; 2] = ["portable", "portable.txt"];

/// The `data` folder next to `arke.exe` when this copy is portable, `None` otherwise. Found on
/// the first call.
pub fn portable_dir() -> Option<&'static Path> {
    static PORTABLE: OnceLock<Option<PathBuf>> = OnceLock::new();
    PORTABLE
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            detect_portable(exe.parent()?)
        })
        .as_deref()
}

/// Whether this copy of Arke keeps its files next to its exe.
pub fn is_portable() -> bool {
    portable_dir().is_some()
}

/// `exe_dir\data` when `exe_dir` has a `data` folder or a `portable` marker file.
pub fn detect_portable(exe_dir: &Path) -> Option<PathBuf> {
    let data = exe_dir.join(PORTABLE_DATA_DIR);
    let marked = data.is_dir() || PORTABLE_MARKERS.iter().any(|m| exe_dir.join(m).is_file());
    marked.then_some(data)
}

/// Arke's roaming folder, or the portable `data` folder.
pub(crate) fn roaming_dir() -> Option<PathBuf> {
    roaming_dir_in(portable_dir())
}

/// Arke's local folder, or the portable `data` folder.
pub fn local_dir() -> Option<PathBuf> {
    local_dir_in(portable_dir())
}

/// Every folder Arke keeps its own files in (roaming, local, cache; one `data` folder when
/// portable), each once: what Arke writes there while it runs is left out of the search index.
pub fn own_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in [roaming_dir(), local_dir(), cache_dir()]
        .into_iter()
        .flatten()
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Arke's cache folder, or the portable `data` folder.
fn cache_dir() -> Option<PathBuf> {
    match portable_dir() {
        Some(data) => Some(data.to_path_buf()),
        None => cache_root().map(|root| root.join(APP_DIR)),
    }
}

fn roaming_dir_in(portable: Option<&Path>) -> Option<PathBuf> {
    match portable {
        Some(data) => Some(data.to_path_buf()),
        None => roaming_root().map(|root| root.join(APP_DIR)),
    }
}

fn local_dir_in(portable: Option<&Path>) -> Option<PathBuf> {
    match portable {
        Some(data) => Some(data.to_path_buf()),
        None => local_root().map(|root| root.join(APP_DIR)),
    }
}

/// `<name>` in the roaming folder: a file next to the settings.
pub fn roaming_file(name: &str) -> Option<PathBuf> {
    roaming_dir().map(|dir| dir.join(name))
}

/// `<name>` beside `settings.json`: `folder_views.json`, `workspaces.json`, `shelf.json`,
/// `search_history.json` and `known_hosts` follow the settings into whichever folder holds them
/// (this fork's is the exe's own), so one folder holds everything a copy of Arke keeps, and
/// `settings-location.txt` (or `ARKE_SETTINGS_FILE`) moves all of it at once.
pub fn beside_settings(name: &str) -> Option<PathBuf> {
    let file = settings_file()?;
    Some(file.parent()?.join(name))
}

/// `<name>` in the local folder.
pub(crate) fn local_file(name: &str) -> Option<PathBuf> {
    local_dir().map(|dir| dir.join(name))
}

/// `<name>` in the cache folder.
fn cache_file(name: &str) -> Option<PathBuf> {
    cache_dir().map(|dir| dir.join(name))
}

/// The variable that names where `settings.json` goes: a folder, or a file ending in `.json`. For
/// a copy of the program that keeps its settings somewhere of its own.
pub const SETTINGS_FILE_ENV: &str = "ARKE_SETTINGS_FILE";

/// The file beside the exe that names where `settings.json` goes: one line, a folder (or a `.json`
/// file); relative to the exe's folder when it is not absolute. Read once per process, so a copy
/// that keeps its settings elsewhere says so where it can never be moved: next to itself.
pub const SETTINGS_POINTER: &str = "settings-location.txt";

/// `settings.json`: the path `ARKE_SETTINGS_FILE` or [`SETTINGS_POINTER`] names; else the portable
/// `data` folder; else beside the exe when that folder takes writes (this fork's default: the
/// settings travel with the program, no profile folder needed); else the roaming folder. Found on
/// the first call, and that try-and-remove probe is the only file Arke makes here.
pub fn settings_file() -> Option<PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND.get_or_init(settings_file_now).clone()
}

fn settings_file_now() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    if let (Some(named), Some(dir)) = (named_settings_path(), exe_dir.as_deref()) {
        return Some(resolve_settings_path(named, dir));
    }
    if let Some(data) = portable_dir() {
        return Some(data.join("settings.json"));
    }
    // Tests keep to the roaming folder: a test binary's folder is not someone's copy of Arke.
    if !cfg!(test) {
        if let Some(dir) = exe_dir.filter(|dir| takes_files(dir)) {
            return Some(dir.join("settings.json"));
        }
    }
    roaming_file("settings.json")
}

/// What `ARKE_SETTINGS_FILE` or [`SETTINGS_POINTER`] beside the exe names, as written: a folder or
/// a `.json` file. Blank lines and `#` comments are skipped in the file.
fn named_settings_path() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os(SETTINGS_FILE_ENV) {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let text = std::fs::read_to_string(exe.parent()?.join(SETTINGS_POINTER)).ok()?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    Some(PathBuf::from(line.trim_matches('"')))
}

/// The settings file `named` stands for: the file itself when it ends in `.json`, else
/// `settings.json` inside that folder. A relative folder counts from the exe's folder.
fn resolve_settings_path(named: PathBuf, exe_dir: &Path) -> PathBuf {
    let path = if named.is_absolute() {
        named
    } else {
        exe_dir.join(named)
    };
    let is_file = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    if is_file {
        path
    } else {
        path.join("settings.json")
    }
}

/// Whether `dir` takes a file: a probe of Arke's own is made there and removed at once. Its own
/// folder being a read-only place (Program Files) is why the roaming folder is still the fallback.
fn takes_files(dir: &Path) -> bool {
    let probe = dir.join(format!(".arke-write-test-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// `known_hosts` in the roaming folder: the SFTP host keys the user trusted.
pub fn known_hosts_file() -> Option<PathBuf> {
    beside_settings("known_hosts")
}

/// `arke.log` in the local folder.
pub fn log_file() -> Option<PathBuf> {
    local_file("arke.log")
}

/// `index.bin` in the cache folder: the search index kept between runs.
pub fn index_cache_file() -> Option<PathBuf> {
    cache_file("index.bin")
}

/// `menu-icons.bin` in the cache folder: the pinned menu commands' pictures.
pub fn menu_icons_file() -> Option<PathBuf> {
    cache_file("menu-icons.bin")
}

/// `menu-learned.json` in the cache folder: what the menu hosts learned of this PC's menus.
pub fn menu_learned_file() -> Option<PathBuf> {
    cache_file("menu-learned.json")
}

/// `menu-rows.json` in the cache folder: what other programs' items in the context menu were last.
pub fn menu_rows_file() -> Option<PathBuf> {
    cache_file("menu-rows.json")
}

/// `menu-warm` in the cache folder: the empty files a menu host warms up with, there only while it
/// does.
pub fn menu_warm_dir() -> Option<PathBuf> {
    cache_file("menu-warm")
}

/// `thumbs` in the cache folder: the thumbnail disk cache.
pub fn thumbs_dir() -> Option<PathBuf> {
    cache_file("thumbs")
}

/// `updates` in the cache folder: downloaded updates.
pub fn updates_dir() -> Option<PathBuf> {
    cache_file("updates")
}

/// `bin-usage` in the local folder: the recycle bin usage records.
#[cfg_attr(
    all(not(windows), not(test)),
    expect(dead_code, reason = "the usage records are Windows' Recycle Bin's")
)]
pub(crate) fn bin_usage_dir() -> Option<PathBuf> {
    local_file("bin-usage")
}

/// `remote` in Arke's temp folder: where remote files are downloaded to. Always has a value (the
/// temp folder falls back to the Windows folder, or to `/tmp`).
pub fn remote_cache_dir() -> PathBuf {
    std::env::temp_dir().join(APP_DIR).join("remote")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files sit under the right root, with the names other code and the uninstaller know.
    /// Nothing is written, and the assertions hold for any value of the variables, so no test
    /// changes the process's environment.
    #[test]
    fn files_sit_under_their_roots() {
        if let Some(dir) = roaming_dir() {
            assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some(APP_DIR));
            assert_eq!(settings_file(), Some(dir.join("settings.json")));
            assert_eq!(known_hosts_file(), Some(dir.join("known_hosts")));
            assert_eq!(roaming_file("shelf.json"), Some(dir.join("shelf.json")));
        } else {
            assert_eq!(settings_file(), None);
        }
        if let Some(dir) = local_dir() {
            assert_eq!(log_file(), Some(dir.join("arke.log")));
            assert_eq!(bin_usage_dir(), Some(dir.join("bin-usage")));
        } else {
            assert_eq!(log_file(), None);
        }
        if let Some(dir) = cache_dir() {
            assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some(APP_DIR));
            assert_eq!(index_cache_file(), Some(dir.join("index.bin")));
            assert_eq!(menu_icons_file(), Some(dir.join("menu-icons.bin")));
            assert_eq!(menu_learned_file(), Some(dir.join("menu-learned.json")));
            assert_eq!(menu_rows_file(), Some(dir.join("menu-rows.json")));
            assert_eq!(menu_warm_dir(), Some(dir.join("menu-warm")));
            assert_eq!(thumbs_dir(), Some(dir.join("thumbs")));
            assert_eq!(updates_dir(), Some(dir.join("updates")));
        } else {
            assert_eq!(index_cache_file(), None);
        }
        // Windows keeps the cache with the local files.
        if cfg!(windows) {
            assert_eq!(cache_dir(), local_dir());
        }
    }

    /// A named place is a folder to put `settings.json` in, or a `.json` file itself; a relative
    /// folder counts from the exe's folder.
    #[test]
    fn a_named_settings_place_is_a_folder_or_a_json_file() {
        let exe = Path::new(r"D:\tool");
        assert_eq!(
            resolve_settings_path(PathBuf::from(r"D:\conf"), exe),
            PathBuf::from(r"D:\conf").join("settings.json")
        );
        assert_eq!(
            resolve_settings_path(PathBuf::from("data"), exe),
            exe.join("data").join("settings.json")
        );
        assert_eq!(
            resolve_settings_path(PathBuf::from(r"D:\conf\mine.json"), exe),
            PathBuf::from(r"D:\conf\mine.json")
        );
    }

    /// Portable mode is a `data` folder or a marker file next to the exe; nothing is created.
    #[test]
    fn portable_is_a_data_folder_or_a_marker_next_to_the_exe() {
        let exe_dir = tempfile::tempdir().unwrap();
        let dir = exe_dir.path();
        assert_eq!(detect_portable(dir), None, "a plain folder");
        // A marker file turns it on without the folder, which is not made here.
        std::fs::write(dir.join("portable"), "").unwrap();
        assert_eq!(detect_portable(dir), Some(dir.join("data")));
        assert!(!dir.join("data").exists());
        std::fs::remove_file(dir.join("portable")).unwrap();
        std::fs::write(dir.join("portable.txt"), "").unwrap();
        assert_eq!(detect_portable(dir), Some(dir.join("data")));
        std::fs::remove_file(dir.join("portable.txt")).unwrap();
        // So does the folder; a file named like it does not.
        std::fs::create_dir(dir.join("data")).unwrap();
        assert_eq!(detect_portable(dir), Some(dir.join("data")));
        // A folder named like the marker is not the marker file.
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join("portable")).unwrap();
        assert_eq!(detect_portable(other.path()), None);
    }

    /// Both roots become the one `data` folder, whatever the variables say.
    #[test]
    fn portable_replaces_both_roots() {
        let data = Path::new(r"D:\tool\data");
        assert_eq!(roaming_dir_in(Some(data)), Some(data.to_path_buf()));
        assert_eq!(local_dir_in(Some(data)), Some(data.to_path_buf()));
        assert_eq!(
            roaming_dir_in(None),
            roaming_root().map(|r| r.join(APP_DIR))
        );
        assert_eq!(local_dir_in(None), local_root().map(|r| r.join(APP_DIR)));
    }

    #[test]
    fn remote_downloads_go_to_the_temp_folder() {
        assert!(remote_cache_dir().ends_with(Path::new(APP_DIR).join("remote")));
    }

    /// An XDG variable wins when it is an absolute path; otherwise the folder is in the home
    /// folder, and without one there is none.
    #[cfg(not(windows))]
    #[test]
    fn xdg_roots_fall_back_to_the_home_folder() {
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            xdg_root_of(os("/srv/conf"), os("/home/me"), ".config"),
            Some(PathBuf::from("/srv/conf"))
        );
        assert_eq!(
            xdg_root_of(None, os("/home/me"), ".config"),
            Some(PathBuf::from("/home/me/.config"))
        );
        assert_eq!(
            xdg_root_of(os("conf"), os("/home/me"), ".local/state"),
            Some(PathBuf::from("/home/me/.local/state")),
            "a relative value is ignored"
        );
        assert_eq!(xdg_root_of(None, os(""), ".cache"), None);
        assert_eq!(xdg_root_of(None, None, ".cache"), None);
    }
}
