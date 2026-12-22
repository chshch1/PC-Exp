//! "More options": reads the Windows context menu, including third-party shell extensions,
//! so Arke can draw it itself.
//!
//! Runs only inside the menu host (`arke.exe --shell-host`, see `shell_host.rs`), because
//! reading the menu loads extensions that must stay out of Arke's process. The menu is built
//! with `IContextMenu::QueryContextMenu` but never shown; each item's text, icon, submenu and
//! state is read and sent back. A chosen item is run with `InvokeCommand` on the same
//! `IContextMenu`.
//!
//! Everything runs on one long-lived STA thread that keeps pumping messages: some extensions
//! continue via messages after `InvokeCommand` returns (e.g. Send to > Compressed folder) and
//! break if the thread exits.
//!
//! A submenu still empty once asked to fill itself is sent empty with a number ([`Lazy`]) and
//! filled when the user opens it ([`fill_submenu`]), the way File Explorer's menu asks for it on
//! opening; the read doesn't wait for it.
//!
//! Only one menu (`Session`) is kept at a time; it is released on the next query, after
//! invoking, or when the menu closes without a choice.
//!
//! A single extension's menu ([`query_handler`], see `windows/menu_parts.rs`) gets a thread of its
//! own, with the same loop, so several load at once. It keeps that thread until it is released
//! (the thread then ends) or invoked (the thread stays, for extensions that go on through
//! messages or call back into it from threads of their own, until the process exits, #1877).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WAIT_FAILED, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, HBITMAP};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSIDFromString, CoCreateInstance, IDataObject,
};
use windows::Win32::System::Ole::{
    IObjectWithSite, OleFlushClipboard, OleInitialize, OleUninitialize,
};
use windows::Win32::System::Registry::{HKEY, HKEY_CLASSES_ROOT, KEY_READ, RegOpenKeyExW};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_EXPLORE, CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO,
    CMINVOKECOMMANDINFOEX, GCS_VERBW, IContextMenu, IContextMenu2, IContextMenu3, ILFindLastID,
    ILFree, IShellExtInit, IShellFolder, SHBindToParent, SHGetDesktopFolder, SHParseDisplayName,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetMenuItemCount, GetMenuItemInfoW, HMENU, IsMenu, MENUITEMINFOW, MFS_CHECKED, MFS_DEFAULT,
    MFS_DISABLED, MFT_BITMAP, MFT_SEPARATOR, MIIM_BITMAP, MIIM_CHECKMARKS, MIIM_FTYPE, MIIM_ID,
    MIIM_STATE, MIIM_STRING, MIIM_SUBMENU, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
    PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW, SW_SHOWNORMAL, TranslateMessage,
    WINDOW_EX_STYLE, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WNDCLASSW,
    WS_POPUP,
};
use windows::core::{Interface, Owned, PCSTR, PCWSTR, PSTR, PWSTR, w};

use crate::error::PlatformError;
use crate::menu_handler::{HandlerKind, MenuHandler};
use crate::types::Access;
use crate::types::WindowRef;
use crate::types::{ShellMenu, ShellMenuEntry, tidy_separators};
use arke_core::wide;

/// Registry and packaged-app commands read on their own (#278).
mod one {
//! A pinned Windows command read on its own when it isn't an extension (#278): a command in the
//! registry (`<class>\shell\<verb>`) or a packaged app's command (an `IExplorerCommand`, from
//! `desktop5:ItemType` in its manifest: Windows Terminal, VS Code, Zed, Notepad...).
//!
//! Each becomes a one-item menu in this thread's session and runs like any other item:
//! - a registry command through `ShellExecuteEx` with its class key, so Windows runs that verb
//!   alone (its command line, or its `DelegateExecute` object) without loading any extension;
//!   %V and %W come out as the folder, as from File Explorer's menu;
//! - a packaged command (or a registry one with an `ExplorerCommandHandler`) through
//!   `IExplorerCommand`: created by its class id alone, it gives its title, icon and state, and
//!   `Invoke` runs it. One with commands of its own (NanaZip's "Extract here", ...) becomes its
//!   submenu, each command in it run the same way, so a pinned one shows as quickly (#283). Their
//!   own submenus follow, as deep and as long as the classic menu is read (#1691).
//!
//! Measured: a registry command 9 to 20 ms, a packaged one 2 to 140 ms, against 0.25 to 1.8 s
//! for the whole Windows menu, which waits for its slowest extension.
//!
//! "Send to" is listed here too, from its folder, instead of through Windows' own Send To
//! extension (#278). That extension fills its submenu in the background a few items at a time,
//! with no sign when it is done, taking 0.5 to 1.6 s: read too early it gave only its first
//! items, and pinned ones went missing. Its folder holds every target (shortcuts, and Windows'
//! own "Compressed folder", "Desktop", "Documents" files), listed in a few ms; a target runs the
//! way File Explorer runs it, the selection dropped on that item's drop target. Removable drives
//! follow, as in File Explorer.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{E_NOTIMPL, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CLSIDFromString, CoCreateInstance, CoTaskMemFree,
};
use windows::Win32::System::Ole::IObjectWithSite;
use windows::Win32::System::Registry::{HKEY, HKEY_CLASSES_ROOT, KEY_READ, RegOpenKeyExW};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMINVOKECOMMANDINFO, ECF_HASSUBCOMMANDS, ECF_ISSEPARATOR, ECS_CHECKED, ECS_DISABLED,
    ECS_HIDDEN, IContextMenu, IContextMenu_Impl, IExplorerCommand, IShellItemArray,
    SEE_MASK_CLASSKEY, SEE_MASK_NOASYNC, SHCreateShellItemArrayFromIDLists, SHDefExtractIconW,
    SHELLEXECUTEINFOW, SHLoadIndirectString, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetIconInfo, GetSystemMetrics, HICON, HMENU, ICONINFO, SM_CXSMICON, SW_SHOWNORMAL,
};
use windows::core::{HRESULT, Interface, Owned, PCWSTR, PSTR, PWSTR};

use super::{Pidls, clean_label, fill_single, menu_directory, parse_pidls, read_label};
use crate::error::PlatformError;
use crate::menu_handler::{HandlerKind, MenuHandler};
use crate::types::{ShellMenu, ShellMenuEntry};
use arke_core::wide;
use windows::Win32::Foundation::{E_FAIL, POINTL};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAGS_AND_ATTRIBUTES, GetDriveTypeW, GetLogicalDrives,
};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::WindowsProgramming::{DRIVE_REMOTE, DRIVE_REMOVABLE};
use windows::Win32::UI::Shell::Common::STRRET;
use windows::Win32::UI::Shell::{
    BHID_DataObject, CMF_NORMAL, FOLDERID_SendTo, IEnumIDList, IShellFolder, KF_FLAG_DEFAULT,
    SHCONTF_FOLDERS, SHCONTF_NONFOLDERS, SHFILEINFOW, SHGDN_FORPARSING, SHGDN_NORMAL, SHGDNF,
    SHGFI_DISPLAYNAME, SHGFI_ICON, SHGFI_SMALLICON, SHGetDesktopFolder, SHGetFileInfoW,
    SHGetKnownFolderPath, StrCmpLogicalW, StrRetToStrW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, GetMenuStringW, MF_BYPOSITION};

/// Reads `handler` (a registry or packaged command) for `paths` as a menu of its own: one item,
/// or none when it doesn't show for them. Runs on the part's own thread.
pub(super) fn build(
    paths: &[PathBuf],
    background: bool,
    handler: &MenuHandler,
    window: HWND,
) -> Result<ShellMenu, PlatformError> {
    let Some(first) = paths.first() else {
        return Ok(ShellMenu::default());
    };
    let directory = menu_directory(paths, background);
    // A registry verb runs through ShellExecuteEx and needs no PIDLs, which on a dead mapped
    // drive can take long to parse.
    let (pidls, (menu, entries)) = match handler.kind {
        HandlerKind::Verb { .. } if handler.clsid.is_empty() => {
            (Pidls(Vec::new()), verb(first, background, handler))
        }
        HandlerKind::Verb { .. } | HandlerKind::Command => {
            let pidls = parse_pidls(paths)?;
            let built = command(&pidls, first, background, handler)?;
            (pidls, built)
        }
        HandlerKind::Extension => return Err(PlatformError::Unsupported),
    };
    fill_single(menu, window, pidls, directory, entries)
}

/// A registry command: its label (`MUIVerb`, else the key's value, else the verb) and `Icon`.
fn verb(
    target: &Path,
    background: bool,
    handler: &MenuHandler,
) -> (IContextMenu, Vec<ShellMenuEntry>) {
    let at = format!(r"{}\shell\{}", handler.key, handler.name);
    let read = |name: &str| {
        crate::windows::read_reg_string(HKEY_CLASSES_ROOT, &at, name)
            .filter(|s| !s.trim().is_empty())
    };
    let label = verb_label(&at).unwrap_or_else(|| handler.name.clone());
    let icon = read("Icon").and_then(|spec| icon_of(&spec));
    let folder = if background {
        target.to_path_buf()
    } else {
        target
            .parent()
            .map_or_else(|| target.to_path_buf(), Path::to_path_buf)
    };
    let menu: IContextMenu = Single(
        vec![Action::Verb {
            class: handler.key.clone(),
            verb: handler.name.clone(),
            file: target.to_path_buf(),
            folder,
        }],
        None,
    )
    .into();
    let entry = item(1, &handler.name, &label, true, false, icon);
    // In a cascading menu: under that menu's label, as in the whole Windows menu, so the pinned
    // command's key (`Tools › Command`) is found (#278).
    let entry = match handler.parent.as_deref() {
        Some(parent) => {
            let (label, access) = read_label(
                &verb_label(parent)
                    .unwrap_or_else(|| parent.rsplit('\\').next().unwrap_or(parent).to_string()),
            );
            ShellMenuEntry::Submenu {
                label,
                access,
                enabled: true,
                icon: None,
                children: vec![entry],
                lazy: None,
            }
        }
        None => entry,
    };
    (menu, vec![entry])
}

/// A registry verb's label (at registry path `at`): its `MUIVerb`, else the key's value.
fn verb_label(at: &str) -> Option<String> {
    let read = |name: &str| {
        crate::windows::read_reg_string(HKEY_CLASSES_ROOT, at, name)
            .filter(|s| !s.trim().is_empty())
    };
    read("MUIVerb").or_else(|| read("")).map(|s| indirect(&s))
}

/// An `IExplorerCommand` (a packaged app's command, or a registry command's
/// `ExplorerCommandHandler`), created by its class id alone.
fn command(
    pidls: &Pidls,
    target: &Path,
    background: bool,
    handler: &MenuHandler,
) -> Result<(IContextMenu, Vec<ShellMenuEntry>), PlatformError> {
    let text = wide(&handler.clsid);
    // SAFETY: NUL-terminated.
    let clsid = unsafe { CLSIDFromString(PCWSTR(text.as_ptr())) }?;
    // SAFETY: plain COM creation on this STA thread. Packaged classes are found by COM itself.
    let command: IExplorerCommand = unsafe {
        CoCreateInstance(
            &raw const clsid,
            None,
            CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER,
        )
    }?;
    let ids: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|p| p.cast_const()).collect();
    // SAFETY: the PIDLs are valid absolute ones, owned by `pidls` for the call.
    let items: IShellItemArray = unsafe { SHCreateShellItemArrayFromIDLists(&ids) }?;
    // The command holding the view site; the menu clears it when it is dropped, so the two
    // never keep each other alive.
    let mut sited: Option<IObjectWithSite> = None;
    if background {
        // Commands for a folder's empty space may look at the view (Windows Terminal does when
        // it gets no item), as from File Explorer's menu.
        if let (Some(site), Ok(with_site)) = (
            crate::windows::viewsite::background_site(target),
            command.cast::<IObjectWithSite>(),
        ) {
            // SAFETY: plain COM call on this STA thread.
            if unsafe { with_site.SetSite(&site) }.is_ok() {
                sited = Some(with_site);
            }
        }
    }
    let verb = match handler.kind {
        HandlerKind::Command => &handler.clsid,
        _ => &handler.name,
    };
    let mut actions = Vec::new();
    let entries = shown(&command, &items, verb, &mut actions)
        .into_iter()
        .collect();
    let menu: IContextMenu = Single(actions, sited).into();
    Ok((menu, entries))
}

/// A command's flags (whether it has commands of its own, or is a separator) and its state for
/// `items`. The state is asked first: a command may only read what it holds then, and say of
/// itself that it holds nothing before, so its submenu came out as one plain row (#1691).
fn flags_and_state(command: &IExplorerCommand, items: &IShellItemArray) -> (u32, u32) {
    // SAFETY: plain COM call on this STA thread.
    let state = unsafe { command.GetState(items, true) }.unwrap_or(0);
    // SAFETY: as above.
    let flags = unsafe { command.GetFlags() }.unwrap_or(0);
    (flags, state)
}

/// How much of a command's submenus is read: the classic menu's limits, so a command listing
/// more, or deeper, than any menu shows is cut as that menu is (#1691).
struct Reach {
    /// The level being read: 0 for the top command's row.
    depth: usize,
    /// Rows still allowed, over the whole command.
    left: usize,
}

/// `command`'s row, its action added to `actions` (the row's id is its place there plus one);
/// `None` when it is hidden for these items or has no title. One with commands of its own is
/// their submenu, and theirs in turn, as far as the classic menu reads ([`Reach`]).
fn shown(
    command: &IExplorerCommand,
    items: &IShellItemArray,
    verb: &str,
    actions: &mut Vec<Action>,
) -> Option<ShellMenuEntry> {
    let (flags, state) = flags_and_state(command, items);
    let mut reach = Reach {
        depth: 0,
        left: super::MAX_ITEMS,
    };
    shown_in(command, items, verb, actions, flags, state, &mut reach)
}

/// [`shown`] for a command `reach` levels down.
fn shown_in(
    command: &IExplorerCommand,
    items: &IShellItemArray,
    verb: &str,
    actions: &mut Vec<Action>,
    flags: u32,
    state: u32,
    reach: &mut Reach,
) -> Option<ShellMenuEntry> {
    let has = |bits: u32, flag: i32| bits & flag.cast_unsigned() != 0;
    if has(state, ECS_HIDDEN.0) {
        return None;
    }
    // SAFETY: plain COM calls; the strings are ours to free.
    let title = unsafe { command.GetTitle(items) }.map_or_default(take);
    if title.trim().is_empty() {
        return None;
    }
    // SAFETY: as above.
    let icon = unsafe { command.GetIcon(items) }
        .map(take)
        .ok()
        .and_then(|spec| icon_of(&spec));
    let enabled = !has(state, ECS_DISABLED.0);
    if has(flags, ECF_HASSUBCOMMANDS.0) {
        // Past the classic menu's depth: left out, as it leaves out its submenus there.
        if reach.depth + 1 >= super::MAX_DEPTH {
            return None;
        }
        let children = sub_commands(command, items, actions, reach);
        let (label, access) = read_label(&title);
        return (!children.is_empty()).then_some(ShellMenuEntry::Submenu {
            label,
            access,
            enabled,
            icon,
            children,
            lazy: None,
        });
    }
    actions.push(Action::Command {
        command: command.clone(),
        items: items.clone(),
    });
    let id = u32::try_from(actions.len()).unwrap_or(u32::MAX);
    Some(item(
        id,
        verb,
        &title,
        enabled,
        has(state, ECS_CHECKED.0),
        icon,
    ))
}

/// Most rows read from one command's own commands.
const MAX_SUB_COMMANDS: usize = 200;

/// The rows of a command's own commands (`EnumSubCommands`), separators included, one level
/// down in `reach`.
fn sub_commands(
    command: &IExplorerCommand,
    items: &IShellItemArray,
    actions: &mut Vec<Action>,
    reach: &mut Reach,
) -> Vec<ShellMenuEntry> {
    // Holds the submenu's place, so the rows below are never taken for the top command.
    actions.push(Action::None);
    reach.depth += 1;
    let rows = read_sub_commands(command, items, actions, reach);
    reach.depth -= 1;
    crate::types::tidy_separators(rows)
}

fn read_sub_commands(
    command: &IExplorerCommand,
    items: &IShellItemArray,
    actions: &mut Vec<Action>,
    reach: &mut Reach,
) -> Vec<ShellMenuEntry> {
    let mut rows = Vec::new();
    // SAFETY: plain COM call on this STA thread.
    let Ok(list) = (unsafe { command.EnumSubCommands() }) else {
        return rows;
    };
    // A command listing more than this is misbehaving; the whole menu still shows it.
    for _ in 0..MAX_SUB_COMMANDS {
        if reach.left == 0 {
            break;
        }
        let mut next = [None];
        let mut fetched = 0u32;
        // SAFETY: one slot to fill and a count, both ours.
        let got = unsafe { list.Next(&mut next, Some(&raw mut fetched)) };
        if got.is_err() || fetched == 0 {
            break;
        }
        let Some(sub) = next[0].take() else { break };
        let (flags, state) = flags_and_state(&sub, items);
        if flags & ECF_ISSEPARATOR.0.cast_unsigned() != 0 {
            rows.push(ShellMenuEntry::Separator);
            continue;
        }
        // SAFETY: as above; the canonical name is a GUID, the row's verb.
        let verb = unsafe { sub.GetCanonicalName() }.map_or_default(|g| format!("{{{g:?}}}"));
        if let Some(row) = shown_in(&sub, items, &verb, actions, flags, state, reach) {
            reach.left = reach.left.saturating_sub(1);
            rows.push(row);
        }
    }
    rows
}

fn item(
    id: u32,
    verb: &str,
    label: &str,
    enabled: bool,
    checked: bool,
    icon: Option<arke_core::thumbs::Thumbnail>,
) -> ShellMenuEntry {
    let (label, access) = read_label(label);
    ShellMenuEntry::Item {
        id,
        // A packaged command's own commands may have no canonical name.
        verb: (!verb.is_empty()).then(|| verb.to_string()),
        label,
        access,
        enabled,
        checked,
        default: false,
        icon,
    }
}

/// A string from a COM call, freed.
fn take(text: PWSTR) -> String {
    // Some commands answer S_OK with no string (no icon, no title).
    if text.0.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated string allocated with CoTaskMemAlloc, not freed yet.
    let s = unsafe { text.to_string() }.unwrap_or_default();
    // SAFETY: as above; freed once, here.
    unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
    s
}

/// `@file.dll,-123` resource strings resolved (read from the file as data); others as they are.
fn indirect(text: &str) -> String {
    if !text.starts_with('@') {
        return text.to_string();
    }
    let source = wide(text);
    let mut out = vec![0u16; 512];
    // SAFETY: source is NUL-terminated; the output buffer is ours.
    match unsafe { SHLoadIndirectString(PCWSTR(source.as_ptr()), &mut out, None) } {
        Ok(()) => {
            let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
            String::from_utf16_lossy(&out[..len])
        }
        Err(_) => text.to_string(),
    }
}

/// `path,index` (a negative index is a resource id), `"path"`, `%Var%` expanded; the small icon.
fn icon_of(spec: &str) -> Option<arke_core::thumbs::Thumbnail> {
    let (path, index) = split_icon_spec(spec)?;
    let path = expand_env(&path);
    let text = wide(&path);
    // SAFETY: plain metric query.
    let side = u32::try_from(unsafe { GetSystemMetrics(SM_CXSMICON) })
        .unwrap_or(16)
        .max(16);
    let mut icon = HICON::default();
    // SAFETY: text is NUL-terminated; icon is a valid out pointer, destroyed below.
    unsafe {
        SHDefExtractIconW(
            PCWSTR(text.as_ptr()),
            index,
            0,
            Some(&raw mut icon),
            None,
            side,
        )
    }
    .ok()
    .ok()?;
    icon_pixels_of(icon)
}

/// `icon`'s pixels; the icon is destroyed.
fn icon_pixels_of(icon: HICON) -> Option<arke_core::thumbs::Thumbnail> {
    // SAFETY: the caller hands the icon over; Owned destroys it once, after its bitmaps.
    let icon = unsafe { Owned::new(icon) };
    let mut parts = ICONINFO::default();
    // SAFETY: icon is valid; parts is a valid out pointer.
    unsafe { GetIconInfo(*icon, &raw mut parts) }.ok()?;
    // SAFETY: GetIconInfo made this bitmap for us; Owned deletes it once.
    let color = unsafe { Owned::new(parts.hbmColor) };
    // SAFETY: as above.
    let mask = unsafe { Owned::new(parts.hbmMask) };
    crate::windows::icons::icon_pixels(*color, *mask)
}

/// `C:\app.exe,-101` → (`C:\app.exe`, -101); `"C:\a b.ico"` → (`C:\a b.ico`, 0).
fn split_icon_spec(spec: &str) -> Option<(String, i32)> {
    let spec = spec.trim();
    let (path, index) = match spec.rsplit_once(',') {
        Some((path, index)) if index.trim().parse::<i32>().is_ok() => {
            (path, index.trim().parse().ok()?)
        }
        _ => (spec, 0),
    };
    let path = path.trim().trim_matches('"').trim();
    (!path.is_empty()).then(|| (path.to_string(), index))
}

/// `%SystemRoot%\x` with the variables filled in (unknown ones kept).
fn expand_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let name = &after[..end];
        match std::env::var(name) {
            Ok(value) if !name.is_empty() => out.push_str(&value),
            _ => {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

enum Action {
    Verb {
        /// Class key under `HKEY_CLASSES_ROOT` holding the verb.
        class: String,
        verb: String,
        /// The item, or the folder for its empty space.
        file: PathBuf,
        /// %W: the folder.
        folder: PathBuf,
    },
    Command {
        command: IExplorerCommand,
        items: IShellItemArray,
    },
    /// A "Send to" target: the items dropped on it.
    Drop {
        target: PathBuf,
        items: IShellItemArray,
    },
    /// No row: a submenu's own place, so ids and places stay in step.
    None,
}

/// Runs a registry verb from `class` alone: Windows reads that class's verb and runs it (its
/// command line or its `DelegateExecute` object), no menu extension involved.
fn run_verb(
    class: &str,
    verb: &str,
    file: &Path,
    folder: &Path,
    owner: HWND,
) -> windows::core::Result<()> {
    let class = wide(class);
    let mut key = HKEY::default();
    // SAFETY: class is NUL-terminated; the key is closed by the Owned below.
    unsafe {
        RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            PCWSTR(class.as_ptr()),
            None,
            KEY_READ,
            &raw mut key,
        )
    }
    .ok()?;
    // SAFETY: RegOpenKeyExW just opened this key for us; Owned closes it once, after the call.
    let key = unsafe { Owned::new(key) };
    let (verb, file, folder) = (wide(verb), wide(file.as_os_str()), wide(folder.as_os_str()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(size_of::<SHELLEXECUTEINFOW>()).unwrap_or_default(),
        // NOASYNC: the menu thread may end right after.
        fMask: SEE_MASK_CLASSKEY | SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: PCWSTR(folder.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        hkeyClass: *key,
        ..Default::default()
    };
    // SAFETY: every string outlives the call; the key is open.
    unsafe { ShellExecuteExW(&raw mut info) }
}

/// The "Send to" label once read: it only changes with the display language, which takes a new
/// session (so a new menu host).
static SEND_TO_LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The targets as last listed, with their icons: kept while the folder is unchanged (adding,
/// removing or renaming a target changes its time), so a menu doesn't read them again.
type Targets = Vec<(String, PathBuf, Option<arke_core::thumbs::Thumbnail>)>;
static SEND_TO_TARGETS: parking_lot::Mutex<Option<(PathBuf, std::time::SystemTime, Targets)>> =
    parking_lot::Mutex::new(None);

/// The "Send to" label read before, without creating Windows' Send To extension.
pub(super) fn cached_send_to_label() -> Option<String> {
    SEND_TO_LABEL.get().cloned()
}

/// The "Send to" submenu's label as Windows shows it: its extension, initialized for the items
/// (`menu`), adds the submenu but fills it only when it opens. Read once.
pub(super) fn send_to_label(menu: &IContextMenu) -> Option<String> {
    if let Some(label) = SEND_TO_LABEL.get() {
        return Some(label.clone());
    }
    let label = read_send_to_label(menu)?;
    Some(SEND_TO_LABEL.get_or_init(|| label).clone())
}

fn read_send_to_label(menu: &IContextMenu) -> Option<String> {
    // SAFETY: a popup menu of our own, destroyed by the Owned below.
    let hmenu = unsafe { CreatePopupMenu() }.ok()?;
    // SAFETY: CreatePopupMenu just made it for us; Owned destroys it, with what was added, once.
    let hmenu = unsafe { Owned::new(hmenu) };
    // SAFETY: a valid menu of our own; the extension adds its submenu to it.
    let added = unsafe { menu.QueryContextMenu(*hmenu, 0, 1, 0x7FFF, CMF_NORMAL) }.is_ok();
    let mut text = [0u16; 260];
    let len = if added {
        // SAFETY: as above; text is writable for its length.
        unsafe { GetMenuStringW(*hmenu, 0, Some(&mut text), MF_BYPOSITION) }
    } else {
        0
    };
    drop(hmenu);
    let len = usize::try_from(len).unwrap_or(0).min(text.len());
    let label = clean_label(&String::from_utf16_lossy(&text[..len]));
    (!label.is_empty()).then_some(label)
}

/// "Send to" for `paths` as a menu of its own: the submenu `label` with every target.
pub(super) fn send_to(
    paths: &[PathBuf],
    label: String,
    window: HWND,
) -> Result<ShellMenu, PlatformError> {
    let pidls = parse_pidls(paths)?;
    let ids: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|p| p.cast_const()).collect();
    // SAFETY: the PIDLs are valid absolute ones, owned by `pidls` for the call.
    let items: IShellItemArray = unsafe { SHCreateShellItemArrayFromIDLists(&ids) }?;
    let mut actions = Vec::new();
    let mut children = Vec::new();
    let drives = removable_drives().into_iter().map(|(name, root)| {
        let icon = file_icon(&root);
        (name, root, icon)
    });
    for (name, target, icon) in cached_targets().into_iter().chain(drives) {
        actions.push(Action::Drop {
            target,
            items: items.clone(),
        });
        let id = u32::try_from(actions.len()).unwrap_or(u32::MAX);
        children.push(item(id, "", &name, true, false, icon));
    }
    let entries = if children.is_empty() {
        Vec::new()
    } else {
        vec![ShellMenuEntry::Submenu {
            label,
            access: None,
            enabled: true,
            icon: None,
            children,
            lazy: None,
        }]
    };
    let menu: IContextMenu = Single(actions, None).into();
    fill_single(menu, window, pidls, menu_directory(paths, false), entries)
}

/// The targets in the SendTo folder with their icons, from the cache while the folder is
/// unchanged.
fn cached_targets() -> Targets {
    let Some(folder) = send_to_folder() else {
        return Vec::new();
    };
    let changed = std::fs::metadata(&folder).and_then(|m| m.modified()).ok();
    if let Some(changed) = changed
        && let Some((at, time, targets)) = SEND_TO_TARGETS.lock().as_ref()
        && *at == folder
        && *time == changed
    {
        return targets.clone();
    }
    let targets: Targets = send_to_targets(&folder)
        .into_iter()
        .map(|(name, path)| {
            let icon = file_icon(&path);
            (name, path, icon)
        })
        .collect();
    if let Some(changed) = changed {
        *SEND_TO_TARGETS.lock() = Some((folder, changed, targets.clone()));
    }
    targets
}

/// The user's SendTo folder.
fn send_to_folder() -> Option<PathBuf> {
    // SAFETY: the returned string is freed by `take`.
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_SendTo, KF_FLAG_DEFAULT, None) }.ok()?;
    Some(PathBuf::from(take(path)))
}

/// The targets in `folder` as File Explorer names them (no ".lnk", the localized names of
/// Windows' own) and orders them; hidden files (desktop.ini) left out.
fn send_to_targets(folder: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(pidls) = parse_pidls(&[folder.to_path_buf()]) else {
        return out;
    };
    // SAFETY: plain COM call on this STA thread.
    let Ok(desktop) = (unsafe { SHGetDesktopFolder() }) else {
        return out;
    };
    // SAFETY: as above; pidls.0[0] is a valid absolute PIDL.
    let Ok(shell_folder) = (unsafe { desktop.BindToObject::<_, IShellFolder>(pidls.0[0], None) })
    else {
        return out;
    };
    let mut list: Option<IEnumIDList> = None;
    let flags = (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0).cast_unsigned();
    // SAFETY: as above; list is a valid out pointer.
    if unsafe { shell_folder.EnumObjects(HWND::default(), flags, &raw mut list) }.is_err() {
        return out;
    }
    let Some(list) = list else {
        return out;
    };
    loop {
        let mut child = [std::ptr::null_mut::<ITEMIDLIST>()];
        let mut got = 0u32;
        // SAFETY: one slot to fill and a count, both ours; the child PIDL is freed below.
        if unsafe { list.Next(&mut child, Some(&raw mut got)) }.is_err() || got == 0 {
            break;
        }
        // SAFETY: child[0] is a valid child PIDL of shell_folder, not freed yet.
        let name = unsafe { display_name(&shell_folder, child[0], SHGDN_NORMAL) };
        // SAFETY: as above.
        let path = unsafe { display_name(&shell_folder, child[0], SHGDN_FORPARSING) };
        // SAFETY: allocated by the shell with the COM task allocator; freed once, here.
        unsafe { CoTaskMemFree(Some(child[0].cast_const().cast())) };
        if let (Some(name), Some(path)) = (name, path) {
            out.push((name, PathBuf::from(path)));
        }
    }
    // In the display language's order, as File Explorer sorts them (by strokes on zh-TW).
    out.sort_by(|(a, _), (b, _)| {
        let (a, b) = (wide(a), wide(b));
        // SAFETY: both NUL-terminated.
        unsafe { StrCmpLogicalW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }.cmp(&0)
    });
    out
}

/// A child's name in `folder` (`how`: as shown, or its full path).
///
/// # Safety
/// `child` is a valid child PIDL of `folder`.
unsafe fn display_name(
    folder: &IShellFolder,
    child: *mut ITEMIDLIST,
    how: SHGDNF,
) -> Option<String> {
    let mut name = STRRET::default();
    // SAFETY: per the contract, child is a valid child PIDL of folder; name is a valid out
    // pointer.
    unsafe { folder.GetDisplayNameOf(child, how, &raw mut name) }.ok()?;
    let mut text = PWSTR::null();
    // SAFETY: as above; StrRetToStrW frees the STRRET's own string, and `take` the copy.
    unsafe { StrRetToStrW(&raw mut name, Some(child.cast_const()), &raw mut text) }.ok()?;
    let text = take(text);
    (!text.is_empty()).then_some(text)
}

/// Removable and mapped network drives, as File Explorer adds them to "Send to" (not when policy
/// turns that off).
fn removable_drives() -> Vec<(String, PathBuf)> {
    let policy = |root| {
        crate::windows::read_reg_dword(
            root,
            r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer",
            "NoDrivesInSendToMenu",
        )
        .is_some_and(|v| v != 0)
    };
    if policy(HKEY_CURRENT_USER) || policy(HKEY_LOCAL_MACHINE) {
        return Vec::new();
    }
    // SAFETY: plain query.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|bit| mask & (1 << bit) != 0)
        .filter_map(|bit| {
            let root = PathBuf::from(format!("{}:\\", char::from(b'A' + bit)));
            let text = wide(root.as_os_str());
            // SAFETY: NUL-terminated.
            let kind = unsafe { GetDriveTypeW(PCWSTR(text.as_ptr())) };
            if kind != DRIVE_REMOVABLE && kind != DRIVE_REMOTE {
                return None;
            }
            let mut info = SHFILEINFOW::default();
            // SAFETY: info is sized for the call; asks for the display name only.
            let ok = unsafe {
                SHGetFileInfoW(
                    PCWSTR(text.as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    Some(&raw mut info),
                    size_of::<SHFILEINFOW>() as u32,
                    SHGFI_DISPLAYNAME,
                )
            } != 0;
            let len = info.szDisplayName.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&info.szDisplayName[..len]);
            (ok && !name.is_empty()).then_some((name, root))
        })
        .collect()
}

/// A target's small icon, as the shell draws it.
fn file_icon(path: &Path) -> Option<arke_core::thumbs::Thumbnail> {
    let text = wide(path.as_os_str());
    let mut info = SHFILEINFOW::default();
    // SAFETY: info is sized for the call; the icon it returns is destroyed by icon_pixels_of.
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(text.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON,
        )
    } != 0;
    (ok && !info.hIcon.is_invalid())
        .then(|| icon_pixels_of(info.hIcon))
        .flatten()
}

/// Runs a "Send to" target: `items` dropped on `target`'s drop target, as File Explorer's Send
/// To does. Never a move, which isn't offered: a folder on the items' own drive or share would
/// choose it. A program's shortcut gets the files as arguments, the "Compressed folder" target
/// zips them. Many targets take the drop and go on in the background, reading the items from a
/// thread of their own through this one: the menu host lingers after a command, and this thread
/// keeps answering until it exits (`menu::Lifetime`, #1877).
fn drop_on(target: &Path, items: &IShellItemArray, owner: HWND) -> windows::core::Result<()> {
    // SAFETY: plain COM call on this STA thread.
    let data: IDataObject = unsafe { items.BindToHandler(None, &BHID_DataObject) }?;
    let name = target.display();
    let target = crate::windows::shell_drop::drop_target_of(target, owner)
        .inspect_err(|e| log::info!("send to {name}: no drop target: {e}"))?;
    let keys = MODIFIERKEYS_FLAGS(MK_LBUTTON.0);
    let mut effect = DROPEFFECT_COPY | DROPEFFECT_LINK;
    // SAFETY: plain COM call; effect is a valid in/out pointer.
    unsafe { target.DragEnter(&data, keys, POINTL::default(), &raw mut effect) }
        .inspect_err(|e| log::info!("send to {name}: the drop was turned down: {e}"))?;
    if effect == DROPEFFECT_NONE {
        log::info!("send to {name}: the drop target takes no copy or link");
        // Ignored: the target refused the drop, which is what is reported either way.
        // SAFETY: plain COM call, ending the DragEnter above.
        let _ = unsafe { target.DragLeave() };
        return Err(E_FAIL.into());
    }
    let offered = effect;
    let mut effect = if effect.0 & DROPEFFECT_COPY.0 == 0 {
        effect
    } else {
        DROPEFFECT_COPY
    };
    // SAFETY: plain COM call; effect is a valid in/out pointer.
    let dropped = unsafe { target.Drop(&data, keys, POINTL::default(), &raw mut effect) };
    // What the target did with it, for a target that seemed to do nothing (#1877): many take
    // the drop and go on in the background, reading the items through this thread.
    match &dropped {
        Ok(()) => log::info!(
            "send to {name}: taken (offered {:#x}, dropped as {:#x})",
            offered.0,
            effect.0
        ),
        Err(e) => log::info!(
            "send to {name}: the drop failed (offered {:#x}): {e}",
            offered.0
        ),
    }
    dropped
}

/// The one-item menu's object: what runs the command when the item is invoked.
#[expect(
    clippy::inline_always,
    clippy::ref_as_ptr,
    reason = "code generated by windows' implement macro"
)]
mod single {
    use super::{
        Action, CMINVOKECOMMANDINFO, E_NOTIMPL, HMENU, HRESULT, HWND, IContextMenu,
        IContextMenu_Impl, IObjectWithSite, PSTR, drop_on, run_verb,
    };

    /// The rows' actions: row id `n` at place `n - 1`, and the command given a view site, whose
    /// site is cleared with the menu.
    #[windows::core::implement(IContextMenu)]
    pub(super) struct Single(pub(super) Vec<Action>, pub(super) Option<IObjectWithSite>);

    impl Drop for Single {
        fn drop(&mut self) {
            if let Some(command) = &self.1 {
                // Ignored: the menu is let go of either way.
                // SAFETY: plain COM call; the menu is dropped on the thread that built it.
                let _ = unsafe { command.SetSite(None::<&windows::core::IUnknown>) };
            }
        }
    }

    impl IContextMenu_Impl for Single_Impl {
        fn QueryContextMenu(&self, _: HMENU, _: u32, _: u32, _: u32, _: u32) -> HRESULT {
            HRESULT(0)
        }

        fn InvokeCommand(&self, info: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
            // SAFETY: the caller (`menu::invoke_in`) passes a valid structure for the call.
            let info = unsafe { info.as_ref() };
            let owner = info.map_or_else(HWND::default, |i| i.hwnd);
            // MAKEINTRESOURCE: the row's place (`menu::invoke_in`); a text verb isn't one.
            let place = info.map_or(0, |i| i.lpVerb.0 as usize);
            let Some(action) = self.0.get(place).filter(|_| place >> 16 == 0) else {
                log::info!(
                    "menu command at {place:#x}: no such row of {}",
                    self.0.len()
                );
                return Err(E_NOTIMPL.into());
            };
            match action {
                Action::Verb {
                    class,
                    verb,
                    file,
                    folder,
                } => run_verb(class, verb, file, folder, owner),
                // SAFETY: plain COM call on the thread that created it.
                Action::Command { command, items } => unsafe { command.Invoke(items, None) },
                Action::Drop { target, items } => drop_on(target, items, owner),
                Action::None => Err(E_NOTIMPL.into()),
            }
        }

        fn GetCommandString(
            &self,
            _: usize,
            _: u32,
            _: *const u32,
            _: PSTR,
            _: u32,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
    }
}
use single::Single;

#[cfg(test)]
mod tests {
    use super::*;

    /// This machine's own Send To, read the way a pinned command's source is: the submenu with
    /// Windows' label and every target, quickly. Prints what it found.
    #[test]
    #[ignore = "reads this machine's Send To; run by hand"]
    #[expect(
        clippy::print_stderr,
        reason = "a by-hand measurement prints what it found"
    )]
    fn this_machines_send_to_reads_quickly() {
        let _com = crate::windows::fileops::Com::init().unwrap();
        let tmp_dir = crate::windows::long_tempdir("arke-sendto-real-");
        let file = tmp_dir.path().join("sendto.txt");
        std::fs::write(&file, "x").unwrap();
        let handler = MenuHandler::send_to();
        let read = || {
            let started = std::time::Instant::now();
            let menu = super::super::build_handler(
                std::slice::from_ref(&file),
                false,
                false,
                &handler,
                HWND::default(),
            )
            .unwrap();
            (menu, started.elapsed())
        };
        let (_, first) = read();
        let (menu, took) = read();
        eprintln!("first {first:?}, again {took:?}");
        let Some(ShellMenuEntry::Submenu {
            label, children, ..
        }) = menu.entries.first()
        else {
            panic!("no submenu: {:?}", menu.entries.len());
        };
        let names: Vec<String> = children
            .iter()
            .filter_map(|c| match c {
                ShellMenuEntry::Item { label, icon, .. } => Some(format!(
                    "{label}{}",
                    if icon.is_some() { "" } else { " (no icon)" }
                )),
                _ => None,
            })
            .collect();
        eprintln!("{label}: {names:?} in {took:?}");
        assert!(!names.is_empty());
        assert!(took < std::time::Duration::from_millis(50), "{took:?}");
    }

    /// A Send To folder stand-in: a program's shortcut (named without ".lnk", as File Explorer
    /// shows it) and a hidden desktop.ini, which stays out (#278).
    fn send_to_folder_with_shortcut(dir: &Path) -> PathBuf {
        let _ = std::fs::remove_dir_all(dir);
        let send_to = dir.join("SendTo");
        std::fs::create_dir_all(&send_to).unwrap();
        let script = dir.join("args.cmd");
        std::fs::write(&script, "@echo %*> \"%~dp0args.txt\"\r\n").unwrap();
        let ini = send_to.join("desktop.ini");
        std::fs::write(&ini, "[.ShellClassInfo]\r\n").unwrap();
        let ini_w = wide(ini.as_os_str());
        // SAFETY: NUL-terminated path; hidden and system, as Windows keeps desktop.ini.
        unsafe {
            windows::Win32::Storage::FileSystem::SetFileAttributesW(
                PCWSTR(ini_w.as_ptr()),
                windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN
                    | windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SYSTEM,
            )
            .unwrap();
        }
        save_shortcut(&script, &send_to.join("Args tool.lnk"));
        send_to
    }

    /// Saves a shortcut to `target` as the file `at`.
    fn save_shortcut(target: &Path, at: &Path) {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, IPersistFile};
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        // SAFETY: plain COM creation of a ShellLink object.
        let link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let target = wide(target.as_os_str());
        // SAFETY: a plain call on a valid link; target is NUL-terminated.
        unsafe { link.SetPath(PCWSTR(target.as_ptr())) }.unwrap();
        let save = wide(at.as_os_str());
        let file = link.cast::<IPersistFile>().unwrap();
        // SAFETY: saved through IPersistFile; save is NUL-terminated.
        unsafe { file.Save(PCWSTR(save.as_ptr()), true) }.unwrap();
    }

    /// `file` as the items of a "Send to" menu.
    fn sent(file: &Path) -> IShellItemArray {
        let pidls = parse_pidls(&[file.to_path_buf()]).unwrap();
        let ids: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|p| p.cast_const()).collect();
        // SAFETY: the PIDLs are valid for the call.
        unsafe { SHCreateShellItemArrayFromIDLists(&ids) }.unwrap()
    }

    #[test]
    fn send_to_lists_its_folder_as_explorer_names_it() {
        let tmp_dir = crate::windows::long_tempdir("arke-sendto-");
        let dir = tmp_dir.path().to_path_buf();
        let _com = crate::windows::fileops::Com::init().unwrap();
        let send_to = send_to_folder_with_shortcut(&dir);
        let names: Vec<String> = send_to_targets(&send_to)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["Args tool"]);
    }

    /// Row `n` of a menu read on its own ("Send to" among them) runs its `n`th action, through
    /// the same invoke as any Windows menu item; a row it doesn't have runs nothing (#1877).
    #[test]
    fn each_row_runs_its_own_action() {
        let _com = crate::windows::fileops::Com::init().unwrap();
        // A registry command of a class that isn't there: it fails on opening the class, which
        // tells it apart from a row that runs nothing.
        let missing = Action::Verb {
            class: "ArkeNoSuchClass.1877".into(),
            verb: "open".into(),
            file: PathBuf::from(r"C:\"),
            folder: PathBuf::from(r"C:\"),
        };
        let menu: IContextMenu = super::single::Single(vec![Action::None, missing], None).into();
        let directory = wide("");
        fill_single(
            menu,
            HWND::default(),
            Pidls(Vec::new()),
            directory,
            Vec::new(),
        )
        .unwrap();
        let session = super::super::CURRENT
            .with(|c| c.borrow_mut().take())
            .unwrap();
        let code = |id| match super::super::invoke_in(&session, id, (0, 0), None) {
            Err(PlatformError::Os(e)) => e.code(),
            other => panic!("row {id}: {other:?}"),
        };
        let not_found = windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
            .to_hresult()
            .0;
        assert_eq!(code(2), not_found, "the second row runs the second action");
        assert_eq!(code(1), E_NOTIMPL.0, "the first is a submenu's own place");
        assert_eq!(code(3), E_NOTIMPL.0, "there is no third");
    }

    /// The real thing: a file sent to a program's shortcut reaches the program as an argument,
    /// through the drop the way File Explorer's Send To runs it.
    #[test]
    #[ignore = "starts cmd.exe through the shell; run by hand"]
    fn a_file_sent_to_a_shortcut_reaches_its_program() {
        let tmp_dir = crate::windows::long_tempdir("arke-sendto-run-");
        let dir = tmp_dir.path().to_path_buf();
        let _com = crate::windows::fileops::Com::init().unwrap();
        let send_to = send_to_folder_with_shortcut(&dir);
        let file = dir.join("sent.txt");
        std::fs::write(&file, "x").unwrap();
        let (_, target) = send_to_targets(&send_to).remove(0);
        drop_on(&target, &sent(&file), HWND::default()).unwrap();
        let out = dir.join("args.txt");
        let mut got = None;
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&out) {
                got = Some(text);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let got = got.expect("the program never ran");
        assert!(got.contains("sent.txt"), "{got:?}");
    }

    /// A folder on the same drive (or the same share) takes a move by default, which took the
    /// files away from where they were; File Explorer's Send To copies.
    #[test]
    fn a_file_sent_to_a_folder_on_its_drive_is_copied() {
        let tmp_dir = crate::windows::long_tempdir("arke-sendto-copy-");
        let dir = tmp_dir.path();
        // SAFETY: first OLE call on this test's thread, which ends with the test.
        unsafe { windows::Win32::System::Ole::OleInitialize(None) }.unwrap();
        let folder = dir.join("there");
        std::fs::create_dir(&folder).unwrap();
        let file = dir.join("sent.txt");
        std::fs::write(&file, "x").unwrap();
        let shortcut = dir.join("there.lnk");
        save_shortcut(&folder, &shortcut);
        drop_on(&shortcut, &sent(&file), HWND::default()).unwrap();
        // The folder may carry the drop out on a thread of its own.
        let arrived = folder.join("sent.txt");
        for _ in 0..100 {
            super::super::pump_messages();
            if arrived.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(arrived.exists(), "it never arrived");
        assert!(file.exists(), "it was moved");
    }

    /// Commands of a packaged app's own, with commands of their own.
    #[expect(
        clippy::inline_always,
        clippy::ref_as_ptr,
        reason = "code generated by windows' implement macro"
    )]
    mod fake {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        use windows::Win32::Foundation::{E_NOTIMPL, S_FALSE, S_OK};
        use windows::Win32::System::Com::IBindCtx;
        use windows::Win32::UI::Shell::{
            IEnumExplorerCommand, IEnumExplorerCommand_Impl, IExplorerCommand,
            IExplorerCommand_Impl, IShellItemArray, SHStrDupW,
        };
        use windows::core::{BOOL, GUID, HRESULT, PCWSTR, PWSTR, Ref};

        /// A command with a title, flags and commands of its own; running it notes its title in
        /// `ran`. Like some real ones it reads what it holds when asked for its state, so it only
        /// knows its flags from then on (#1691).
        #[windows::core::implement(IExplorerCommand)]
        pub(super) struct Command {
            pub(super) read: Cell<bool>,
            pub(super) title: &'static str,
            pub(super) flags: u32,
            pub(super) children: Vec<IExplorerCommand>,
            pub(super) ran: Rc<RefCell<Vec<String>>>,
        }

        impl IExplorerCommand_Impl for Command_Impl {
            fn GetTitle(&self, _: Ref<IShellItemArray>) -> windows::core::Result<PWSTR> {
                let text = arke_core::wide(self.title);
                // SAFETY: NUL-terminated; the copy is the caller's to free.
                unsafe { SHStrDupW(PCWSTR(text.as_ptr())) }
            }

            fn GetIcon(&self, _: Ref<IShellItemArray>) -> windows::core::Result<PWSTR> {
                Err(E_NOTIMPL.into())
            }

            fn GetToolTip(&self, _: Ref<IShellItemArray>) -> windows::core::Result<PWSTR> {
                Err(E_NOTIMPL.into())
            }

            fn GetCanonicalName(&self) -> windows::core::Result<GUID> {
                Err(E_NOTIMPL.into())
            }

            fn GetState(&self, _: Ref<IShellItemArray>, _: BOOL) -> windows::core::Result<u32> {
                self.read.set(true);
                Ok(0)
            }

            fn Invoke(
                &self,
                _: Ref<IShellItemArray>,
                _: Ref<IBindCtx>,
            ) -> windows::core::Result<()> {
                self.ran.borrow_mut().push(self.title.to_owned());
                Ok(())
            }

            fn GetFlags(&self) -> windows::core::Result<u32> {
                Ok(if self.read.get() { self.flags } else { 0 })
            }

            fn EnumSubCommands(&self) -> windows::core::Result<IEnumExplorerCommand> {
                Ok(List {
                    items: self.children.clone(),
                    at: Cell::new(0),
                }
                .into())
            }
        }

        /// A command's own commands, one after the other.
        #[windows::core::implement(IEnumExplorerCommand)]
        struct List {
            items: Vec<IExplorerCommand>,
            at: Cell<usize>,
        }

        impl IEnumExplorerCommand_Impl for List_Impl {
            fn Next(
                &self,
                celt: u32,
                out: *mut Option<IExplorerCommand>,
                fetched: *mut u32,
            ) -> HRESULT {
                let mut got = 0u32;
                while got < celt {
                    let Some(next) = self.items.get(self.at.get()) else {
                        break;
                    };
                    // SAFETY: the caller gives room for `celt` commands.
                    unsafe { out.wrapping_add(got as usize).write(Some(next.clone())) };
                    self.at.set(self.at.get() + 1);
                    got += 1;
                }
                if !fetched.is_null() {
                    // SAFETY: a count the caller gave room for.
                    unsafe { fetched.write(got) };
                }
                if got == celt { S_OK } else { S_FALSE }
            }

            fn Skip(&self, _: u32) -> windows::core::Result<()> {
                Err(E_NOTIMPL.into())
            }

            fn Reset(&self) -> windows::core::Result<()> {
                self.at.set(0);
                Ok(())
            }

            fn Clone(&self) -> windows::core::Result<IEnumExplorerCommand> {
                Err(E_NOTIMPL.into())
            }
        }
    }

    /// The rows as text: titles, `-` for a separator, a submenu's rows in brackets.
    fn shape(entries: &[ShellMenuEntry]) -> String {
        entries
            .iter()
            .map(|entry| match entry {
                ShellMenuEntry::Item { label, .. } => label.clone(),
                ShellMenuEntry::Separator => "-".to_owned(),
                ShellMenuEntry::Submenu {
                    label, children, ..
                } => format!("{label}[{}]", shape(children)),
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// #1691: a packaged command's own commands are listed as submenus like the classic menu's,
    /// with their separators and the depth limit it has, and each runs by its own `Invoke`.
    #[test]
    fn a_packaged_command_lists_its_submenus_to_the_depth_limit() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let _com = crate::windows::fileops::Com::init().unwrap();
        let tmp_dir = crate::windows::long_tempdir("arke-explorer-command-");
        let file = tmp_dir.path().join("one.txt");
        std::fs::write(&file, "x").unwrap();
        let items = sent(&file);
        let ran = Rc::new(RefCell::new(Vec::new()));
        let make = |title: &'static str,
                    flags: u32,
                    children: Vec<IExplorerCommand>|
         -> IExplorerCommand {
            fake::Command {
                read: std::cell::Cell::new(false),
                title,
                flags,
                children,
                ran: Rc::clone(&ran),
            }
            .into()
        };
        let sub = ECF_HASSUBCOMMANDS.0.cast_unsigned();
        let separator = ECF_ISSEPARATOR.0.cast_unsigned();
        // Tools is the first level, Too deep would be the fifth.
        let too_deep = make("Too deep", sub, vec![make("Never", 0, vec![])]);
        let deeper = make("Deeper", sub, vec![make("C", 0, vec![]), too_deep]);
        let more = make("More", sub, vec![make("B", 0, vec![]), deeper]);
        let top = make(
            "Tools",
            sub,
            vec![make("A", 0, vec![]), make("", separator, vec![]), more],
        );
        let mut actions = Vec::new();
        let row = shown(&top, &items, "{tools}", &mut actions).expect("a submenu");
        assert_eq!(
            shape(&[row]),
            "Tools[A | - | More[B | Deeper[C]]]",
            "nested submenus, separators, and nothing past the fourth level"
        );

        // Its places: the submenus' own (`None`), then each command in the order read.
        let Some(Action::Command { command, items: on }) = actions.get(3) else {
            panic!("place 3 is not a command: {} places", actions.len());
        };
        // SAFETY: plain COM call on the thread that made it.
        unsafe { command.Invoke(on, None) }.unwrap();
        assert_eq!(*ran.borrow(), ["B"]);
    }

    #[test]
    fn icon_specs_split_into_path_and_index() {
        assert_eq!(
            split_icon_spec(r"C:\app\app.exe,-101"),
            Some((r"C:\app\app.exe".into(), -101))
        );
        assert_eq!(
            split_icon_spec(r#""C:\a b\x.ico""#),
            Some((r"C:\a b\x.ico".into(), 0))
        );
        assert_eq!(
            split_icon_spec(r#""C:\a,b\x.exe",2"#),
            Some((r"C:\a,b\x.exe".into(), 2))
        );
        assert_eq!(split_icon_spec("  "), None);
    }

    #[test]
    fn environment_variables_expand() {
        let root = std::env::var("SystemRoot").unwrap_or_default();
        assert_eq!(
            expand_env(r"%SystemRoot%\system32\x.dll"),
            format!(r"{root}\system32\x.dll")
        );
        assert_eq!(expand_env("%NO_SUCH_VAR_ARKE%"), "%NO_SUCH_VAR_ARKE%");
        assert_eq!(expand_env("100%"), "100%");
    }
}

}

mod stuck {
//! What a whole menu read that takes too long is stuck in (#726).
//!
//! A read that gives no answer is killed after a while, and all that was left in the log was
//! that it took too long: not which extension held it up. The read keeps track of where it is
//! ([`Phase`]: the extensions adding their items, or a submenu being filled), and
//! [`whole_read_stuck`] says so, with the modules whose code is on the reading thread's stack:
//! the menu thread is paused for as long as it takes to copy its stack (no lock is taken while it
//! is paused: it might hold the one asked for), and the addresses found there are matched to the
//! modules loaded afterwards. A stale address left on the stack can name a module that isn't
//! involved, so it is a hint for the log, not proof; the innermost come first.

use std::cell::Cell;
use std::ffi::c_void;
use std::time::Instant;

use parking_lot::Mutex;
use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::System::Diagnostics::Debug::{CONTEXT, GetThreadContext};
use windows::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::ProcessStatus::{
    K32EnumProcessModules, K32GetModuleFileNameExW, K32GetModuleInformation, MODULEINFO,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread,
    THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME,
};
use windows::core::Owned;

/// Where a whole read is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// `QueryContextMenu`: the extensions loading and adding their items.
    Adding,
    /// Going through the items.
    Reading,
    /// A submenu being filled, by its label.
    Submenu(String),
}

impl Phase {
    fn describe(&self) -> String {
        match self {
            Self::Adding => "the extensions adding their items".into(),
            Self::Reading => "reading the items".into(),
            Self::Submenu(label) => format!("filling \"{label}\""),
        }
    }
}

/// The whole read under way.
struct Busy {
    since: Instant,
    /// The thread reading it.
    thread: u32,
    phase: Phase,
}

static BUSY: Mutex<Option<Busy>> = Mutex::new(None);

thread_local! {
    /// This thread reads a whole menu now, so [`phase`] is kept.
    static TRACKED: Cell<bool> = const { Cell::new(false) };
}

/// A whole read starts on this thread.
pub(super) fn begin() {
    TRACKED.set(true);
    *BUSY.lock() = Some(Busy {
        since: Instant::now(),
        // SAFETY: plain call.
        thread: unsafe { GetCurrentThreadId() },
        phase: Phase::Adding,
    });
}

/// The whole read on this thread is done.
pub(super) fn end() {
    TRACKED.set(false);
    *BUSY.lock() = None;
}

/// The whole read on this thread is now at `phase` (made only when one is under way here).
pub(super) fn phase(phase: impl FnOnce() -> Phase) {
    if TRACKED.get()
        && let Some(busy) = BUSY.lock().as_mut()
    {
        busy.phase = phase();
    }
}

/// Debug builds: with `ARKE_TEST_MENU_STALL` set to `ext:secs`, a menu for an item with that
/// extension takes that many seconds more, as one held up by a hung extension, to test what
/// happens then.
pub(super) fn stall_for_testing(paths: &[std::path::PathBuf]) {
    #[cfg(debug_assertions)]
    if let Some((ext, secs)) = std::env::var("ARKE_TEST_MENU_STALL").ok().and_then(|v| {
        v.split_once(':')
            .map(|(e, s)| (e.to_owned(), s.parse().ok()))
    }) && paths
        .first()
        .and_then(|p| p.extension())
        .is_some_and(|e| e.eq_ignore_ascii_case(&ext))
    {
        std::thread::sleep(std::time::Duration::from_secs(secs.unwrap_or(15)));
    }
    #[cfg(not(debug_assertions))]
    let _ = paths;
}

/// A whole read that has been going on for a while, as [`whole_read_stuck`] found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StuckRead {
    /// How long it has been going on, in whole seconds.
    pub secs: u64,
    /// Where it is, for the log.
    pub phase: String,
    /// File names of the modules with code on the reading thread's stack, innermost first, the
    /// ones every read goes through (and Arke's own) left out.
    pub modules: Vec<String>,
}

/// The whole menu read under way, if any: where it is and the modules on its stack. Pauses the
/// reading thread for a moment; call it only for a read that is taking far too long.
pub fn whole_read_stuck() -> Option<StuckRead> {
    let (since, thread, phase) = BUSY
        .lock()
        .as_ref()
        .map(|busy| (busy.since, busy.thread, busy.phase.clone()))?;
    let own = std::env::current_exe().ok().and_then(|exe| {
        exe.file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
    });
    let modules = stack_modules(thread)
        .unwrap_or_default()
        .into_iter()
        .filter(|name| {
            let name = name.to_ascii_lowercase();
            !COMMON.contains(&name.as_str()) && own.as_ref() != Some(&name)
        })
        .take(MODULES_KEPT)
        .collect();
    Some(StuckRead {
        // Rounded: the caller times its wait from a little before the read began.
        secs: (since.elapsed() + std::time::Duration::from_millis(500)).as_secs(),
        phase: phase.describe(),
        modules,
    })
}

/// Stack copied, at most: 64 KB.
const STACK_WORDS: usize = 8 * 1024;
/// Modules reported, at most.
const MODULES_KEPT: usize = 6;
/// Modules every read goes through, by lower-case file name: left out of the report.
const COMMON: &[&str] = &[
    "ntdll.dll",
    "kernelbase.dll",
    "kernel32.dll",
    "win32u.dll",
    "user32.dll",
    "ucrtbase.dll",
    "msvcrt.dll",
    "combase.dll",
    "rpcrt4.dll",
    "xtajit64.dll",
    "xtajit64se.dll",
];

/// The modules whose code is on thread `id`'s stack, innermost first, each once.
fn stack_modules(id: u32) -> Option<Vec<String>> {
    // Made before the thread is paused: allocating while it is could wait on a heap lock it holds.
    let mut words = vec![0usize; STACK_WORDS];
    // SAFETY: plain call; no pointers.
    let thread =
        unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, false, id) }.ok()?;
    // SAFETY: OpenThread returned a new handle that only this function holds.
    let thread = unsafe { Owned::new(thread) };
    // SAFETY: the handle has THREAD_SUSPEND_RESUME.
    if unsafe { SuspendThread(*thread) } == u32::MAX {
        return None;
    }
    let copied = copy_stack(*thread, &mut words);
    // SAFETY: as above; paused just now.
    unsafe { ResumeThread(*thread) };
    let (pc, len) = copied?;
    let modules = loaded_modules();
    let mut out: Vec<String> = Vec::new();
    for address in std::iter::once(pc).chain(words[..len].iter().copied()) {
        let Some(name) = modules
            .iter()
            .find(|(base, end, _)| (*base..*end).contains(&address))
            .map(|(_, _, name)| name)
        else {
            continue;
        };
        if !out.contains(name) {
            out.push(name.clone());
        }
    }
    Some(out)
}

/// The paused `thread`'s program counter, and its stack from the stack pointer up copied into
/// `words` (how many were copied). Takes no lock and allocates nothing: the thread may hold one.
fn copy_stack(thread: HANDLE, words: &mut [usize]) -> Option<(usize, usize)> {
    let mut context = Aligned(
        // SAFETY: CONTEXT is plain data; all zeros is a valid value.
        unsafe { std::mem::zeroed() },
    );
    context.0.ContextFlags = control_flags();
    // SAFETY: the handle has THREAD_GET_CONTEXT; the context is 16-byte aligned, as the call
    // wants.
    unsafe { GetThreadContext(thread, &raw mut context.0) }.ok()?;
    let (sp, pc) = sp_pc(&context.0);
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: info is writable and its size is passed.
    let got = unsafe {
        VirtualQuery(
            Some(sp as *const c_void),
            &raw mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if got == 0 || info.State != MEM_COMMIT {
        return Some((pc, 0));
    }
    let end = info.BaseAddress as usize + info.RegionSize;
    let len = (end.saturating_sub(sp) / size_of::<usize>()).min(words.len());
    // SAFETY: [sp, end) is committed memory of the paused thread's stack, in this process.
    unsafe { std::ptr::copy_nonoverlapping(sp as *const usize, words.as_mut_ptr(), len) };
    Some((pc, len))
}

/// `CONTEXT`, 16-byte aligned as `GetThreadContext` wants.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

#[cfg(target_arch = "x86_64")]
fn control_flags() -> windows::Win32::System::Diagnostics::Debug::CONTEXT_FLAGS {
    windows::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_AMD64
}

#[cfg(target_arch = "aarch64")]
fn control_flags() -> windows::Win32::System::Diagnostics::Debug::CONTEXT_FLAGS {
    windows::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_ARM64
}

#[cfg(target_arch = "x86_64")]
fn sp_pc(context: &CONTEXT) -> (usize, usize) {
    (context.Rsp as usize, context.Rip as usize)
}

#[cfg(target_arch = "aarch64")]
fn sp_pc(context: &CONTEXT) -> (usize, usize) {
    (context.Sp as usize, context.Pc as usize)
}

/// The modules loaded in this process: start, end and file name.
fn loaded_modules() -> Vec<(usize, usize, String)> {
    // SAFETY: a pseudo-handle; nothing to close.
    let process = unsafe { GetCurrentProcess() };
    let mut handles = vec![HMODULE::default(); 1024];
    let mut needed = 0u32;
    // SAFETY: handles has room for the size passed; needed is writable.
    let listed = unsafe {
        K32EnumProcessModules(
            process,
            handles.as_mut_ptr(),
            u32::try_from(handles.len() * size_of::<HMODULE>()).unwrap_or(u32::MAX),
            &raw mut needed,
        )
    };
    if !listed.as_bool() {
        return Vec::new();
    }
    handles.truncate((needed as usize / size_of::<HMODULE>()).min(handles.len()));
    handles
        .into_iter()
        .filter_map(|module| {
            let mut info = MODULEINFO::default();
            // SAFETY: info is writable and its size is passed.
            let ok = unsafe {
                K32GetModuleInformation(
                    process,
                    module,
                    &raw mut info,
                    size_of::<MODULEINFO>() as u32,
                )
            };
            if !ok.as_bool() {
                return None;
            }
            let mut path = [0u16; 260];
            // SAFETY: path is writable.
            let len = unsafe { K32GetModuleFileNameExW(Some(process), Some(module), &mut path) };
            let path = String::from_utf16_lossy(&path[..len as usize]);
            let name = path.rsplit('\\').next().unwrap_or(&path).to_owned();
            let base = info.lpBaseOfDll as usize;
            Some((base, base + info.SizeOfImage as usize, name))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// A thread waiting in a call into a module is found with that module on its stack, and
    /// where it is said; it goes on running afterwards.
    #[test]
    fn a_stuck_read_names_where_it_is() {
        let (ready, is_ready) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            begin();
            phase(|| Phase::Submenu("Open with".into()));
            ready.send(()).unwrap();
            // Waits in ntdll, called from this test's code.
            let _ = released.recv_timeout(Duration::from_secs(10));
            end();
        });
        is_ready.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let stuck = whole_read_stuck().expect("a read is under way");
        assert_eq!(stuck.phase, "filling \"Open with\"");
        assert!(
            !stuck
                .modules
                .iter()
                .any(|m| m.eq_ignore_ascii_case("ntdll.dll")),
            "the ones every read goes through are left out: {:?}",
            stuck.modules
        );
        let id = BUSY.lock().as_ref().unwrap().thread;
        let all = stack_modules(id).unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe = exe.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            all.iter().any(|m| m.eq_ignore_ascii_case(&exe)),
            "the test's own code is on the stack: {all:?}"
        );
        assert!(
            all.iter().any(|m| m.eq_ignore_ascii_case("ntdll.dll")),
            "and the call it waits in: {all:?}"
        );
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(
            whole_read_stuck().is_none(),
            "nothing under way once it ended"
        );
    }
}

}

mod timing {
//! Where the time of one extension's menu goes (#1925).
//!
//! The lower part of the right-click menu, the other programs' items, sometimes takes seconds
//! after Arke has sat idle. The whole Windows menu loads its extensions inside one call, so it can't
//! say which one was slow; an extension read on its own can: creating it, initializing it and its
//! `QueryContextMenu` are timed apart, and a slow one is named in the log with its COM class and
//! library, and whether the menu was the first after the host sat idle.

use std::time::Duration;

use parking_lot::Mutex;
use windows::Win32::System::Registry::HKEY_CLASSES_ROOT;

use crate::menu_handler::MenuHandler;

/// An extension that took this long in all is named in the log.
pub(super) const SLOW: Duration = Duration::from_millis(200);
/// One that took this long is a warning.
pub(super) const VERY_SLOW: Duration = Duration::from_secs(1);

/// What the host knows of the menu being opened: told by the host as each request comes in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenContext {
    /// How long the host was asked nothing before this menu, in ms.
    pub idle_ms: u64,
    /// This is the first menu after the host had been idle long enough to lower its priority.
    pub after_idle: bool,
    /// Its memory priority had been lowered.
    pub lowered: bool,
    /// Its working set had been handed back.
    pub trimmed: bool,
}

impl OpenContext {
    /// For the log.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "{} (host idle {} ms before, memory priority {}, working set {})",
            if self.after_idle {
                "first menu after idle"
            } else {
                "not the first after idle"
            },
            self.idle_ms,
            if self.lowered { "lowered" } else { "normal" },
            if self.trimmed { "trimmed" } else { "kept" },
        )
    }
}

static CONTEXT: Mutex<OpenContext> = Mutex::new(OpenContext {
    idle_ms: 0,
    after_idle: false,
    lowered: false,
    trimmed: false,
});

/// Tells the menu code what the host knows of the menu being opened.
pub fn set_open_context(context: OpenContext) {
    *CONTEXT.lock() = context;
}

/// What was last told with [`set_open_context`].
#[must_use]
pub fn open_context() -> OpenContext {
    *CONTEXT.lock()
}

/// How long each step of reading one extension's menu took.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Steps {
    /// `CoCreateInstance`: loading its library and making the object.
    pub create: Duration,
    /// `IShellExtInit::Initialize`.
    pub initialize: Duration,
    /// `QueryContextMenu`.
    pub query: Duration,
}

impl Steps {
    fn total(&self) -> Duration {
        self.create + self.initialize + self.query
    }
}

/// The library that holds `handler`'s COM class, as the registry names it.
fn library_of(handler: &MenuHandler) -> String {
    let at = format!(r"CLSID\{}\InprocServer32", handler.clsid);
    crate::windows::read_reg_string(HKEY_CLASSES_ROOT, &at, "")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "library unknown".to_owned())
}

/// `d` in whole ms.
fn ms(d: Duration) -> u128 {
    d.as_millis()
}

/// Logs how long `handler` took for `what` ("menu" or "drop menu"): a slow one at info, a very
/// slow one as a warning, the rest only for debugging. The log is the host's, which Arke writes to
/// its own.
pub(super) fn report(handler: &MenuHandler, what: &str, steps: &Steps) {
    let total = steps.total();
    if total < SLOW {
        log::debug!(
            "menu extension {} {}: {} ms for its {what}",
            handler.name,
            handler.clsid,
            ms(total)
        );
        return;
    }
    let line = format!(
        "menu extension {} {} ({}): {} ms for its {what}: create {} ms, initialize {} ms, \
         QueryContextMenu {} ms; {}",
        handler.name,
        handler.clsid,
        library_of(handler),
        ms(total),
        ms(steps.create),
        ms(steps.initialize),
        ms(steps.query),
        open_context().describe()
    );
    if total >= VERY_SLOW {
        log::warn!("{line}");
    } else {
        log::info!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_context_says_what_the_host_was_doing() {
        let context = OpenContext {
            idle_ms: 45_000,
            after_idle: true,
            lowered: true,
            trimmed: true,
        };
        assert_eq!(
            context.describe(),
            "first menu after idle (host idle 45000 ms before, memory priority lowered, working \
             set trimmed)"
        );
        assert!(
            OpenContext::default()
                .describe()
                .starts_with("not the first after idle")
        );
    }

    #[test]
    fn steps_add_up() {
        let steps = Steps {
            create: Duration::from_millis(100),
            initialize: Duration::from_millis(20),
            query: Duration::from_millis(3),
        };
        assert_eq!(steps.total(), Duration::from_millis(123));
    }
}

}


pub use stuck::{StuckRead, whole_read_stuck};
pub use timing::{OpenContext, open_context, set_open_context};

const CMIC_MASK_UNICODE: u32 = 0x0000_4000;
/// Submenu depth and total item limits; some extensions add very long lists.
const MAX_DEPTH: usize = 4;
const MAX_ITEMS: usize = 400;
/// Retries, 30 ms apart, while a submenu is still being filled.
const INIT_TRIES: u32 = 50;
/// Retries for a submenu filled as it opens that still has no items at all, not even a
/// placeholder: about 300 ms, since a command picked meanwhile waits behind it.
const EMPTY_TRIES: u32 = 10;
/// A submenu that took at least this long to fill when asked is named in [`ReadTiming`] (#726).
const SLOW_SUBMENU: Duration = Duration::from_millis(100);

/// How long a whole menu's read took, and where, so a slow one can be named in the log (#726).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ReadTiming {
    /// The whole read, in ms.
    pub read_ms: u64,
    /// `QueryContextMenu`: the extensions loading and adding their items, in ms.
    pub add_ms: u64,
    /// Submenus that took [`SLOW_SUBMENU`] or more to fill when asked (label, ms), in menu order.
    pub submenus: Vec<(String, u64)>,
}

/// `d` in whole ms.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

enum Request {
    Query {
        paths: Vec<PathBuf>,
        background: bool,
        extended: bool,
        /// Labels of submenus left to fill right after the menu is in, not asked to fill now
        /// ([`Reader::defer`]).
        defer: Vec<String>,
        done: flume::Sender<Result<(ShellMenu, ReadTiming), PlatformError>>,
    },
    /// One extension's menu (on a thread of its own).
    QueryHandler {
        paths: Vec<PathBuf>,
        background: bool,
        extended: bool,
        handler: MenuHandler,
        done: flume::Sender<Result<ShellMenu, PlatformError>>,
    },
    /// One drag-and-drop handler's menu for `paths` dropped on `folder` (on a thread of its own).
    QueryDrop {
        paths: Vec<PathBuf>,
        folder: PathBuf,
        handler: MenuHandler,
        done: flume::Sender<Result<ShellMenu, PlatformError>>,
    },
    Invoke {
        session: u64,
        id: u32,
        /// Physical pixels in the Arke window's client area.
        client_point: (i32, i32),
        owner: Option<WindowRef>,
        done: flume::Sender<Result<(), PlatformError>>,
    },
    Release(u64),
    /// A submenu that was empty when the menu was read ([`Lazy`]): fill it now and read it.
    FillSubmenu {
        session: u64,
        index: u32,
        done: flume::Sender<Result<Vec<ShellMenuEntry>, PlatformError>>,
    },
    /// Process is exiting: hand clipboard data set by extensions (e.g. Copy) to the system.
    FlushClipboard(flume::Sender<()>),
}

/// A submenu still empty when the menu was read. An extension may fill its submenu only when it
/// is really opened, so it is kept and asked again when the user opens it in Arke
/// ([`fill_submenu`]), the way File Explorer's menu asks for it on opening.
#[derive(Clone, Copy)]
struct Lazy {
    hmenu: HMENU,
    /// Position in its parent, for `WM_INITMENUPOPUP`.
    pos: u32,
    depth: usize,
}

/// A menu waiting for a choice. Frees the HMENU and PIDLs on drop.
struct Session {
    id: u64,
    menu: IContextMenu,
    hmenu: HMENU,
    owner: HWND,
    _pidls: Pidls,
    /// The folder the menu is for (the folder itself for its background, else the items'
    /// folder), NUL-terminated: passed when invoking, like File Explorer does. A command
    /// registered only for folder backgrounds (`Directory\Background\shell`, e.g. Everything's
    /// "Search Everything...") fails without it, as if nothing could open the folder (#184).
    directory: Vec<u16>,
    /// Submenus to fill when opened, by the index sent with the menu.
    lazy: Vec<Lazy>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The stand-in view given to an empty-space menu (`set_background_site`) goes first, as
        // File Explorer takes its site back before letting go of a menu.
        if let Ok(with_site) = self.menu.cast::<IObjectWithSite>() {
            // Ignored: the menu is let go of either way.
            // SAFETY: plain COM call on the thread that made the menu.
            let _ = unsafe { with_site.SetSite(None) };
        }
        // Ignored: it fails only for a menu that is already gone; there is nothing else to free.
        // SAFETY: hmenu was created by CreatePopupMenu and not yet destroyed.
        let _ = unsafe { DestroyMenu(self.hmenu) };
    }
}

thread_local! {
    /// Current menu; menu messages (WM_INITMENUPOPUP etc.) are forwarded to it.
    static CURRENT: RefCell<Option<Session>> = const { RefCell::new(None) };
    /// This menu thread's requests: its queue, and the ones taken off it but not handled yet.
    static INBOX: RefCell<Inbox> = RefCell::new(Inbox::default());
}

/// Requests waiting on a menu thread. Fills of submenus (`FillSubmenu`) go last: the pointer may
/// open several in a row, each taking a while, and the command the user then picks (or closing
/// the menu) shouldn't wait behind them.
#[derive(Default)]
struct Inbox {
    rx: Option<flume::Receiver<Request>>,
    waiting: std::collections::VecDeque<Request>,
}

/// What the menu thread does next.
enum Next {
    Handle(Request),
    /// Nothing to do: wait for a request or a message.
    Idle,
    /// The queue was dropped: the thread is done.
    Gone,
}

impl Inbox {
    /// Takes everything sent so far; whether the senders are gone.
    fn collect(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return true;
        };
        loop {
            match rx.try_recv() {
                Ok(request) => self.waiting.push_back(request),
                Err(flume::TryRecvError::Empty) => return false,
                Err(flume::TryRecvError::Disconnected) => return true,
            }
        }
    }

    fn next(&mut self) -> Next {
        let gone = self.collect();
        match take_next(&mut self.waiting) {
            Some(request) => Next::Handle(request),
            None if gone => Next::Gone,
            None => Next::Idle,
        }
    }

    /// Whether a request other than a fill is waiting (a fill under way then stops waiting for
    /// its extension).
    fn urgent(&mut self) -> bool {
        self.collect();
        self.waiting.iter().any(|r| !r.is_fill())
    }
}

/// The request to handle next: the oldest one that isn't a fill, else the oldest fill.
fn take_next(waiting: &mut std::collections::VecDeque<Request>) -> Option<Request> {
    let at = waiting.iter().position(|r| !r.is_fill()).unwrap_or(0);
    waiting.remove(at)
}

impl Request {
    const fn is_fill(&self) -> bool {
        matches!(self, Self::FillSubmenu { .. })
    }
}

/// Whether this menu thread has a request waiting that a fill should give way to.
fn urgent_waiting() -> bool {
    INBOX.with(|inbox| inbox.try_borrow_mut().is_ok_and(|mut inbox| inbox.urgent()))
}

/// The menu thread's request queue, and the event that wakes it for each request.
struct MenuThread {
    tx: flume::Sender<Request>,
    /// Auto-reset event, set after every request. The thread sleeps on it and on its message
    /// queue together, so it wakes only when there is something to do. Shared with the thread:
    /// a part thread may handle its release and end before the `SetEvent` that follows the
    /// request, so the event is closed only once both sides are done with it.
    wake: Arc<WakeEvent>,
}

/// A menu thread's wake event, closed on drop.
struct WakeEvent(Owned<HANDLE>);

// SAFETY: an event handle may be set, waited on and closed from any thread.
unsafe impl Send for WakeEvent {}
// SAFETY: as above; setting and waiting need no exclusive access.
unsafe impl Sync for WakeEvent {}

impl MenuThread {
    fn send(&self, request: Request) -> Result<(), PlatformError> {
        self.tx
            .send(request)
            .map_err(|_hung_up| PlatformError::MenuThreadGone)?;
        // SAFETY: the event lives as long as `self.wake`, which this holds.
        let woken = unsafe { SetEvent(*self.wake.0) };
        // Logged: the thread then sleeps on until a message comes, and the request waits.
        if let Err(err) = woken {
            log::warn!("cannot wake the menu thread: {err}");
        }
        Ok(())
    }
}

impl MenuThread {
    /// Starts a menu thread. A `part` thread holds one extension's menu and ends once that is
    /// released; a request sent to it after the release finds the queue gone.
    fn spawn(name: &str, part: bool) -> Option<Self> {
        // SAFETY: an unnamed auto-reset event.
        let wake = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.ok()?;
        // SAFETY: CreateEventW returned a new handle that only this holds; closed when the
        // thread and the sender side have both let go of it.
        let wake = Arc::new(WakeEvent(unsafe { Owned::new(wake) }));
        let (tx, rx) = flume::unbounded::<Request>();
        let thread_wake = Arc::clone(&wake);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || run(&rx, &thread_wake, part))
            .ok()?;
        Some(Self { tx, wake })
    }
}

fn menu_thread() -> Option<&'static MenuThread> {
    static THREAD: OnceLock<Option<MenuThread>> = OnceLock::new();
    THREAD
        .get_or_init(|| MenuThread::spawn("shell-menu", false))
        .as_ref()
}

/// A single extension's menu, waiting on its own thread.
struct Part {
    session: u64,
    /// Arke's menu it belongs to; a newer one releases it.
    group: u64,
    thread: MenuThread,
}

static PARTS: parking_lot::Mutex<Vec<Part>> = parking_lot::Mutex::new(Vec::new());
/// Newest menu that asked for single extensions.
static LATEST_GROUP: AtomicU64 = AtomicU64::new(0);

/// Reads one extension's menu for `paths` on a thread of its own, so several load at once.
/// `group` is Arke's menu asking; the parts of older menus are released. Blocks, so call from a
/// background thread.
pub fn query_handler(
    paths: &[PathBuf],
    background: bool,
    extended: bool,
    handler: &MenuHandler,
    group: u64,
) -> Result<ShellMenu, PlatformError> {
    LATEST_GROUP.fetch_max(group, Ordering::Relaxed);
    release_parts_before(group);
    let (done, result) = flume::bounded(1);
    let request = Request::QueryHandler {
        paths: paths.to_vec(),
        background,
        extended,
        handler: handler.clone(),
        done,
    };
    read_part(request, &result, group)
}

/// Reads the menu drag-and-drop handler `handler` (`menu_parts::drop_handlers`) adds for `paths`
/// let go on `folder`, on a thread of its own, as File Explorer reads it for a drop there with the
/// right button: an archiver's "Extract here", a link tool's "Drop as hardlink". Its items run in
/// the folder like any other menu's ([`invoke`]). `group` is Arke's menu asking, as for
/// [`query_handler`]. Blocks, so call from a background thread.
pub fn query_drop_handler(
    paths: &[PathBuf],
    folder: &Path,
    handler: &MenuHandler,
    group: u64,
) -> Result<ShellMenu, PlatformError> {
    LATEST_GROUP.fetch_max(group, Ordering::Relaxed);
    release_parts_before(group);
    let (done, result) = flume::bounded(1);
    let request = Request::QueryDrop {
        paths: paths.to_vec(),
        folder: folder.to_path_buf(),
        handler: handler.clone(),
        done,
    };
    read_part(request, &result, group)
}

/// Sends `request` (a part's menu, answering on `result`) to a menu thread of its own, and keeps
/// that thread for the menu while Arke's menu `group` is the newest.
fn read_part(
    request: Request,
    result: &flume::Receiver<Result<ShellMenu, PlatformError>>,
    group: u64,
) -> Result<ShellMenu, PlatformError> {
    let thread =
        MenuThread::spawn("shell-menu-part", true).ok_or(PlatformError::MenuThreadStart)?;
    thread.send(request)?;
    let menu = result
        .recv()
        .map_err(|_hung_up| PlatformError::MenuThreadNoReply)?;
    match menu {
        Ok(menu) if LATEST_GROUP.load(Ordering::Relaxed) <= group => {
            PARTS.lock().push(Part {
                session: menu.session,
                group,
                thread,
            });
            Ok(menu)
        }
        other => {
            // Failed, or Arke has moved on to another menu meanwhile: end the thread.
            let _ = thread.send(Request::Release(0));
            other.and(Err(PlatformError::MenuExpired))
        }
    }
}

/// Reads "Send to" once for `path`, so its label, targets and icons are known before the first
/// menu asks (the first read in a process takes about 0.3 s, later ones a few ms).
pub fn warm_send_to(path: &Path) {
    if let Ok(menu) = query_handler(
        &[path.to_path_buf()],
        false,
        false,
        &MenuHandler::send_to(),
        0,
    ) && let Some(part) = take_part(menu.session)
    {
        let _ = part.thread.send(Request::Release(part.session));
    }
}

fn release_parts_before(group: u64) {
    let old: Vec<Part> = {
        let mut parts = PARTS.lock();
        let (old, keep) = std::mem::take(&mut *parts)
            .into_iter()
            .partition(|p| p.group < group);
        *parts = keep;
        old
    };
    for part in old {
        let _ = part.thread.send(Request::Release(part.session));
    }
}

/// The thread holding single-extension menu `session`, taken out of the list.
fn take_part(session: u64) -> Option<Part> {
    let mut parts = PARTS.lock();
    let at = parts.iter().position(|p| p.session == session)?;
    Some(parts.remove(at))
}

/// Reads the context menu for `paths`. Blocks on the STA thread, so call from a background thread.
pub fn query(
    paths: &[PathBuf],
    background: bool,
    extended: bool,
) -> Result<ShellMenu, PlatformError> {
    query_timed(paths, background, extended, &[]).map(|(menu, _)| menu)
}

/// [`query`], and how long the read took and where. Submenus labelled as in `defer` are not asked
/// to fill while the menu is read: they come empty and are filled right after it
/// ([`ShellMenu::filling`]), as one still filling is. The menu host passes the ones that took a
/// while before (#726). Blocks on the STA thread, so call from a background thread.
pub fn query_timed(
    paths: &[PathBuf],
    background: bool,
    extended: bool,
    defer: &[String],
) -> Result<(ShellMenu, ReadTiming), PlatformError> {
    let thread = menu_thread().ok_or(PlatformError::MenuThreadStart)?;
    let (done, result) = flume::bounded(1);
    thread.send(Request::Query {
        paths: paths.to_vec(),
        background,
        extended,
        defer: defer.to_vec(),
        done,
    })?;
    result
        .recv()
        .map_err(|_hung_up| PlatformError::MenuThreadNoReply)?
}

/// Invokes a menu item. Commands may open windows or run long, so call from a background thread.
pub fn invoke(
    session: u64,
    id: u32,
    client_point: (i32, i32),
    owner: Option<WindowRef>,
) -> Result<(), PlatformError> {
    let part = take_part(session);
    let thread = match &part {
        Some(part) => &part.thread,
        None => menu_thread().ok_or(PlatformError::MenuThreadStart)?,
    };
    let (done, result) = flume::bounded(1);
    thread.send(Request::Invoke {
        session,
        id,
        client_point,
        owner,
        done,
    })?;
    let ran = result
        .recv()
        .map_err(|_hung_up| PlatformError::MenuThreadNoReply)?;
    // Which thread ran it, and how, for a command that seemed to do nothing (#1877). A single
    // extension's thread stays once it is let go of here (`Lifetime`).
    let on = if part.is_some() {
        "its own thread"
    } else {
        "the menu thread"
    };
    match &ran {
        Ok(()) => log::info!("menu command {id} of menu {session} ran on {on}"),
        Err(e) => log::info!("menu command {id} of menu {session} failed on {on}: {e}"),
    }
    ran
}

/// Fills and reads submenu `index` of menu `session`, one that was empty when the menu was read
/// (`ShellMenuEntry::Submenu::lazy`). Its items run like the rest of the menu's. Blocks on the
/// thread holding the menu, so call from a background thread.
pub fn fill_submenu(session: u64, index: u32) -> Result<Vec<ShellMenuEntry>, PlatformError> {
    let (done, result) = flume::bounded(1);
    let request = Request::FillSubmenu {
        session,
        index,
        done,
    };
    let unsent = {
        let parts = PARTS.lock();
        // Sent while the list is locked: a part's thread ends once released, which takes it out
        // of the list first.
        if let Some(part) = parts.iter().find(|p| p.session == session) {
            part.thread.send(request)?;
            None
        } else {
            Some(request)
        }
    };
    if let Some(request) = unsent {
        menu_thread()
            .ok_or(PlatformError::MenuThreadStart)?
            .send(request)?;
    }
    result
        .recv()
        .map_err(|_hung_up| PlatformError::MenuThreadNoReply)?
}

/// Releases a menu without waiting.
pub fn release(session: u64) {
    if let Some(part) = take_part(session) {
        let _ = part.thread.send(Request::Release(session));
    } else if let Some(thread) = menu_thread() {
        let _ = thread.send(Request::Release(session));
    }
}

fn run(rx: &flume::Receiver<Request>, wake: &WakeEvent, part: bool) {
    // OleInitialize rather than CoInitialize: Copy/Cut commands use the OLE clipboard.
    // SAFETY: per-thread init, paired with OleUninitialize via OleGuard.
    if unsafe { OleInitialize(None) }.is_err() {
        return;
    }
    let _ole = OleGuard;
    let Some(window) = create_owner_window() else {
        return;
    };
    let wake = *wake.0;
    INBOX.with(|inbox| inbox.borrow_mut().rx = Some(rx.clone()));
    let mut lifetime = Lifetime { part, ran: false };
    // Whether a failed wait was logged already (once per thread is enough).
    let mut wait_failed = false;
    loop {
        #[cfg(test)]
        WAKES.fetch_add(1, Ordering::Relaxed);
        pump_messages();
        loop {
            // Not borrowed while handling: a fill looks at the inbox while it waits.
            let next = INBOX.with(|inbox| inbox.borrow_mut().next());
            match next {
                Next::Handle(request) => {
                    let ends = lifetime.ends_after(&request);
                    handle(request, window);
                    if ends {
                        return;
                    }
                }
                Next::Idle => break,
                Next::Gone if lifetime.ran => {
                    log::info!(
                        "{}: a command ran here; the thread stays, pumping messages, until the \
                         process exits (#1877)",
                        std::thread::current().name().unwrap_or("menu thread")
                    );
                    crate::windows::shell_drop::pump_forever();
                    return;
                }
                Next::Gone => return,
            }
            pump_messages();
        }
        // Sleep until a request is sent or a message arrives (extensions may go on through
        // messages after a command), with no timeout. A request sent after the queue was found
        // empty has already set the event, so the wait returns at once. Whatever ended the wait,
        // the loop looks at the requests and the messages again.
        // SAFETY: `wake` is a valid event handle while this thread runs (it holds a share).
        let waited = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&[wake]), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if waited == WAIT_FAILED {
            // A wait that fails returns at once, so going straight back to it would spin. The
            // thread looks every 30 ms instead, which keeps requests answered and messages
            // pumped.
            if !wait_failed {
                wait_failed = true;
                log::warn!(
                    "menu thread: waiting failed, polling instead: {}",
                    windows::core::Error::from_thread()
                );
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// When a menu thread ends. A single extension's thread ends once its menu is released, and any
/// thread once nothing can be asked of it anymore, unless a command ran on it: then it stays,
/// with its apartment up and pumping messages, until the process exits. A command often goes on
/// after it returns: a "Send to" target given the items on a drop (a program's shortcut, "Mail
/// recipient", "Bluetooth device") reads them from another thread, through this one, and a thread
/// that had ended took them away from it, so nothing happened (#1877).
#[derive(Clone, Copy, Debug)]
struct Lifetime {
    /// A single extension's thread ([`MenuThread::spawn`]).
    part: bool,
    /// A command ran on this thread.
    ran: bool,
}

impl Lifetime {
    /// Notes `request`, about to be handled: whether the thread ends once it has been.
    const fn ends_after(&mut self, request: &Request) -> bool {
        if matches!(request, Request::Invoke { .. }) {
            self.ran = true;
        }
        self.part && !self.ran && matches!(request, Request::Release(_))
    }
}

fn handle(request: Request, window: HWND) {
    match request {
        Request::Query {
            paths,
            background,
            extended,
            defer,
            done,
        } => {
            CURRENT.with(|c| c.borrow_mut().take());
            stuck::begin();
            stuck::stall_for_testing(&paths);
            let built = build(&paths, background, extended, &defer, window);
            stuck::end();
            let _ = done.send(built);
        }
        Request::QueryHandler {
            paths,
            background,
            extended,
            handler,
            done,
        } => {
            CURRENT.with(|c| c.borrow_mut().take());
            let _ = done.send(build_handler(
                &paths, background, extended, &handler, window,
            ));
        }
        Request::QueryDrop {
            paths,
            folder,
            handler,
            done,
        } => {
            CURRENT.with(|c| c.borrow_mut().take());
            let _ = done.send(build_drop_handler(&paths, &folder, &handler, window));
        }
        Request::Invoke {
            session,
            id,
            client_point,
            owner,
            done,
        } => {
            let current = CURRENT.with(|c| c.borrow_mut().take());
            let result = match &current {
                Some(s) if s.id == session => invoke_in(s, id, client_point, owner),
                _ => Err(PlatformError::MenuExpired),
            };
            let _ = done.send(result);
            // Let go of after the answer: an extension that crashes as it is released doesn't
            // make a command that ran look failed (#949).
            drop(current);
        }
        Request::FillSubmenu {
            session,
            index,
            done,
        } => {
            let _ = done.send(fill_lazy(session, index));
        }
        Request::FlushClipboard(done) => {
            // Ignored: it fails when this thread set no clipboard data, which leaves nothing to
            // hand over.
            // SAFETY: plain OLE call; it errors harmlessly if this thread set no clipboard data.
            let _ = unsafe { OleFlushClipboard() };
            let _ = done.send(());
        }
        Request::Release(session) => CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_ref().is_some_and(|s| s.id == session) {
                *c = None;
            }
        }),
    }
}

/// Turns of the menu thread's loop (tests check it sleeps while nothing is asked).
#[cfg(test)]
static WAKES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct OleGuard;

impl Drop for OleGuard {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful OleInitialize at the start of run.
        unsafe { OleUninitialize() };
    }
}

/// Call before the process exits so clipboard data set by extensions survives it.
pub fn flush_clipboard() {
    if let Some(thread) = menu_thread() {
        let (done, wait) = flume::bounded(1);
        if thread.send(Request::FlushClipboard(done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }
    }
}

fn pump_messages() {
    let mut msg = MSG::default();
    // SAFETY: standard message loop; msg is a valid output buffer.
    while unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        // Ignored: the answer says whether a character message was made, not an error.
        // SAFETY: msg came from PeekMessageW.
        let _ = unsafe { TranslateMessage(&raw const msg) };
        // SAFETY: as above.
        unsafe { DispatchMessageW(&raw const msg) };
    }
}

/// Forwards menu messages to `IContextMenu3`/`IContextMenu2`; some extensions fill
/// submenus this way.
fn forward_menu_msg(
    menu: &IContextMenu,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    if let Ok(menu3) = menu.cast::<IContextMenu3>() {
        let mut result = LRESULT(0);
        // SAFETY: menu3 is a valid interface on this thread; result is a valid out pointer.
        return unsafe { menu3.HandleMenuMsg2(msg, wparam, lparam, Some(&raw mut result)) }
            .ok()
            .map(|()| result);
    }
    let menu2 = menu.cast::<IContextMenu2>().ok()?;
    // SAFETY: menu2 is a valid interface on this thread.
    unsafe { menu2.HandleMenuMsg(msg, wparam, lparam) }
        .ok()
        .map(|()| LRESULT(0))
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if matches!(
        msg,
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
    ) {
        let handled = CURRENT.with(|current| {
            let current = current.try_borrow().ok()?;
            forward_menu_msg(&current.as_ref()?.menu, msg, wparam, lparam)
        });
        if let Some(result) = handled {
            return result;
        }
    }
    // SAFETY: default handling for everything else, with the arguments we received.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Hidden zero-size owner window for extensions; only receives messages.
fn create_owner_window() -> Option<HWND> {
    let class = w!("ArkeShellMenuOwner");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        lpszClassName: class,
        ..Default::default()
    };
    // Ignored: the next menu thread finds the class registered already, and CreateWindowExW
    // below fails for any real problem.
    // SAFETY: wc outlives the call; the class name is static.
    unsafe { RegisterClassW(&raw const wc) };
    // SAFETY: the class is registered; the window belongs to this thread.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
    .ok()
}

/// Owned PIDLs, freed on drop.
struct Pidls(Vec<*mut ITEMIDLIST>);

impl Drop for Pidls {
    fn drop(&mut self) {
        for &pidl in &self.0 {
            // SAFETY: each pidl was allocated by SHParseDisplayName and not yet freed.
            unsafe { ILFree(Some(pidl.cast_const())) };
        }
    }
}

/// Session ids, shared by whole menus and single extensions' menus.
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

fn parse_pidls(paths: &[PathBuf]) -> Result<Pidls, PlatformError> {
    let mut pidls = Pidls(Vec::new());
    for path in paths {
        let w = wide(path.as_os_str());
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: w is NUL-terminated; pidl is a valid out pointer, owned by Pidls on success.
        unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &raw mut pidl, 0, None) }.map_err(
            |source| PlatformError::Path {
                path: path.clone(),
                source: source.into(),
            },
        )?;
        pidls.0.push(pidl);
    }
    Ok(pidls)
}

fn build(
    paths: &[PathBuf],
    background: bool,
    extended: bool,
    defer: &[String],
    window: HWND,
) -> Result<(ShellMenu, ReadTiming), PlatformError> {
    if paths.is_empty() {
        return Ok((ShellMenu::default(), ReadTiming::default()));
    }
    let started = Instant::now();
    let pidls = parse_pidls(paths)?;
    // Owner is this thread's hidden window, so messages extensions send while building the
    // menu (e.g. "Send to" finishing its list) are handled here. Arke's window becomes the
    // owner only when invoking, as the dialog parent.
    let owner = window;
    let menu: IContextMenu = if background {
        // Folder background: the folder's own view object menu (New, Open in Terminal,
        // third-party background items).
        // SAFETY: plain COM call on this STA thread.
        let desktop: IShellFolder = unsafe { SHGetDesktopFolder() }?;
        // SAFETY: binds from the desktop down to the folder; pidls.0[0] is a valid absolute PIDL.
        let folder: IShellFolder = unsafe { desktop.BindToObject(pidls.0[0], None) }?;
        // SAFETY: owner is this thread's window.
        let menu: IContextMenu = unsafe { folder.CreateViewObject(owner) }?;
        set_background_site(&menu, &paths[0]);
        menu
    } else {
        items_object(paths, &pidls.0, owner)?
    };
    let (menu, mut timing) = fill_timed(
        menu,
        owner,
        pidls,
        menu_directory(paths, background),
        query_flags(extended),
        defer,
    )?;
    timing.read_ms = millis(started.elapsed());
    Ok((menu, timing))
}

/// The items' own UI object (their `IContextMenu` or `IDataObject`). Items of one folder are
/// asked of that folder by their IDs in it, as File Explorer asks. Items from different folders
/// (search results, #413) have no one folder to ask: they are asked of the desktop by their full
/// IDs, where each absolute ID is an item of its own. That is the shape Arke's drags give such
/// items too (`fileops::drag_data_object`). The one menu then has the commands for all of
/// them, third-party ones included, as File Explorer's search results do. Opening several files
/// at once asks the same way (`open_together`, #1979). `pidls` are the absolute IDs of `paths`.
pub(crate) fn items_object<T: Interface>(
    paths: &[PathBuf],
    pidls: &[*mut ITEMIDLIST],
    owner: HWND,
) -> windows::core::Result<T> {
    let one_folder = paths
        .windows(2)
        .all(|pair| pair[0].parent() == pair[1].parent());
    if one_folder && let Some(&first) = pidls.first() {
        // SAFETY: first is a valid absolute PIDL.
        let folder: IShellFolder = unsafe { SHBindToParent(first, None) }?;
        let children: Vec<*const ITEMIDLIST> = pidls
            .iter()
            // SAFETY: ILFindLastID points into the same allocation, valid until pidls is freed.
            .map(|&p| unsafe { ILFindLastID(p) }.cast_const())
            .collect();
        // SAFETY: the PIDLs in children are valid for the call.
        return unsafe { folder.GetUIObjectOf(owner, &children, None) };
    }
    // SAFETY: plain COM call on this STA thread.
    let desktop: IShellFolder = unsafe { SHGetDesktopFolder() }?;
    let full: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p.cast_const()).collect();
    // SAFETY: the absolute PIDLs are valid for the call; the desktop takes them as its items.
    unsafe { desktop.GetUIObjectOf(owner, &full, None) }
}

/// The folder a menu for `paths` is for: the folder itself for its background, else the items'
/// folder. NUL-terminated, for [`Session::directory`].
fn menu_directory(paths: &[PathBuf], background: bool) -> Vec<u16> {
    let first = paths
        .first()
        .map_or_else(|| Path::new(""), PathBuf::as_path);
    let folder = if background {
        first
    } else {
        first.parent().unwrap_or(first)
    };
    wide(folder.as_os_str())
}

/// A menu whose entries are already known (one command read on its own, `one.rs`) as this
/// thread's current session: `menu` runs its item like any other menu's.
fn fill_single(
    menu: IContextMenu,
    owner: HWND,
    pidls: Pidls,
    directory: Vec<u16>,
    entries: Vec<ShellMenuEntry>,
) -> Result<ShellMenu, PlatformError> {
    // SAFETY: creates an empty popup menu; Session calls DestroyMenu.
    let hmenu = unsafe { CreatePopupMenu() }?;
    let session = Session {
        id: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
        menu,
        hmenu,
        owner,
        _pidls: pidls,
        directory,
        lazy: Vec::new(),
    };
    let result = ShellMenu {
        session: session.id,
        entries,
        partial: false,
        filling: Vec::new(),
    };
    CURRENT.with(|c| *c.borrow_mut() = Some(session));
    Ok(result)
}

/// The `uFlags` of `QueryContextMenu`: what File Explorer passes always includes `CMF_EXPLORE`.
/// A bare `CMF_NORMAL` (0) is what shell code passes for a double-click or a probe, and some
/// extensions return at once on it, adding nothing (#439). `extended`: Shift was held.
const fn query_flags(extended: bool) -> u32 {
    let flags = CMF_NORMAL | CMF_EXPLORE;
    if extended {
        flags | CMF_EXTENDEDVERBS
    } else {
        flags
    }
}

/// Reads `menu` into a [`Session`] that becomes this thread's current menu, asked for with
/// `flags` ([`query_flags`] for a context menu), leaving the submenus labelled as in `defer` to
/// fill right after ([`Reader::defer`]), and how long it took (all but [`ReadTiming::read_ms`],
/// which the caller knows).
fn fill_timed(
    menu: IContextMenu,
    owner: HWND,
    pidls: Pidls,
    directory: Vec<u16>,
    flags: u32,
    defer: &[String],
) -> Result<(ShellMenu, ReadTiming), PlatformError> {
    // SAFETY: creates an empty popup menu; Session calls DestroyMenu.
    let hmenu = unsafe { CreatePopupMenu() }?;
    let mut session = Session {
        id: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
        menu,
        hmenu,
        owner,
        _pidls: pidls,
        directory,
        lazy: Vec::new(),
    };
    let adding = Instant::now();
    // SAFETY: hmenu is valid; command IDs range over 1..=0x7FFF.
    let hr = unsafe { session.menu.QueryContextMenu(hmenu, 0, 1, 0x7FFF, flags) };
    let add_ms = millis(adding.elapsed());
    if hr.is_err() {
        return Err(windows::core::Error::from(hr).into());
    }
    stuck::phase(|| stuck::Phase::Reading);
    let mut reader = Reader::new(&session.menu, 0);
    reader.defer = defer;
    let entries = reader.read_menu(hmenu, 0);
    session.lazy = reader.lazy;
    let result = ShellMenu {
        session: session.id,
        entries,
        partial: reader.partial,
        filling: reader.filling,
    };
    let timing = ReadTiming {
        read_ms: 0,
        add_ms,
        submenus: reader.slow,
    };
    CURRENT.with(|c| *c.borrow_mut() = Some(session));
    Ok((result, timing))
}

/// One extension's menu: created and initialized the way File Explorer does it for its own
/// menu (the selected items as a data object, or the folder for its empty space, and the key it is
/// registered under), then read like a whole menu.
fn build_handler(
    paths: &[PathBuf],
    background: bool,
    extended: bool,
    handler: &MenuHandler,
    window: HWND,
) -> Result<ShellMenu, PlatformError> {
    if paths.is_empty() {
        return Ok(ShellMenu::default());
    }
    if handler.kind != HandlerKind::Extension {
        return one::build(paths, background, handler, window);
    }
    // Send To with its label known: no need to create Windows' extension at all (#278).
    if !background
        && handler.is_send_to()
        && let Some(label) = one::cached_send_to_label()
    {
        return one::send_to(paths, label, window);
    }
    let pidls = parse_pidls(paths)?;
    let owner = window;
    // Either one, never both: an extension given a folder takes it for the menu of the folder's
    // empty space, or of a drop on it. WinMerge compared it with the items (#1368).
    let (folder, data) = if background {
        (Some(pidls.0[0].cast_const()), None)
    } else {
        (None, Some(items_object(paths, &pidls.0, owner)?))
    };
    let mut steps = timing::Steps::default();
    let init = init_extension(handler, folder, data.as_ref(), &mut steps);
    if init.is_err() {
        timing::report(handler, "menu", &steps);
    }
    let menu: IContextMenu = init?.cast()?;
    // Send To: listed from its folder, not filled by the extension (`one.rs`, #278).
    if !background && handler.is_send_to() {
        let reading = Instant::now();
        let label = one::send_to_label(&menu).unwrap_or_else(|| handler.name.clone());
        steps.query = reading.elapsed();
        timing::report(handler, "menu", &steps);
        return one::send_to(paths, label, owner);
    }
    if background {
        set_background_site(&menu, &paths[0]);
    }
    let filled = fill_timed(
        menu,
        owner,
        pidls,
        menu_directory(paths, background),
        query_flags(extended),
        &[],
    );
    if let Ok((_, read)) = &filled {
        steps.query = Duration::from_millis(read.add_ms);
    }
    timing::report(handler, "menu", &steps);
    filled.map(|(menu, _)| menu)
}

/// One drag-and-drop handler's menu for `paths` let go on `folder`: created and initialized the
/// way File Explorer does it for the menu of a drop with the right button (the folder dropped on,
/// the dropped items as a data object, the key the handler is registered under), then read like
/// a whole menu. The data object is made here from the paths, so the handler gets the items
/// whether Arke dragged them or another program did, after that program's drag is over.
fn build_drop_handler(
    paths: &[PathBuf],
    folder: &Path,
    handler: &MenuHandler,
    window: HWND,
) -> Result<ShellMenu, PlatformError> {
    if paths.is_empty() {
        return Ok(ShellMenu::default());
    }
    // The items first, then the folder; the session keeps them all until the menu goes.
    let mut all = paths.to_vec();
    all.push(folder.to_path_buf());
    let pidls = parse_pidls(&all)?;
    let folder_pidl = pidls.0[paths.len()].cast_const();
    let data: IDataObject = items_object(paths, &pidls.0[..paths.len()], window)?;
    let mut steps = timing::Steps::default();
    let init = init_extension(handler, Some(folder_pidl), Some(&data), &mut steps);
    if init.is_err() {
        timing::report(handler, "drop menu", &steps);
    }
    let menu: IContextMenu = init?.cast()?;
    // A drop menu is asked for with no flags, as the shell's drop target asks for it.
    let filled = fill_timed(
        menu,
        window,
        pidls,
        wide(folder.as_os_str()),
        CMF_NORMAL,
        &[],
    );
    if let Ok((_, read)) = &filled {
        steps.query = Duration::from_millis(read.add_ms);
    }
    timing::report(handler, "drop menu", &steps);
    filled.map(|(menu, _)| menu)
}

/// Creates extension `handler` and initializes it as File Explorer does: with `data` (the selected
/// items), `folder` for its empty space, or both for a drop on it, and the key it is registered
/// under.
fn init_extension(
    handler: &MenuHandler,
    folder: Option<*const ITEMIDLIST>,
    data: Option<&IDataObject>,
    steps: &mut timing::Steps,
) -> Result<IShellExtInit, PlatformError> {
    let clsid_text = wide(&handler.clsid);
    // SAFETY: NUL-terminated.
    let clsid = unsafe { CLSIDFromString(PCWSTR(clsid_text.as_ptr())) }?;
    let creating = Instant::now();
    // SAFETY: plain COM creation on this STA thread.
    let created: windows::core::Result<IShellExtInit> =
        unsafe { CoCreateInstance(&raw const clsid, None, CLSCTX_INPROC_SERVER) };
    steps.create = creating.elapsed();
    let init = created?;
    let initializing = Instant::now();
    let key_name = wide(&handler.key);
    let mut key = HKEY::default();
    // SAFETY: key_name is NUL-terminated; the key is closed by the Owned below.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            PCWSTR(key_name.as_ptr()),
            None,
            KEY_READ,
            &raw mut key,
        )
    }
    .is_ok();
    // SAFETY: RegOpenKeyExW just opened this key for us; Owned closes it once.
    let key = opened.then(|| unsafe { Owned::new(key) });
    // SAFETY: folder and data are valid for the call (the caller holds them); the key only
    // while it is open.
    let initialized = unsafe { init.Initialize(folder, data, key.as_deref().copied()) };
    steps.initialize = initializing.elapsed();
    // Closed right away; extensions that keep the key duplicate it.
    drop(key);
    initialized?;
    Ok(init)
}

/// File Explorer's view is the site of its empty-space menu, and some extensions ask it what the
/// menu is for: Windows' Sharing fills "Give access to" from it and leaves it empty without one.
/// Gives the menu a stand-in view of `folder` (`windows/viewsite.rs`).
fn set_background_site(menu: &IContextMenu, folder: &Path) {
    let Some(site) = crate::windows::viewsite::background_site(folder) else {
        return;
    };
    if let Ok(with_site) = menu.cast::<IObjectWithSite>() {
        // SAFETY: plain COM call on this STA thread; the menu keeps its own reference.
        let set = unsafe { with_site.SetSite(&site) };
        // Logged: the menu works without its site, but Sharing's "Give access to" stays empty.
        if let Err(err) = set {
            log::debug!(
                "no site for the empty-space menu of {}: {err}",
                folder.display()
            );
        }
    }
}

/// Submenu `index` of the current menu `session`, filled now: the extension gets
/// `WM_INITMENUPOPUP` as when File Explorer opens it, then it is read like the rest of the menu.
/// Submenus inside it that are still empty become lazy in turn.
fn fill_lazy(session: u64, index: u32) -> Result<Vec<ShellMenuEntry>, PlatformError> {
    let found = CURRENT.with(|c| {
        let c = c.borrow();
        let s = c.as_ref().filter(|s| s.id == session)?;
        let lazy = *s.lazy.get(index as usize)?;
        Some((s.menu.clone(), lazy, s.lazy.len()))
    });
    let (menu, lazy, known) = found.ok_or(PlatformError::MenuExpired)?;
    // SAFETY: plain check; the menu belongs to the session, which is still current.
    if !unsafe { IsMenu(lazy.hmenu) }.as_bool() {
        return Err(PlatformError::MenuExpired);
    }
    // The current menu is not borrowed meanwhile: messages the extension sends while filling
    // reach it through the window procedure.
    init_submenu(&menu, lazy.hmenu, lazy.pos, true);
    let mut reader = Reader::new(&menu, known);
    let entries = reader.read_menu(lazy.hmenu, lazy.depth);
    CURRENT.with(|c| {
        if let Some(s) = c.borrow_mut().as_mut().filter(|s| s.id == session) {
            s.lazy.extend(reader.lazy);
        }
    });
    Ok(entries)
}

/// Reads a menu into entries, keeping submenus that are still empty for later ([`Lazy`]).
struct Reader<'a> {
    menu: &'a IContextMenu,
    budget: usize,
    /// Empty submenus found, numbered from `first_lazy`.
    lazy: Vec<Lazy>,
    first_lazy: usize,
    /// Something wasn't read in full ([`ShellMenu::partial`]).
    partial: bool,
    /// Submenus left still filling ([`ShellMenu::filling`]).
    filling: Vec<(u32, String)>,
    /// Labels of submenus not asked to fill now: they took a while before, so they are left
    /// to fill right after the menu is in, like one still filling, and the menu doesn't wait on
    /// them (#726). File Explorer fills a submenu only when it opens.
    defer: &'a [String],
    /// Submenus that took [`SLOW_SUBMENU`] or more to fill when asked ([`ReadTiming::submenus`]).
    slow: Vec<(String, u64)>,
}

impl<'a> Reader<'a> {
    const fn new(menu: &'a IContextMenu, first_lazy: usize) -> Self {
        Self {
            menu,
            budget: MAX_ITEMS,
            lazy: Vec::new(),
            first_lazy,
            partial: false,
            filling: Vec::new(),
            defer: &[],
            slow: Vec::new(),
        }
    }

    /// Reads one menu level. Submenus get `WM_INITMENUPOPUP` first, since "Send to",
    /// "Open with" and others fill their content only then.
    fn read_menu(&mut self, hmenu: HMENU, depth: usize) -> Vec<ShellMenuEntry> {
        // SAFETY: hmenu is a valid menu.
        let count = unsafe { GetMenuItemCount(Some(hmenu)) };
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for pos in 0..u32::try_from(count).unwrap_or(0) {
            if self.budget == 0 {
                self.partial = true;
                break;
            }
            let Some(entry) = self.read_item(hmenu, pos, depth) else {
                continue;
            };
            // Extensions that refill a submenu can add the same command twice; keep one.
            if let ShellMenuEntry::Item { id, .. } = &entry
                && !seen.insert(*id)
            {
                continue;
            }
            self.budget -= 1;
            out.push(entry);
        }
        tidy_separators(out)
    }

    fn read_item(&mut self, hmenu: HMENU, pos: u32, depth: usize) -> Option<ShellMenuEntry> {
        let menu = self.menu;
        let mut info = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE
                | MIIM_STATE
                | MIIM_ID
                | MIIM_SUBMENU
                | MIIM_STRING
                | MIIM_BITMAP
                | MIIM_CHECKMARKS,
            ..Default::default()
        };
        // First call only asks for the string length.
        // SAFETY: info.cbSize is set; with a null dwTypeData only cch is returned.
        unsafe { GetMenuItemInfoW(hmenu, pos, true, &raw mut info) }.ok()?;
        if info.fType.0 & MFT_SEPARATOR.0 != 0 {
            return Some(ShellMenuEntry::Separator);
        }
        if info.fType.0 & MFT_BITMAP.0 != 0 {
            return None;
        }
        let mut text = vec![0u16; info.cch as usize + 1];
        info.dwTypeData = PWSTR(text.as_mut_ptr());
        info.cch += 1;
        // SAFETY: text has room for cch u16s including the NUL.
        unsafe { GetMenuItemInfoW(hmenu, pos, true, &raw mut info) }.ok()?;
        let len = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        let (label, access) = read_label(&String::from_utf16_lossy(&text[..len]));
        // Owner-draw items without text can't be read; skip them.
        if label.is_empty() {
            return None;
        }
        let enabled = info.fState.0 & MFS_DISABLED.0 == 0;
        let icon = item_icon(info.hbmpItem).or_else(|| item_icon(info.hbmpUnchecked));
        if !info.hSubMenu.is_invalid() {
            if depth + 1 >= MAX_DEPTH {
                return None;
            }
            // "Send to" is listed by Arke itself, beside this menu (`one.rs`): not waited for
            // here, where it took 0.7 to 1.6 s to fill and was often cut short. Kept to fill
            // when it opens, should that list not be there (#278).
            let send_to = one::cached_send_to_label().is_some_and(|l| l == label);
            // Nor is any other submenu still filling: the menu comes now, and it is filled
            // right after (`filling`), so no extension holds the whole menu up (#278). One that
            // took a while to fill before isn't even asked now: it is filled right after too
            // (#726).
            let deferred = !send_to && self.defer.contains(&label);
            let asked = Instant::now();
            let settled = send_to
                || !deferred && {
                    stuck::phase(|| stuck::Phase::Submenu(label.clone()));
                    let settled = init_submenu(menu, info.hSubMenu, pos, false);
                    stuck::phase(|| stuck::Phase::Reading);
                    settled
                };
            let took = asked.elapsed();
            if !send_to && !deferred && took >= SLOW_SUBMENU {
                self.slow.push((label.clone(), millis(took)));
            }
            self.partial |= !settled;
            let children = if send_to || !settled {
                Vec::new()
            } else {
                self.read_menu(info.hSubMenu, depth + 1)
            };
            // Items there that can't be read (owner-drawn, bitmaps, submenus past the depth
            // limit) leave nothing to show, now or later: dropped. Only a submenu with no items
            // at all is one its extension fills on opening.
            if children.is_empty()
                && settled
                && !send_to
                && !keeps_for_opening(item_count(info.hSubMenu))
            {
                return None;
            }
            // Left to fill when it opens: not read yet (Send To aside, read on its own).
            self.partial |= children.is_empty() && !send_to;
            let lazy = children.is_empty().then(|| {
                self.lazy.push(Lazy {
                    hmenu: info.hSubMenu,
                    pos,
                    depth: depth + 1,
                });
                u32::try_from(self.first_lazy + self.lazy.len() - 1).unwrap_or(u32::MAX)
            });
            if let Some(index) = lazy.filter(|_| !settled && !send_to) {
                self.filling.push((index, label.clone()));
            }
            return Some(ShellMenuEntry::Submenu {
                label,
                access,
                enabled,
                icon,
                children,
                lazy,
            });
        }
        Some(ShellMenuEntry::Item {
            id: info.wID,
            verb: item_verb(menu, info.wID),
            label,
            access,
            enabled,
            checked: info.fState.0 & MFS_CHECKED.0 != 0,
            default: info.fState.0 & MFS_DEFAULT.0 != 0,
            icon,
        })
    }
}

/// Canonical verb ("open", "copy", "delete", ...) used to spot items that duplicate Arke's
/// own menu. Many extension items have none.
fn item_verb(menu: &IContextMenu, id: u32) -> Option<String> {
    let offset = (id as usize).checked_sub(1)?;
    let mut buf = [0u16; 64];
    // SAFETY: with GCS_VERBW pszname is a buffer of cchmax u16s; offset is the command ID
    // minus the idCmdFirst passed to QueryContextMenu.
    unsafe {
        menu.GetCommandString(
            offset,
            GCS_VERBW,
            None,
            PSTR(buf.as_mut_ptr().cast()),
            buf.len() as u32,
        )
    }
    .ok()?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let verb = String::from_utf16_lossy(&buf[..len]);
    (!verb.is_empty()).then_some(verb)
}

/// Lets the extension fill a submenu (`WM_INITMENUPOPUP`: wParam is the submenu, low word
/// of lParam its position in the parent). "Send to" fills in the background and shows a
/// blank placeholder until ready, so pump messages and ask again. The first fill takes
/// about 0.7 s, later ones are near instant; the wait is capped at about 1.5 s.
///
/// While the whole menu is read (`opening` false), nothing is waited for: a submenu its extension
/// left with no items at all (not even a placeholder) is kept and asked again when the user opens
/// it ([`fill_lazy`], `opening` true); Windows' Sharing did that to "Give access to" on a
/// folder's empty space, which held that menu up for the whole 1.5 s. One still filling (a
/// placeholder, no text yet) is left too, and filled right after the menu is in (#278): any
/// extension doing that held the whole menu up the same way.
///
/// Returns whether the submenu settled: false when it is still filling (not waited for, the
/// wait ran out, or it gave way to a command).
fn init_submenu(menu: &IContextMenu, submenu: HMENU, pos: u32, opening: bool) -> bool {
    let lparam = LPARAM(isize::try_from(pos).unwrap_or_default());
    let init = || {
        let _ = forward_menu_msg(menu, WM_INITMENUPOPUP, WPARAM(submenu.0 as usize), lparam);
    };
    init();
    if has_text(submenu) {
        return true;
    }
    if !opening {
        return item_count(submenu) <= 0;
    }
    // Slow submenus like "Send to" fill gradually; done once the item count is stable for a
    // few rounds. Only these get the message again (they refill fully each time).
    let mut last = -1;
    let mut stable = 0;
    for round in 0..INIT_TRIES {
        // A command picked (or the menu closed) meanwhile goes first; this fill ends with what
        // is there.
        if opening && urgent_waiting() {
            return false;
        }
        pump_messages();
        std::thread::sleep(Duration::from_millis(30));
        init();
        if !has_text(submenu) {
            // Opened and still without a single item: not much longer.
            if opening && round + 1 >= EMPTY_TRIES && item_count(submenu) <= 0 {
                return false;
            }
            continue;
        }
        let count = item_count(submenu);
        if count == last {
            stable += 1;
            if stable >= 3 {
                return true;
            }
        } else {
            last = count;
            stable = 0;
        }
    }
    false
}

/// Items in `hmenu`, of any kind (-1 if it isn't a menu).
fn item_count(hmenu: HMENU) -> i32 {
    // SAFETY: plain query; an invalid handle answers -1.
    unsafe { GetMenuItemCount(Some(hmenu)) }
}

/// Whether a submenu holding `count` items, none of them readable, is one its extension fills
/// only when it opens: it has no items at all (`GetMenuItemCount` 0). One with items Arke can't
/// read (owner-drawn, bitmaps, deeper than it goes) stays that way.
const fn keeps_for_opening(count: i32) -> bool {
    count == 0
}

/// Whether the menu has any item with text, or a submenu.
fn has_text(hmenu: HMENU) -> bool {
    // SAFETY: hmenu is a valid menu.
    let count = unsafe { GetMenuItemCount(Some(hmenu)) };
    (0..u32::try_from(count).unwrap_or(0)).any(|pos| {
        let mut info = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE | MIIM_STRING | MIIM_SUBMENU,
            ..Default::default()
        };
        // SAFETY: only queries the string length (dwTypeData is null).
        unsafe { GetMenuItemInfoW(hmenu, pos, true, &raw mut info) }.is_ok()
            && info.fType.0 & MFT_SEPARATOR.0 == 0
            && (info.cch > 0 || !info.hSubMenu.is_invalid())
    })
}

/// Item bitmap. `HBMMENU_*` values (1..=11, -1) are system icon IDs, not real bitmaps.
fn item_icon(bitmap: HBITMAP) -> Option<arke_core::thumbs::Thumbnail> {
    let raw = bitmap.0 as isize;
    if (-1..=11).contains(&raw) {
        return None;
    }
    crate::windows::icons::bitmap_pixels(bitmap)
}

/// The label and its access key from Windows' menu text: `&Open` is "Open" with key O,
/// `開啟(&O)` is "開啟" with key O written after it, `&&` is a literal `&`, and the shortcut text
/// after a tab goes. A marker on something that isn't a letter or digit gives no key.
pub(crate) fn parse_label(raw: &str) -> (String, Option<Access>) {
    let text = raw.split('\t').next().unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    let mut key: Option<(char, usize)> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('&') => {
                out.push('&');
                chars.next();
            }
            // Only the first marker counts, as in Windows.
            Some(next) if key.is_none() && next.is_alphanumeric() => key = Some((next, out.len())),
            _ => {}
        }
    }
    let start = out.len() - out.trim_start().len();
    let body = out.trim();
    // CJK menus write the key after the text, as "Open(&O)": the key is the one in parentheses.
    if let Some((head, _)) = key_suffix(body)
        && let Some((c, at)) = key
        && at == start + head.len() + 1
    {
        let access = Access { key: c, at: None };
        return (head.trim_end().to_owned(), Some(access));
    }
    let access = key.and_then(|(key, at)| {
        let at = at.checked_sub(start).filter(|at| *at < body.len())?;
        Some(Access { key, at: Some(at) })
    });
    (body.to_owned(), access)
}

/// `Head(K)` with a single letter or digit between the parentheses.
fn key_suffix(text: &str) -> Option<(&str, char)> {
    let (head, key) = text.strip_suffix(')')?.rsplit_once('(')?;
    let mut chars = key.chars();
    let c = chars.next()?;
    (chars.next().is_none() && c.is_ascii_alphanumeric()).then_some((head, c))
}

/// [`parse_label`] for a label read from Windows, where a CJK menu may also write the key after
/// the text without marking it (`Open(O)`): that is dropped too, as the label is the text only.
pub(crate) fn read_label(raw: &str) -> (String, Option<Access>) {
    let (label, access) = parse_label(raw);
    if access.is_some_and(|a| a.at.is_none()) {
        return (label, access);
    }
    match key_suffix(&label) {
        Some((head, _)) => {
            let head = head.trim_end().to_owned();
            let access = access.filter(|a| a.at.is_some_and(|at| at < head.len()));
            (head, access)
        }
        None => (label, access),
    }
}

/// Menu text without access-key markers (`&O`, `(&O)`) or the shortcut text after a tab.
pub(crate) fn clean_label(raw: &str) -> String {
    read_label(raw).0
}

/// Whether Windows is set to always underline access keys (Settings > Accessibility > Keyboard,
/// `SPI_GETKEYBOARDCUES`). Reads one system parameter: asked once as a menu opens.
pub fn keyboard_cues_always() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETKEYBOARDCUES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    // Tests (the app's too) draw menus the same on every machine.
    if cfg!(any(test, feature = "test-support")) {
        return false;
    }
    let mut on = windows::core::BOOL::from(false);
    // SAFETY: on is a correctly sized out param.
    let asked = unsafe {
        SystemParametersInfoW(
            SPI_GETKEYBOARDCUES,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    asked.is_ok() && on.as_bool()
}

fn invoke_in(
    session: &Session,
    id: u32,
    client_point: (i32, i32),
    owner: Option<WindowRef>,
) -> Result<(), PlatformError> {
    let owner = owner.map_or(session.owner, |h| HWND(h.raw() as *mut _));
    let mut pt = POINT {
        x: client_point.0,
        y: client_point.1,
    };
    // Ignored: the point only says where a command may put its window, and it fails only for a
    // window that is gone.
    // SAFETY: owner is the Arke window or this thread's hidden window; pt is a valid in/out pointer.
    let _ = unsafe { ClientToScreen(owner, &raw mut pt) };
    let Some(verb) = (id as usize).checked_sub(1) else {
        return Ok(());
    };
    let info = CMINVOKECOMMANDINFOEX {
        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
        hwnd: owner,
        // MAKEINTRESOURCE: the low word is the command offset (IDs start at 1 in QueryContextMenu).
        lpVerb: PCSTR(verb as *const u8),
        lpVerbW: PCWSTR(verb as *const u16),
        lpDirectoryW: PCWSTR(session.directory.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: pt,
        ..Default::default()
    };
    // SAFETY: info is a fully initialized CMINVOKECOMMANDINFOEX with correct cbSize, which may
    // be passed as CMINVOKECOMMANDINFO.
    unsafe {
        session
            .menu
            .InvokeCommand((&raw const info).cast::<CMINVOKECOMMANDINFO>())
    }
    .map_err(PlatformError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Extensions that return on a bare `CMF_NORMAL` (FastCopy's does) must still be asked for
    /// their items: the flags always carry what File Explorer's do (#439).
    #[test]
    fn query_flags_are_never_bare_normal() {
        assert_ne!(query_flags(false), CMF_NORMAL);
        assert_ne!(query_flags(true), CMF_NORMAL);
        assert_ne!(query_flags(false) & CMF_EXPLORE, 0);
        assert_eq!(query_flags(false) & CMF_EXTENDEDVERBS, 0);
        assert_ne!(query_flags(true) & CMF_EXTENDEDVERBS, 0);
    }

    /// #278: once the menu host knows "Send to" (it lists it itself), reading the whole Windows
    /// menu doesn't wait for Windows' own to fill: it is left to fill when opened. Prints how
    /// long the whole menu took both ways.
    #[test]
    #[ignore = "reads this machine's Windows menu; run by hand"]
    #[expect(
        clippy::print_stderr,
        reason = "a by-hand measurement prints what it found"
    )]
    fn the_whole_menu_doesnt_wait_for_send_to() {
        let tmp_dir = crate::windows::long_tempdir("arke-whole-sendto-");
        let file = tmp_dir.path().join("sendto.txt");
        std::fs::write(&file, "x").unwrap();
        let read = || {
            let started = std::time::Instant::now();
            let menu = query(std::slice::from_ref(&file), false, false).unwrap();
            let took = started.elapsed();
            release(menu.session);
            (menu, took)
        };
        let (_, cold) = read();
        let (before, waited) = read();
        warm_send_to(&file);
        let label = one::cached_send_to_label().expect("Send To's label");
        let (after, took) = read();
        let send_to = |menu: &ShellMenu| {
            menu.entries.iter().find_map(|e| match e {
                ShellMenuEntry::Submenu {
                    label: l,
                    children,
                    lazy,
                    ..
                } if *l == label => Some((children.len(), lazy.is_some())),
                _ => None,
            })
        };
        eprintln!(
            "cold {cold:?}; waiting for Send To {waited:?} {:?}; not waiting {took:?} {:?}",
            send_to(&before),
            send_to(&after)
        );
        let names: Vec<String> = before
            .entries
            .iter()
            .find_map(|e| match e {
                ShellMenuEntry::Submenu {
                    label: l, children, ..
                } if *l == label => Some(
                    children
                        .iter()
                        .map(|c| match c {
                            ShellMenuEntry::Item { label, verb, .. } => {
                                format!("{label} [{verb:?}]")
                            }
                            ShellMenuEntry::Submenu { label, .. } => format!("{label} ›"),
                            ShellMenuEntry::Separator => "---".into(),
                        })
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        eprintln!("Windows' own: {names:?}");
        assert_eq!(send_to(&after), Some((0, true)));
    }

    /// Prints this machine's Windows menu for a folder's empty space, a folder and a file, with
    /// each row's verb, a submenu's own included. Runs nothing. By hand:
    /// `cargo nextest run --workspace --run-ignored only --no-capture prints_the_menu_with_verbs`.
    #[test]
    #[ignore = "loads this machine's shell extensions; run by hand"]
    #[expect(clippy::print_stdout, reason = "a report printed for a run by hand")]
    fn prints_the_menu_with_verbs() {
        fn print(entries: &[ShellMenuEntry], depth: usize) {
            for e in entries {
                let pad = "  ".repeat(depth);
                match e {
                    ShellMenuEntry::Item { label, verb, .. } => println!("{pad}{label} {verb:?}"),
                    ShellMenuEntry::Submenu {
                        label,
                        children,
                        lazy,
                        ..
                    } => {
                        println!("{pad}{label} › lazy {lazy:?}");
                        print(children, depth + 1);
                    }
                    ShellMenuEntry::Separator => println!("{pad}---"),
                }
            }
        }
        let tmp_dir = crate::windows::long_tempdir("arke-verbs-");
        let dir = tmp_dir.path().to_path_buf();
        let file = dir.join("verbs.txt");
        std::fs::write(&file, "x").unwrap();
        for (name, path, background) in [
            ("empty space", &dir, true),
            ("folder", &dir, false),
            ("file", &file, false),
        ] {
            println!("== {name}");
            let menu = query(std::slice::from_ref(path), background, false).unwrap();
            print(&menu.entries, 0);
            release(menu.session);
        }
    }

    /// A folder background's command registered only for backgrounds (`Directory\Background\shell`,
    /// like Everything's "Search Everything...") runs (#184). Needs such a command:
    /// `ARKE_BG_VERB=<part of its label> cargo nextest run -p arke-app --run-ignored only background_only`.
    #[test]
    #[ignore = "needs a background-only shell command installed"]
    fn background_only_commands_run() {
        fn find(entries: &[ShellMenuEntry], part: &str) -> Option<(u32, String)> {
            entries.iter().find_map(|e| match e {
                ShellMenuEntry::Item { id, label, .. } if label.contains(part) => {
                    Some((*id, label.clone()))
                }
                ShellMenuEntry::Submenu { children, .. } => find(children, part),
                _ => None,
            })
        }
        let part = std::env::var("ARKE_BG_VERB").unwrap_or_else(|_| "Everything".into());
        let tmp_dir = tempfile::tempdir().unwrap();
        let folder = tmp_dir.path().to_path_buf();
        let menu = query(std::slice::from_ref(&folder), true, false).unwrap();
        let (id, label) = find(&menu.entries, &part).expect("the command is in the menu");
        let result = invoke(menu.session, id, (0, 0), None);
        assert!(result.is_ok(), "{label}: {result:?}");
    }

    /// On this machine: Windows' Sharing submenu ("Give access to") lists its items on a folder
    /// and on the folder's empty space, as in File Explorer (on empty space it used to be dropped,
    /// after holding the menu up for 1.5 s). Submenus still empty when read are filled as if
    /// opened. Prints both menus; runs nothing. By hand:
    /// `cargo nextest run -p arke-app --run-ignored only --no-capture give_access_to_lists_its_items`.
    #[test]
    #[ignore = "loads this machine's shell extensions; run by hand"]
    #[expect(clippy::print_stdout, reason = "a report printed for a run by hand")]
    fn give_access_to_lists_its_items() {
        /// The entries as text, submenus with their items (filled now when filled on opening).
        fn tree(session: u64, entries: &[ShellMenuEntry]) -> Vec<String> {
            entries
                .iter()
                .map(|e| match e {
                    ShellMenuEntry::Item { label, .. } => label.clone(),
                    ShellMenuEntry::Submenu {
                        label,
                        children,
                        lazy,
                        ..
                    } => {
                        let (children, how) = match lazy {
                            Some(index) => (
                                fill_submenu(session, *index).unwrap_or_default(),
                                " (filled on opening)",
                            ),
                            None => (children.clone(), ""),
                        };
                        format!("{label} ›{how} {:?}", tree(session, &children))
                    }
                    ShellMenuEntry::Separator => "-".into(),
                })
                .collect()
        }
        let tmp_dir = tempfile::tempdir().unwrap();
        let dir = tmp_dir.path().to_path_buf();
        // The submenu's name, from the Sharing extension's own menu for the folder.
        let sharing = crate::windows::menu_parts::handlers(std::slice::from_ref(&dir), false)
            .into_iter()
            .find(|h| {
                h.clsid
                    .eq_ignore_ascii_case("{f81e9010-6ea4-11ce-a7ff-00aa003ca9f6}")
            });
        let Some(sharing) = sharing else {
            println!("Sharing isn't registered here");
            return;
        };
        let own = query_handler(std::slice::from_ref(&dir), false, false, &sharing, 1).unwrap();
        let name = own
            .entries
            .iter()
            .find_map(|e| match e {
                ShellMenuEntry::Submenu { label, .. } => Some(label.clone()),
                _ => None,
            })
            .expect("Sharing's submenu");
        release(own.session);
        for (what, background) in [("folder", false), ("background", true)] {
            let started = std::time::Instant::now();
            let menu = query(std::slice::from_ref(&dir), background, false).unwrap();
            let read = started.elapsed().as_millis();
            let lines = tree(menu.session, &menu.entries);
            println!("{what}: read in {read} ms");
            for line in &lines {
                println!("  {line}");
            }
            let give = lines
                .iter()
                .find(|l| l.starts_with(&format!("{name} ›")))
                .unwrap_or_else(|| panic!("{what}: no {name}"));
            assert!(!give.ends_with("[]"), "{what}: {give}");
            release(menu.session);
        }
    }

    /// #413: items from two folders (search results) get one Windows menu with the commands for
    /// both, as File Explorer's search results do.
    #[test]
    #[ignore = "reads this machine's Windows menu; run by hand"]
    fn items_from_two_folders_get_one_menu() {
        let tmp_dir = crate::windows::long_tempdir("arke-two-folders-");
        let base = tmp_dir.path().to_path_buf();
        let files: Vec<PathBuf> = ["a", "b"]
            .iter()
            .map(|dir| {
                let dir = base.join(dir);
                std::fs::create_dir_all(&dir).unwrap();
                // The same name in both, as search results often have.
                let file = dir.join("arke-item.txt");
                std::fs::write(&file, "x").unwrap();
                file
            })
            .collect();
        let menu = query(&files, false, false);
        let menu = menu.expect("a menu for both items");
        let verbs: Vec<String> = menu
            .entries
            .iter()
            .filter_map(|e| match e {
                ShellMenuEntry::Item { verb, .. } => verb.clone(),
                _ => None,
            })
            .collect();
        release(menu.session);
        assert!(
            verbs.iter().any(|v| v.eq_ignore_ascii_case("properties")),
            "{verbs:?}"
        );
    }

    #[test]
    fn cleans_menu_labels() {
        assert_eq!(clean_label("&Open"), "Open");
        // zh-TW labels put the access key in parentheses after the text.
        assert_eq!(clean_label("開啟(&O)"), "開啟");
        assert_eq!(clean_label("傳送到(&N)"), "傳送到");
        // zh-CN uses the same style.
        assert_eq!(clean_label("打开(&O)"), "打开");
        assert_eq!(clean_label("发送到(&N)"), "发送到");
        assert_eq!(clean_label("Tom && Jerry"), "Tom & Jerry");
        assert_eq!(clean_label("Copy\tCtrl+C"), "Copy");
        assert_eq!(clean_label("7-Zip"), "7-Zip");
        assert_eq!(clean_label("Version (2)"), "Version");
        assert_eq!(clean_label("Size (MB)"), "Size (MB)");
    }

    /// The label and `(key, offset)`, the offset being `None` for the CJK form.
    fn parsed(raw: &str) -> (String, Option<(char, Option<usize>)>) {
        let (label, access) = parse_label(raw);
        (label, access.map(|a| (a.key, a.at)))
    }

    #[test]
    fn keeps_the_access_key_apart_from_the_label() {
        assert_eq!(parsed("&Open"), ("Open".into(), Some(('O', Some(0)))));
        assert_eq!(parsed("Cop&y"), ("Copy".into(), Some(('y', Some(3)))));
        assert_eq!(parsed("Save &1"), ("Save 1".into(), Some(('1', Some(5)))));
        // The CJK form keeps the key in parentheses after the text, as Windows draws it.
        assert_eq!(parsed("開啟(&O)"), ("開啟".into(), Some(('O', None))));
        assert_eq!(parsed("发送到(&N)"), ("发送到".into(), Some(('N', None))));
        // A key in the middle of a label that also ends in a parenthesized letter.
        assert_eq!(
            parsed("&Tools (x)"),
            ("Tools (x)".into(), Some(('T', Some(0))))
        );
    }

    #[test]
    fn a_literal_ampersand_or_no_marker_gives_no_key() {
        assert_eq!(parsed("Tom && Jerry"), ("Tom & Jerry".into(), None));
        assert_eq!(parsed("Open"), ("Open".into(), None));
        // A marker on something that isn't a letter or digit.
        assert_eq!(parsed("100&%"), ("100%".into(), None));
        assert_eq!(parsed("Ends with &"), ("Ends with".into(), None));
        // `&&` first, then the real marker.
        assert_eq!(parsed("A && &B"), ("A & B".into(), Some(('B', Some(4)))));
    }

    #[test]
    fn the_shortcut_after_a_tab_and_stray_spaces_leave_the_key_in_place() {
        assert_eq!(
            parsed("Cop&y\tCtrl+C"),
            ("Copy".into(), Some(('y', Some(3))))
        );
        assert_eq!(parsed("  &Open  "), ("Open".into(), Some(('O', Some(0)))));
        // Only the first marker counts.
        assert_eq!(
            parsed("&Open &With"),
            ("Open With".into(), Some(('O', Some(0))))
        );
        // Read from Windows, an unmarked trailing "(N)" is still dropped (as before), key or not.
        assert_eq!(read_label("開啟(O)"), ("開啟".into(), None));
        assert_eq!(read_label("Version (2)"), ("Version".into(), None));
        assert_eq!(
            read_label("&Open (2)"),
            ("Open".into(), parse_label("&Open").1)
        );
    }

    #[test]
    fn a_key_is_matched_without_regard_to_case() {
        let (_, access) = parse_label("Cu&t");
        let access = access.expect("a key");
        assert!(access.matches('t') && access.matches('T'));
        assert!(!access.matches('c'));
    }

    #[test]
    fn tidies_separators() {
        let item = |id| ShellMenuEntry::Item {
            id,
            verb: None,
            label: "x".into(),
            access: None,
            enabled: true,
            checked: false,
            default: false,
            icon: None,
        };
        let out = tidy_separators(vec![
            ShellMenuEntry::Separator,
            item(1),
            ShellMenuEntry::Separator,
            ShellMenuEntry::Separator,
            item(2),
            ShellMenuEntry::Separator,
        ]);
        let shape: Vec<bool> = out
            .iter()
            .map(|e| matches!(e, ShellMenuEntry::Separator))
            .collect();
        assert_eq!(shape, [false, true, false]);
    }

    /// Reads the context menu of the built-in notepad.exe without invoking anything.
    #[test]
    fn reads_a_real_shell_menu() {
        let windir = std::env::var("windir").unwrap_or_else(|_| r"C:\Windows".into());
        let path = PathBuf::from(windir).join(r"System32\notepad.exe");
        let menu = query(&[path], false, false).expect("read the menu");
        assert!(!menu.entries.is_empty());
        let labels: Vec<&str> = menu
            .entries
            .iter()
            .filter_map(|e| match e {
                ShellMenuEntry::Item { label, .. } | ShellMenuEntry::Submenu { label, .. } => {
                    Some(label.as_str())
                }
                ShellMenuEntry::Separator => None,
            })
            .collect();
        assert!(
            labels.iter().all(|l| !l.contains('&')),
            "access key markers must be removed: {labels:?}"
        );
        release(menu.session);
    }

    #[expect(
        clippy::inline_always,
        clippy::ref_as_ptr,
        reason = "code generated by windows' implement macro"
    )]
    mod stub {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::Shell::{
            CMINVOKECOMMANDINFO, IContextMenu, IContextMenu_Impl, IContextMenu2, IContextMenu2_Impl,
        };
        use windows::Win32::UI::WindowsAndMessaging::HMENU;
        use windows::core::{HRESULT, PSTR};

        /// A context menu that adds nothing, standing for an extension around hand-built menus.
        #[windows::core::implement(IContextMenu)]
        pub(super) struct Stub;

        impl IContextMenu_Impl for Stub_Impl {
            fn QueryContextMenu(&self, _: HMENU, _: u32, _: u32, _: u32, _: u32) -> HRESULT {
                HRESULT(0)
            }
            fn InvokeCommand(&self, _: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
                Ok(())
            }
            fn GetCommandString(
                &self,
                _: usize,
                _: u32,
                _: *const u32,
                _: PSTR,
                _: u32,
            ) -> windows::core::Result<()> {
                Err(windows::Win32::Foundation::E_NOTIMPL.into())
            }
        }

        /// A context menu whose submenus take a while to fill when asked, as "Open with" can
        /// (#726).
        #[windows::core::implement(IContextMenu2)]
        pub(super) struct SlowToFill;

        impl IContextMenu_Impl for SlowToFill_Impl {
            fn QueryContextMenu(&self, _: HMENU, _: u32, _: u32, _: u32, _: u32) -> HRESULT {
                HRESULT(0)
            }
            fn InvokeCommand(&self, _: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
                Ok(())
            }
            fn GetCommandString(
                &self,
                _: usize,
                _: u32,
                _: *const u32,
                _: PSTR,
                _: u32,
            ) -> windows::core::Result<()> {
                Err(windows::Win32::Foundation::E_NOTIMPL.into())
            }
        }

        impl IContextMenu2_Impl for SlowToFill_Impl {
            fn HandleMenuMsg(&self, _: u32, _: WPARAM, _: LPARAM) -> windows::core::Result<()> {
                std::thread::sleep(super::SLOW_TO_FILL);
                Ok(())
            }
        }
    }
    use stub::{SlowToFill, Stub};

    /// An extension that only notes what it is initialized with, made by this process.
    #[expect(
        clippy::inline_always,
        clippy::ref_as_ptr,
        reason = "code generated by windows' implement macro"
    )]
    mod noting {
        use std::cell::RefCell;
        use std::path::PathBuf;

        use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl, IDataObject};
        use windows::Win32::System::Registry::HKEY;
        use windows::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows::Win32::UI::Shell::{
            CMINVOKECOMMANDINFO, IContextMenu, IContextMenu_Impl, IShellExtInit,
            IShellExtInit_Impl, SHGetPathFromIDListEx,
        };
        use windows::Win32::UI::WindowsAndMessaging::HMENU;
        use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface, PSTR, Ref};

        thread_local! {
            /// The folder it was given, and whether it was given items.
            pub(super) static GIVEN: RefCell<Vec<(Option<PathBuf>, bool)>> = const { RefCell::new(Vec::new()) };
        }

        #[windows::core::implement(IShellExtInit, IContextMenu)]
        struct Noting;

        impl IShellExtInit_Impl for Noting_Impl {
            fn Initialize(
                &self,
                folder: *const ITEMIDLIST,
                items: Ref<IDataObject>,
                _: HKEY,
            ) -> windows::core::Result<()> {
                let folder = (!folder.is_null()).then(|| {
                    let mut path = [0u16; 1024];
                    // SAFETY: a valid absolute ID list, and a buffer of that many units.
                    let _ = unsafe {
                        SHGetPathFromIDListEx(
                            folder,
                            &mut path,
                            windows::Win32::UI::Shell::GPFIDL_DEFAULT,
                        )
                    };
                    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
                    PathBuf::from(String::from_utf16_lossy(&path[..end]))
                });
                GIVEN.with(|given| given.borrow_mut().push((folder, items.is_some())));
                Ok(())
            }
        }

        impl IContextMenu_Impl for Noting_Impl {
            fn QueryContextMenu(&self, _: HMENU, _: u32, _: u32, _: u32, _: u32) -> HRESULT {
                HRESULT(0)
            }
            fn InvokeCommand(&self, _: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
                Ok(())
            }
            fn GetCommandString(
                &self,
                _: usize,
                _: u32,
                _: *const u32,
                _: PSTR,
                _: u32,
            ) -> windows::core::Result<()> {
                Err(windows::Win32::Foundation::E_NOTIMPL.into())
            }
        }

        #[windows::core::implement(IClassFactory)]
        pub(super) struct Factory;

        impl IClassFactory_Impl for Factory_Impl {
            fn CreateInstance(
                &self,
                _: Ref<IUnknown>,
                iid: *const GUID,
                object: *mut *mut core::ffi::c_void,
            ) -> windows::core::Result<()> {
                let made: IUnknown = Noting.into();
                // SAFETY: COM's own pointers for this call.
                unsafe { made.query(iid, object) }.ok()
            }
            fn LockServer(&self, _: BOOL) -> windows::core::Result<()> {
                Ok(())
            }
        }
    }

    /// An extension's own menu is initialized as File Explorer does it: with the selected items and
    /// no folder, with the folder alone for its empty space, with both for a drop. Given the folder
    /// with the items, WinMerge compared three folders for two selected ones (#1368).
    #[test]
    fn an_extension_gets_the_folder_only_for_its_empty_space_or_a_drop() {
        use windows::Win32::System::Com::{
            CoRegisterClassObject, CoRevokeClassObject, IClassFactory, REGCLS_MULTIPLEUSE,
        };
        let class = windows::core::GUID::from_u128(0x5c2a7c11_7d5e_4b7b_9c55_0a1b2c3d4e5f);
        let handler = MenuHandler {
            key: "Directory".to_owned(),
            clsid: format!("{{{class:?}}}"),
            name: "noting".to_owned(),
            kind: HandlerKind::Extension,
            parent: None,
        };
        let tmp = crate::windows::long_tempdir("arke-ext-init-");
        let dir = tmp.path().to_path_buf();
        let items = [dir.join("one"), dir.join("two")];
        for item in &items {
            std::fs::create_dir(item).unwrap();
        }
        let given = std::thread::spawn(move || {
            // SAFETY: per-thread init, paired with OleUninitialize via OleGuard.
            unsafe { OleInitialize(None) }.unwrap();
            let _ole = OleGuard;
            let factory: IClassFactory = noting::Factory.into();
            // SAFETY: the factory lives until it is revoked below, on this thread.
            let registered = unsafe {
                CoRegisterClassObject(
                    &raw const class,
                    &factory,
                    CLSCTX_INPROC_SERVER,
                    REGCLS_MULTIPLEUSE,
                )
            }
            .unwrap();
            let none = HWND::default();
            build_handler(&items, false, false, &handler, none).unwrap();
            build_handler(std::slice::from_ref(&dir), true, false, &handler, none).unwrap();
            build_drop_handler(&items, &dir, &handler, none).unwrap();
            CURRENT.with(|c| c.borrow_mut().take());
            // SAFETY: what was registered above.
            unsafe { CoRevokeClassObject(registered) }.unwrap();
            (dir, noting::GIVEN.with(|given| given.borrow().clone()))
        })
        .join()
        .unwrap();
        let (dir, given) = given;
        assert_eq!(
            given,
            [(None, true), (Some(dir.clone()), false), (Some(dir), true)]
        );
    }

    /// How long [`SlowToFill`] takes to fill a submenu.
    const SLOW_TO_FILL: Duration = Duration::from_millis(150);

    /// A submenu that takes a while to fill when asked is named in the timing; once it is known
    /// (`defer`), the whole menu no longer asks it: it comes empty, to fill right after the menu
    /// is in, and the read doesn't wait on it (#726).
    #[test]
    fn a_submenu_slow_to_fill_is_named_then_left_for_after_the_menu() {
        use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_STRING};
        let menu: IContextMenu2 = SlowToFill.into();
        let menu: IContextMenu = menu.cast().unwrap();
        // SAFETY: made here; Owned destroys it, its submenus too, once.
        let top = unsafe { Owned::new(popup()) };
        let sub = add_submenu(*top, w!("Open with"));
        // SAFETY: valid menu; the text is static.
        unsafe { AppendMenuW(sub, MF_STRING, 7, w!("Notepad")) }.unwrap();

        // Asked, and waited for: read with its item, and named as slow.
        let mut reader = Reader::new(&menu, 0);
        let entries = reader.read_menu(*top, 0);
        assert!(
            matches!(
                &entries[..],
                [ShellMenuEntry::Submenu { children, lazy: None, .. }] if children.len() == 1
            ),
            "{entries:?}"
        );
        assert!(reader.filling.is_empty());
        assert_eq!(reader.slow.len(), 1, "{:?}", reader.slow);
        assert_eq!(reader.slow[0].0, "Open with");
        assert!(reader.slow[0].1 >= 100, "{:?}", reader.slow);

        // Known to be slow: not asked, left to fill right after.
        let defer = ["Open with".to_owned()];
        let mut reader = Reader::new(&menu, 0);
        reader.defer = &defer;
        let started = std::time::Instant::now();
        let entries = reader.read_menu(*top, 0);
        let took = started.elapsed();
        assert!(took < SLOW_TO_FILL, "{took:?}");
        assert!(
            matches!(
                &entries[..],
                [ShellMenuEntry::Submenu { children, lazy: Some(0), .. }] if children.is_empty()
            ),
            "{entries:?}"
        );
        assert_eq!(reader.filling, [(0, "Open with".to_owned())]);
        assert!(reader.slow.is_empty());
        assert!(reader.partial);
    }

    fn popup() -> HMENU {
        // SAFETY: an empty menu, destroyed with its parent (or leaked by the test).
        unsafe { CreatePopupMenu() }.unwrap()
    }

    fn add_submenu(parent: HMENU, label: PCWSTR) -> HMENU {
        use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_POPUP};
        let sub = popup();
        // SAFETY: both menus are valid; the parent takes the submenu.
        unsafe { AppendMenuW(parent, MF_POPUP, sub.0 as usize, label) }.unwrap();
        sub
    }

    fn add_owner_drawn(menu: HMENU) {
        use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_OWNERDRAW};
        // SAFETY: valid menu; an owner-drawn item has no text, only its item data (none here).
        unsafe { AppendMenuW(menu, MF_OWNERDRAW, 9, PCWSTR::null()) }.unwrap();
    }

    /// A submenu with no items at all is kept to fill on opening; one with items but none readable
    /// yet (a placeholder, or owner-drawn) isn't waited for, and is filled right after the menu is
    /// in (#278: it held the whole menu up 1.5 s). One whose items can never be read (submenus
    /// past the depth limit) is dropped.
    #[test]
    fn only_submenus_with_no_items_wait_for_opening() {
        let menu: IContextMenu = Stub.into();
        // SAFETY: made here; Owned destroys it, its submenus too, once.
        let top = unsafe { Owned::new(popup()) };
        add_submenu(*top, w!("Empty"));
        add_owner_drawn(add_submenu(*top, w!("Owner drawn")));
        // Four levels down: past MAX_DEPTH, so the innermost can't be read.
        let mut deep = add_submenu(*top, w!("Deep"));
        for _ in 0..MAX_DEPTH {
            deep = add_submenu(deep, w!("Deeper"));
        }
        let mut reader = Reader::new(&menu, 0);
        let entries = reader.read_menu(*top, 0);
        let shape: Vec<(String, Option<u32>)> = entries
            .iter()
            .filter_map(|e| match e {
                ShellMenuEntry::Submenu { label, lazy, .. } => Some((label.clone(), *lazy)),
                _ => None,
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("Empty".to_owned(), Some(0)),
                ("Owner drawn".to_owned(), Some(1))
            ]
        );
        assert_eq!(reader.lazy.len(), 2);
        assert_eq!(reader.filling, [(1, "Owner drawn".to_owned())]);
        assert!(reader.partial);
    }

    /// A submenu filled as it opens that stays without a single item isn't waited for long.
    #[test]
    fn an_opened_submenu_with_no_items_is_given_up_soon() {
        let menu: IContextMenu = Stub.into();
        // SAFETY: made here; Owned destroys it, its submenus too, once.
        let top = unsafe { Owned::new(popup()) };
        let sub = add_submenu(*top, w!("Empty"));
        let started = std::time::Instant::now();
        init_submenu(&menu, sub, 0, true);
        let took = started.elapsed();
        assert!(took < Duration::from_millis(800), "{took:?}");
    }

    /// A command picked (or the menu closed) while a submenu is being filled goes first: the
    /// fill stops waiting for its extension, and the next request taken is the command, ahead of
    /// fills asked before it.
    #[test]
    fn commands_go_ahead_of_submenu_fills() {
        let (tx, rx) = flume::unbounded();
        INBOX.with(|inbox| inbox.borrow_mut().rx = Some(rx));
        let fill = |index| {
            let (done, _) = flume::bounded(1);
            Request::FillSubmenu {
                session: 1,
                index,
                done,
            }
        };
        tx.send(fill(0)).unwrap();
        tx.send(fill(1)).unwrap();
        assert!(!urgent_waiting(), "only fills");
        tx.send(Request::Release(1)).unwrap();
        tx.send(fill(2)).unwrap();
        assert!(urgent_waiting());

        // A fill under way (its extension keeps a placeholder, so it would wait 1.5 s) ends now.
        let menu: IContextMenu = Stub.into();
        // SAFETY: made here; Owned destroys it, its submenus too, once.
        let top = unsafe { Owned::new(popup()) };
        let sub = add_submenu(*top, w!("Slow"));
        add_owner_drawn(sub);
        let started = std::time::Instant::now();
        init_submenu(&menu, sub, 0, true);
        let took = started.elapsed();
        assert!(took < Duration::from_millis(300), "{took:?}");
        drop(top);

        let order: Vec<String> =
            std::iter::from_fn(|| match INBOX.with(|i| i.borrow_mut().next()) {
                Next::Handle(Request::Release(s)) => Some(format!("release {s}")),
                Next::Handle(Request::FillSubmenu { index, .. }) => Some(format!("fill {index}")),
                Next::Handle(_) => Some("other".to_owned()),
                Next::Idle | Next::Gone => None,
            })
            .collect();
        assert_eq!(order, ["release 1", "fill 0", "fill 1", "fill 2"]);
        drop(tx);
        assert!(matches!(INBOX.with(|i| i.borrow_mut().next()), Next::Gone));
    }

    /// With nothing asked, the menu thread waits without waking (it used to poll every 30 ms),
    /// and a request still gets an answer right away.
    #[test]
    fn the_menu_thread_sleeps_until_asked() {
        flush_clipboard();
        let before = WAKES.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(600));
        let idle = WAKES.load(Ordering::Relaxed) - before;
        assert!(idle <= 2, "woke {idle} times in 600 ms with nothing to do");
        let asked = std::time::Instant::now();
        flush_clipboard();
        assert!(
            asked.elapsed() < Duration::from_millis(500),
            "{:?}",
            asked.elapsed()
        );
    }

    /// A single extension's menu thread that ran a command stays once nothing can be asked of it
    /// anymore, pumping messages for what the command goes on doing: a "Send to" target reads
    /// the items through it after the drop, and found them gone with the thread (#1877). One that
    /// ran nothing ends.
    #[test]
    fn a_menu_thread_that_ran_a_command_outlives_its_queue() {
        let tmp_dir = crate::windows::long_tempdir("arke-ran-");
        let file = tmp_dir.path().join("ran.txt");
        std::fs::write(&file, "x").unwrap();
        // A registry command of a class that isn't there: read with its name for a label, and
        // run without anything starting.
        let handler = MenuHandler {
            key: "ArkeNoSuchClass.1877".to_owned(),
            clsid: String::new(),
            name: "nothing".to_owned(),
            kind: HandlerKind::Verb { extended: false },
            parent: None,
        };
        let start = || {
            // SAFETY: an unnamed auto-reset event.
            let wake = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.unwrap();
            // SAFETY: just made, held by nothing else; closed once both sides let go of it.
            let wake = Arc::new(WakeEvent(unsafe { Owned::new(wake) }));
            let (tx, rx) = flume::unbounded();
            let thread_wake = Arc::clone(&wake);
            let thread = std::thread::spawn(move || run(&rx, &thread_wake, true));
            (MenuThread { tx, wake }, thread)
        };
        let read = |menu: &MenuThread| {
            let (done, result) = flume::bounded(1);
            menu.send(Request::QueryHandler {
                paths: vec![file.clone()],
                background: false,
                extended: false,
                handler: handler.clone(),
                done,
            })
            .unwrap();
            result.recv().unwrap().unwrap()
        };
        // Its queue let go of, and the thread woken to find it gone.
        let let_go = |menu: MenuThread| {
            let wake = Arc::clone(&menu.wake);
            drop(menu);
            // SAFETY: the event lives as long as `wake`.
            unsafe { SetEvent(*wake.0) }.unwrap();
        };

        let (ran, ran_thread) = start();
        let shown = read(&ran);
        let id = match shown.entries.first() {
            Some(ShellMenuEntry::Item { id, .. }) => *id,
            other => panic!("{other:?}"),
        };
        let (done, result) = flume::bounded(1);
        ran.send(Request::Invoke {
            session: shown.session,
            id,
            client_point: (0, 0),
            owner: None,
            done,
        })
        .unwrap();
        assert!(result.recv().unwrap().is_err(), "the class isn't there");
        let_go(ran);

        let (idle, idle_thread) = start();
        read(&idle);
        let_go(idle);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !idle_thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(idle_thread.is_finished(), "a thread that ran nothing ends");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !ran_thread.is_finished(),
            "a thread that ran a command stays"
        );
    }
}
