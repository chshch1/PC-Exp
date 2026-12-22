//! Windows file operations and the file clipboard.
//!
//! - File operations go through `IFileOperation`, Explorer's copy engine, which handles
//!   progress, confirmations and the Recycle Bin. Each operation initializes an STA on the
//!   caller's background thread. Name conflicts of copies and moves are Arke's: it settles them
//!   with the user first ([`SettledOp`]), the engine asks about none, and the progress sink
//!   refuses any target taken by something nobody chose to replace ([`guard`]).
//! - The clipboard uses CF_HDROP + "Preferred DropEffect", the format Explorer reads and
//!   writes, so copy/paste works between Arke and Explorer in both directions.
//!
//! Everything here can block (dialogs, clipboard held by another app, network paths), so
//! call only from background threads.

use std::path::{Path, PathBuf};

use arke_core::wide;
use windows::Win32::Foundation::{ERROR_CANCELLED, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName};
use windows::core::{HRESULT, PCWSTR};

use crate::error::PlatformError;
use crate::types::{Found, ItemFailure, Seen, SettledOp};
use crate::windows::long_path;

pub mod lazy_clipboard {
//! Files on the clipboard with delayed rendering.
//!
//! Copy and cut used to build a shell data object, which parses every path
//! (`SHParseDisplayName`), and flush it so all formats were rendered at once. With thousands of
//! files that takes seconds. Now `CF_HDROP` and `Preferred DropEffect` are put on the clipboard
//! at once (cheap: one buffer of paths), and `Shell IDList Array` is promised and rendered only
//! when a program asks for it (`WM_RENDERFORMAT`), so a paste into Explorer, Arke or an editor,
//! which read `CF_HDROP`, never pays for it.
//!
//! The clipboard owner is a hidden window on a thread of its own that keeps pumping messages for
//! the life of the process, because Windows sends the render requests to it. Before Arke exits,
//! [`render_all_now`] renders what was not asked for yet, so the formats outlive the process.
//! For paths on a network share, where parsing can take seconds, the ID list is made ahead of time,
//! right after the files are on the clipboard, so another program's paste doesn't wait for it. Never
//! before: until then a paste would get what was copied earlier.
//!
//! Other programs wait on this thread (#1888): one that takes the clipboard (a copy anywhere, a
//! Remote Desktop connection passing on what was copied in the session) can't go on until the old
//! owner was told (`WM_DESTROYCLIPBOARD`, sent and waited for), and one that pastes waits for its
//! render. So the thread stays out of EcoQoS, which the process is in while it waits in the
//! background; it answers such messages between the paths while it makes an ID list
//! ([`answer_sent_messages`]); and it never holds the clipboard open while it makes one. Once
//! Arke's last window closes, what was promised is made and put there ([`render_all_soon`]), so
//! the clipboard no longer depends on a process in the background.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    EmptyClipboard, GetClipboardOwner, GetClipboardSequenceNumber, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, PM_NOREMOVE,
    PM_QS_SENDMESSAGE, PeekMessageW, PostMessageW, RegisterClassW, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROYCLIPBOARD, WM_RENDERALLFORMATS,
    WM_RENDERFORMAT, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

use super::clipboard::{OpenedClipboard, drop_effect_format, hdrop_bytes};
use super::{Com, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, Global};
use crate::error::PlatformError;
use crate::types::ClipboardFiles;

/// A format this module puts on the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    /// `CF_HDROP`: the paths.
    Hdrop,
    /// `Preferred DropEffect`: copy or move.
    DropEffect,
    /// `Shell IDList Array`: shell IDs, which take parsing every path.
    IdList,
    /// `FileNameW`: the path, only when there is exactly one (as Explorer offers it).
    FileNameW,
}

/// The formats only promised when files are put on the clipboard: asked for later through
/// `WM_RENDERFORMAT`.
const LAZY_FORMATS: [Format; 1] = [Format::IdList];

/// Builds the bytes of a Shell IDList Array for these paths, asking before each one whether to go
/// on; `None` if it was told to stop or a path can't be parsed.
type IdListBuilder = Rc<dyn Fn(&[PathBuf], &dyn Fn() -> bool) -> Option<Vec<u8>>>;

/// What goes on the clipboard for one copy or cut, and when each part is made.
pub(super) struct Payload {
    paths: Vec<PathBuf>,
    cut: bool,
    /// Make the ID list ahead of time instead of when asked for.
    ids_ahead: bool,
    build_ids: IdListBuilder,
    ids: Ids,
    /// The ID list is on the clipboard, not only promised.
    ids_given: bool,
}

/// Whether the ID list was made yet.
enum Ids {
    NotMade,
    /// Made, or `None` if it could not be.
    Made(Option<Vec<u8>>),
}

impl Payload {
    pub(super) fn new(
        paths: Vec<PathBuf>,
        cut: bool,
        ids_ahead: bool,
        build_ids: IdListBuilder,
    ) -> Self {
        Self {
            paths,
            cut,
            ids_ahead,
            build_ids,
            ids: Ids::NotMade,
            ids_given: false,
        }
    }

    /// The formats to put on the clipboard now, with their bytes.
    pub(super) fn immediate(&self) -> Vec<(Format, Vec<u8>)> {
        let mut formats = vec![
            (Format::Hdrop, hdrop_bytes(&self.paths)),
            (Format::DropEffect, drop_effect_bytes(self.cut)),
        ];
        if let [only] = self.paths.as_slice() {
            formats.push((Format::FileNameW, file_name_bytes(only)));
        }
        formats
    }

    /// The lazy formats nobody has asked for yet (what must still be rendered before exit).
    pub(super) fn pending(&self) -> Vec<Format> {
        LAZY_FORMATS
            .iter()
            .copied()
            .filter(|f| *f != Format::IdList || !self.ids_given)
            .collect()
    }

    /// `format` is on the clipboard now.
    pub(super) fn given(&mut self, format: Format) {
        self.ids_given |= format == Format::IdList;
    }

    /// What makes the ID list ahead of time: the builder and the paths; `None` when it isn't to be
    /// (only a server's files' are, unless `all`), or was made.
    fn ids_to_make(&self, all: bool) -> Option<(IdListBuilder, Vec<PathBuf>)> {
        ((self.ids_ahead || all) && matches!(self.ids, Ids::NotMade))
            .then(|| (Rc::clone(&self.build_ids), self.paths.clone()))
    }

    /// The bytes of a lazy format, made on the first call and kept.
    pub(super) fn render(&mut self, format: Format) -> Option<Vec<u8>> {
        match format {
            Format::Hdrop => Some(hdrop_bytes(&self.paths)),
            Format::DropEffect => Some(drop_effect_bytes(self.cut)),
            Format::FileNameW => self.paths.first().map(|p| file_name_bytes(p)),
            Format::IdList => {
                if matches!(self.ids, Ids::NotMade) {
                    self.ids = Ids::Made((self.build_ids)(&self.paths, &|| true));
                }
                match &self.ids {
                    Ids::Made(ids) => ids.clone(),
                    Ids::NotMade => None,
                }
            }
        }
    }
}

/// `Preferred DropEffect`: Explorer uses copy and link for a copy, and move for a cut.
pub(super) fn drop_effect_bytes(cut: bool) -> Vec<u8> {
    let effect = if cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY | DROPEFFECT_LINK
    };
    effect.to_le_bytes().to_vec()
}

/// `FileNameW`: one NUL-terminated wide path.
pub(super) fn file_name_bytes(path: &std::path::Path) -> Vec<u8> {
    arke_core::wide(path.as_os_str())
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .collect()
}

/// A Shell IDList Array (CIDA): the item count, then the offsets of the folder's ID list and each
/// item's from the start, then the lists themselves. IDs are given with their terminators.
pub(super) fn cida_bytes(folder: &[u8], items: &[Vec<u8>]) -> Vec<u8> {
    let header = 4 + 4 * (items.len() + 1);
    let mut bytes =
        Vec::with_capacity(header + folder.len() + items.iter().map(Vec::len).sum::<usize>());
    bytes.extend_from_slice(&(items.len() as u32).to_le_bytes());
    let mut offset = header;
    for list in std::iter::once(folder).chain(items.iter().map(Vec::as_slice)) {
        bytes.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += list.len();
    }
    bytes.extend_from_slice(folder);
    for item in items {
        bytes.extend_from_slice(item);
    }
    bytes
}

/// The Win32 clipboard format number of a format.
fn format_id(format: Format) -> u32 {
    match format {
        Format::Hdrop => u32::from(CF_HDROP.0),
        Format::DropEffect => drop_effect_format(),
        // SAFETY: the argument is a static wide string.
        Format::FileNameW => unsafe { RegisterClipboardFormatW(w!("FileNameW")) },
        // SAFETY: the argument is a static wide string.
        Format::IdList => unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) },
    }
}

/// Shell IDs for the paths as a CIDA, the way Explorer's folder hands out its items: the folder
/// plus one-level child IDs when all items share a folder, else the desktop plus full IDs. The
/// same shape as [`super::drag::drag_data_object`] gives a drag. `None` as soon as `go_on` says no,
/// or if a path can't be parsed.
fn ids_for_paths(paths: &[PathBuf], go_on: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    if let Some(folder) = super::drag::common_parent(paths) {
        match ids_in_folder(folder, paths, go_on) {
            Some(bytes) => return Some(bytes),
            None if !go_on() => return None,
            // A name the folder can't parse: each whole path, as before.
            None => {}
        }
    }
    ids_by_whole_paths(paths, go_on)
}

/// [`ids_for_paths`] for items that share `folder`: the folder parsed once, then each item by its
/// name in it. Parsing each whole path asks about every folder on the way again, for every item
/// (20,000 files in one folder took 35 s so on a PC with real-time antivirus). The same IDs: the
/// folder's, and each item's one-level ID in it. `None` if told to stop or a name can't be parsed.
fn ids_in_folder(
    folder: &std::path::Path,
    paths: &[PathBuf],
    go_on: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        ILGetSize, IShellFolder, SHGetDesktopFolder, SHParseDisplayName,
    };
    use windows::core::HSTRING;
    /// An ID list the shell allocated, freed on drop.
    struct Id(*mut ITEMIDLIST);
    impl Drop for Id {
        fn drop(&mut self) {
            // SAFETY: allocated with CoTaskMemAlloc by the shell (SHParseDisplayName,
            // ParseDisplayName); freed once.
            unsafe { CoTaskMemFree(Some(self.0.cast_const().cast())) };
        }
    }
    impl Id {
        fn bytes(&self) -> Vec<u8> {
            // SAFETY: a valid, zero-terminated list, alive while its bytes are copied.
            let size = unsafe { ILGetSize(Some(self.0.cast_const())) } as usize;
            // SAFETY: ILGetSize gave the list's length with the terminator.
            unsafe { std::slice::from_raw_parts(self.0.cast::<u8>(), size) }.to_vec()
        }
    }
    let mut id = std::ptr::null_mut();
    // SAFETY: the name is NUL-terminated; id is an out variable, owned right after on success.
    unsafe {
        SHParseDisplayName(
            &HSTRING::from(folder.as_os_str()),
            None,
            &raw mut id,
            0,
            None,
        )
    }
    .ok()?;
    let folder_id = Id(id);
    // SAFETY: no arguments; COM is up on the owner thread.
    let desktop = unsafe { SHGetDesktopFolder() }.ok()?;
    // SAFETY: the desktop folder binds any absolute ID list; folder_id lives through the call.
    let shell_folder: IShellFolder =
        unsafe { desktop.BindToObject(folder_id.0.cast_const(), None) }.ok()?;
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        if !go_on() {
            return None;
        }
        let mut child = std::ptr::null_mut();
        // SAFETY: the name is NUL-terminated; child is a valid out pointer, owned right after.
        unsafe {
            shell_folder.ParseDisplayName(
                HWND::default(),
                None,
                &HSTRING::from(path.file_name()?),
                None,
                &raw mut child,
                std::ptr::null_mut(),
            )
        }
        .ok()?;
        items.push(Id(child).bytes());
    }
    Some(cida_bytes(&folder_id.bytes(), &items))
}

/// [`ids_for_paths`] by parsing each whole path.
fn ids_by_whole_paths(paths: &[PathBuf], go_on: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        ILFindLastID, ILGetSize, IPersistFolder2, SHBindToParent, SHParseDisplayName,
    };
    struct Pidls(Vec<*mut ITEMIDLIST>);
    impl Drop for Pidls {
        fn drop(&mut self) {
            for pidl in &self.0 {
                // SAFETY: allocated with CoTaskMemAlloc (SHParseDisplayName, GetCurFolder);
                // freed once each.
                unsafe { CoTaskMemFree(Some(pidl.cast_const().cast())) };
            }
        }
    }
    let bytes_of = |pidl: *const ITEMIDLIST| {
        // SAFETY: pidl is a valid, zero-terminated list that stays alive (Pidls).
        let size = unsafe { ILGetSize(Some(pidl)) } as usize;
        // SAFETY: ILGetSize gave the list's length with the terminator, and the list stays
        // alive while the bytes are copied.
        unsafe { std::slice::from_raw_parts(pidl.cast::<u8>(), size) }.to_vec()
    };
    if paths.is_empty() {
        return None;
    }
    let mut pidls = Pidls(Vec::with_capacity(paths.len() + 1));
    for path in paths {
        if !go_on() {
            return None;
        }
        let name = arke_core::wide(path.as_os_str());
        let mut pidl = std::ptr::null_mut();
        // SAFETY: name is NUL-terminated; pidl is an out variable, owned by Pidls on success.
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &raw mut pidl, 0, None) }.ok()?;
        pidls.0.push(pidl);
    }
    let folder = super::drag::common_parent(paths).and_then(|_| {
        // SAFETY: the first item's PIDL is valid (Pidls owns it).
        let parent = unsafe { SHBindToParent::<IPersistFolder2>(pidls.0[0].cast_const(), None) };
        let pidl = parent
            // SAFETY: plain call on a valid folder; the folder's copy of its own ID is
            // CoTaskMemAlloc'ed and freed with the others (Pidls).
            .and_then(|folder| unsafe { folder.GetCurFolder() })
            .ok()?;
        pidls.0.push(pidl);
        Some(pidl)
    });
    Some(if let Some(folder) = folder {
        let items: Vec<Vec<u8>> = pidls.0[..paths.len()]
                .iter()
                // SAFETY: the item's PIDL is valid; its last ID points into it.
                .map(|p| bytes_of(unsafe { ILFindLastID(p.cast_const()) }))
                .collect();
        cida_bytes(&bytes_of(folder.cast_const()), &items)
    } else {
        // The desktop (just a terminator) as the folder, so full IDs are its children.
        let items: Vec<Vec<u8>> = pidls.0.iter().map(|p| bytes_of(p.cast_const())).collect();
        cida_bytes(&[0, 0], &items)
    })
}

// ───────────────────────── The clipboard owner ─────────────────────────

/// Work for the owner thread.
enum Request {
    /// Put these files on the clipboard.
    Set {
        paths: Vec<PathBuf>,
        cut: bool,
        reply: flume::Sender<Result<u32, PlatformError>>,
    },
    /// Render every promised format that was not asked for yet.
    RenderAll { reply: flume::Sender<()> },
    /// Run this here: remote items' data object lives on this thread (`remote_clip`).
    Run(Box<dyn FnOnce() + Send>),
}

/// The owner thread, as the other threads see it.
struct Owner {
    /// The owner window (an address, to cross threads).
    hwnd: usize,
    requests: flume::Sender<Request>,
}

impl Owner {
    const fn window(&self) -> HWND {
        HWND(std::ptr::with_exposed_provenance_mut(self.hwnd))
    }

    fn send(&self, request: Request) -> Result<(), PlatformError> {
        if let Err(err) = self.requests.send(request) {
            log::info!("clipboard owner thread is gone: {err}");
            return Err(PlatformError::ClipboardBusy);
        }
        // SAFETY: posts a message to a window of the owner thread; failure means it is gone.
        unsafe { PostMessageW(Some(self.window()), WM_APP, WPARAM(0), LPARAM(0)) }.map_err(|err| {
            log::info!("clipboard owner window is gone: {err}");
            PlatformError::ClipboardBusy
        })
    }
}

static OWNER: OnceLock<Option<Owner>> = OnceLock::new();

/// The files the owner window put on the clipboard, until another program replaces them.
static GIVEN: Mutex<Option<ClipboardFiles>> = Mutex::new(None);

/// The files Arke put on the clipboard, while its owner window still owns it: what Arke's own paste
/// takes without opening the clipboard. A program that asks for a promised format holds the
/// clipboard open until it is rendered (the ID list of 20,000 files took 35 s on a PC with
/// real-time antivirus), and a paste that tried to open it meanwhile failed as busy. `None` once
/// another program put something there: emptying the clipboard made it the owner.
pub(super) fn own_files() -> Option<ClipboardFiles> {
    let owner = OWNER.get()?.as_ref()?;
    // SAFETY: only asks which window owns the clipboard; it isn't opened.
    if unsafe { GetClipboardOwner() }.ok()? != owner.window() {
        return None;
    }
    GIVEN.lock().clone()
}

fn owner() -> Option<&'static Owner> {
    OWNER
        .get_or_init(|| {
            let (ready_tx, ready_rx) = flume::bounded(1);
            std::thread::Builder::new()
                .name("clipboard-owner".into())
                .spawn(move || owner_main(&ready_tx))
                .ok()?;
            ready_rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
        })
        .as_ref()
}

thread_local! {
    /// What this thread's clipboard window owns, while it owns the clipboard.
    static STATE: RefCell<Option<Rc<RefCell<Payload>>>> = const { RefCell::new(None) };
    /// The owner thread's work queue.
    static QUEUE: RefCell<Option<flume::Receiver<Request>>> = const { RefCell::new(None) };
    /// The owner thread is working through its queue.
    static DRAINING: Cell<bool> = const { Cell::new(false) };
}

fn current() -> Option<Rc<RefCell<Payload>>> {
    STATE.with(|s| s.borrow().clone())
}

/// The owner thread: COM, the window, and messages until the process ends.
fn owner_main(ready: &flume::Sender<Option<Owner>>) {
    // Other programs wait for its answers, also while Arke waits in the background (#1888). It
    // sleeps until they ask, so this costs nothing meanwhile.
    crate::windows::opt_out_of_ecoqos("clipboard owner");
    let Ok(_com) = Com::init() else {
        let _ = ready.send(None);
        return;
    };
    let Some(hwnd) = create_window() else {
        let _ = ready.send(None);
        return;
    };
    let (requests, queue) = flume::unbounded();
    QUEUE.with(|q| *q.borrow_mut() = Some(queue));
    let _ = ready.send(Some(Owner {
        hwnd: hwnd.0.expose_provenance(),
        requests,
    }));
    let mut msg = MSG::default();
    // SAFETY: the standard message loop of the thread that owns the window; msg is a valid out
    // pointer. GetMessageW is positive until WM_QUIT (never posted) and -1 on error, which also
    // ends it.
    while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
        // The result only says whether a character message was posted; nothing to do either way.
        // SAFETY: msg came from GetMessageW.
        let _ = unsafe { TranslateMessage(&raw const msg) };
        // SAFETY: msg came from GetMessageW.
        unsafe { DispatchMessageW(&raw const msg) };
    }
}

fn create_window() -> Option<HWND> {
    // SAFETY: the module handle of this executable; not freed.
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }.ok()?.0);
    let class = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance,
        lpszClassName: w!("ArkeClipboardOwner"),
        ..Default::default()
    };
    // 0 if it exists already, which is fine: the window is created either way.
    // SAFETY: registers a window class with a window procedure of this module; the class name is
    // a static string.
    unsafe { RegisterClassW(&raw const class) };
    // SAFETY: creates a message-only window of the class registered above on this thread; the
    // strings are static.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("ArkeClipboardOwner"),
            w!("arke-clipboard"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
        .ok()
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_RENDERFORMAT => {
            on_render_format(wparam.0 as u32);
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            render_pending(hwnd);
            LRESULT(0)
        }
        WM_DESTROYCLIPBOARD => {
            STATE.with(|s| *s.borrow_mut() = None);
            *GIVEN.lock() = None;
            LRESULT(0)
        }
        WM_APP => {
            drain(hwnd);
            LRESULT(0)
        }
        // SAFETY: the default handling of a message this window doesn't take.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn drain(hwnd: HWND) {
    let Some(queue) = QUEUE.with(|q| q.borrow().clone()) else {
        return;
    };
    // Parsing paths can dispatch messages, this one too. A request that comes in meanwhile waits for
    // its turn in the loop below: were it done here, the copy before it would go on the clipboard
    // after it.
    if DRAINING.replace(true) {
        return;
    }
    loop {
        match queue.try_recv() {
            Ok(Request::Set { paths, cut, reply }) => {
                let _ = reply.send(set_on_owner(hwnd, paths, cut));
            }
            Ok(Request::RenderAll { reply }) => {
                render_pending(hwnd);
                let _ = reply.send(());
            }
            Ok(Request::Run(job)) => job(),
            Err(_) if make_ids_ahead(false, &|| queue.is_empty()) => {}
            Err(_) => break,
        }
    }
    DRAINING.set(false);
}

/// Answers the messages other threads and programs sent this thread and wait for, without taking
/// any message that was posted. Called between the paths while an ID list is made, which takes
/// seconds for many files or a server's: meanwhile a program that takes the clipboard waits for
/// `WM_DESTROYCLIPBOARD`, and one that pastes for `WM_RENDERFORMAT` (#1888).
fn answer_sent_messages() {
    let mut msg = MSG::default();
    // Its result says whether a posted message is waiting, which is left for the message loop.
    // SAFETY: msg is a valid out buffer; with PM_NOREMOVE nothing is taken from the queue, and
    // PM_QS_SENDMESSAGE handles only the messages sent to this thread's windows.
    let _ = unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
}

/// Whether `payload` is still what the clipboard holds and its ID list isn't made yet: a message
/// answered while it was being made may have replaced it (another program took the clipboard) or
/// made the list itself (a paste asked for it).
fn still_to_make(payload: &Rc<RefCell<Payload>>) -> bool {
    current().is_some_and(|now| Rc::ptr_eq(&now, payload))
        && payload
            .try_borrow()
            .is_ok_and(|p| matches!(p.ids, Ids::NotMade))
}

/// Makes the ID list of the files on the clipboard if it is to be made ahead of time (or `all`:
/// whatever the files), while `go_on` says so. Sent messages are answered between the paths. `false`
/// when there was nothing to make.
fn make_ids_ahead(all: bool, go_on: &dyn Fn() -> bool) -> bool {
    let Some(payload) = current() else {
        return false;
    };
    let Some((build, paths)) = payload.borrow().ids_to_make(all) else {
        return false;
    };
    let wanted = || {
        answer_sent_messages();
        go_on() && still_to_make(&payload)
    };
    // The payload isn't borrowed meanwhile: a program may ask for the list from in here.
    let ids = build(&paths, &wanted);
    if still_to_make(&payload) && (ids.is_some() || go_on()) {
        payload.borrow_mut().ids = Ids::Made(ids);
    }
    true
}

/// Whether a `SetClipboardData` promise (a null handle) worked: it returns NULL by design, so
/// only a NULL together with a nonzero last error is a failure.
const fn promise_failed(returned_null: bool, last_error: u32) -> Option<u32> {
    if returned_null && last_error != 0 {
        Some(last_error)
    } else {
        None
    }
}

unsafe extern "system" {
    /// The raw call: the `windows` wrapper turns the NULL a promise returns into an error.
    #[link_name = "SetClipboardData"]
    fn set_clipboard_data_raw(format: u32, mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

/// Promises `format` (delayed rendering): the data is asked for with `WM_RENDERFORMAT`.
fn promise(format: u32) -> Result<(), PlatformError> {
    use windows::Win32::Foundation::{GetLastError, SetLastError, WIN32_ERROR};
    // SAFETY: plain call; the last error is cleared first so a NULL return can be told from a
    // failure.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    // SAFETY: the clipboard is open for this window; a null handle is the promise.
    let returned = unsafe { set_clipboard_data_raw(format, std::ptr::null_mut()) };
    // SAFETY: plain call, on the same thread right after the call it reports on.
    let last_error = unsafe { GetLastError() }.0;
    let failed = promise_failed(returned.is_null(), last_error);
    match failed {
        None => Ok(()),
        Some(code) => {
            Err(windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(code)).into())
        }
    }
}

/// Hands `bytes` to the clipboard (open, or inside `WM_RENDERFORMAT`) as `format`.
fn put(format: Format, bytes: &[u8]) -> Result<(), PlatformError> {
    let mut mem = Global::new(bytes)?;
    // SAFETY: the clipboard is open (or being rendered into); after SetClipboardData succeeds
    // the system owns the memory, hence release.
    unsafe { SetClipboardData(format_id(format), mem.handle()) }?;
    mem.release();
    Ok(())
}

fn set_on_owner(hwnd: HWND, paths: Vec<PathBuf>, cut: bool) -> Result<u32, PlatformError> {
    if paths.is_empty() {
        return Err(PlatformError::ClipboardEmpty);
    }
    let ahead = paths.iter().any(|p| crate::windows::is_network_path(p));
    // Known again only once they are on the clipboard.
    *GIVEN.lock() = None;
    let given = ClipboardFiles {
        paths: paths.clone(),
        cut,
    };
    let payload = Payload::new(paths, cut, ahead, Rc::new(ids_for_paths));
    let immediate = payload.immediate();
    let shared = Rc::new(RefCell::new(payload));
    let result = (|| -> Result<(), PlatformError> {
        let _clipboard = OpenedClipboard::open(Some(hwnd))?;
        // SAFETY: the clipboard is open for this window. Emptying it tells the previous
        // owner (maybe this window: WM_DESTROYCLIPBOARD), so the state is set after it.
        unsafe { EmptyClipboard() }?;
        STATE.with(|s| *s.borrow_mut() = Some(Rc::clone(&shared)));
        for (format, bytes) in &immediate {
            put(*format, bytes)?;
        }
        for format in LAZY_FORMATS {
            promise(format_id(format))?;
        }
        Ok(())
    })();
    if result.is_err() {
        STATE.with(|s| *s.borrow_mut() = None);
    }
    result?;
    *GIVEN.lock() = Some(given);
    // SAFETY: only reads the sequence number.
    Ok(unsafe { GetClipboardSequenceNumber() })
}

/// A program asked for a promised format; the clipboard is already open for it.
fn on_render_format(cf: u32) {
    let Some(payload) = current() else {
        return;
    };
    // Parsing can pump messages; a request that arrives meanwhile gets nothing.
    let Ok(mut payload) = payload.try_borrow_mut() else {
        return;
    };
    for format in LAZY_FORMATS {
        if format_id(format) == cf
            && let Some(bytes) = payload.render(format)
        {
            match put(format, &bytes) {
                Ok(()) => payload.given(format),
                // The program that asked gets nothing; there is no one to report to inside its
                // paste.
                Err(err) => {
                    log::warn!("clipboard: rendering {format:?} on request failed: {err}");
                }
            }
        }
    }
}

/// Renders the promised formats nobody asked for and puts them on the clipboard, while this window
/// still owns it (`WM_RENDERALLFORMATS`, before exit, or once Arke waits in the background).
///
/// They are made first, with the clipboard closed: the ID list of thousands of files takes
/// seconds, and every other program that opens the clipboard meanwhile would fail or wait (#1888).
/// It is opened only to put what was made.
fn render_pending(hwnd: HWND) {
    make_ids_ahead(true, &|| true);
    let Some(payload) = current() else {
        return;
    };
    let Ok(mut payload) = payload.try_borrow_mut() else {
        return;
    };
    // Made above, so this is quick.
    let rendered: Vec<(Format, Vec<u8>)> = payload
        .pending()
        .into_iter()
        .filter_map(|format| payload.render(format).map(|bytes| (format, bytes)))
        .collect();
    if rendered.is_empty() {
        return;
    }
    let Ok(_clipboard) = OpenedClipboard::open(Some(hwnd)) else {
        return;
    };
    // SAFETY: only asks who owns the open clipboard.
    if unsafe { GetClipboardOwner() }.ok() != Some(hwnd) {
        return;
    }
    for (format, bytes) in rendered {
        // Rendering before the owner goes away has no caller to report to; the format is just
        // missing from the clipboard afterwards.
        match put(format, &bytes) {
            Ok(()) => payload.given(format),
            Err(err) => {
                log::warn!("clipboard: rendering {format:?} ahead of time failed: {err}");
            }
        }
    }
}

/// Puts the files on the clipboard: paths and drop effect now, shell IDs when asked for.
/// Background thread.
pub(super) fn set(files: &ClipboardFiles) -> Result<u32, PlatformError> {
    let owner = owner().ok_or(PlatformError::ClipboardBusy)?;
    let (reply, answer) = flume::bounded(1);
    owner.send(Request::Set {
        paths: files.paths.clone(),
        cut: files.cut,
        reply,
    })?;
    answer.recv().map_err(|err| {
        log::info!("clipboard owner did not answer: {err}");
        PlatformError::ClipboardBusy
    })?
}

/// Runs `job` on the owner thread, which pumps messages for the life of the process, and waits
/// for its answer, `wait` at most. `start`: start the thread if it isn't running yet (else this
/// fails). Background thread.
pub fn on_owner<T: Send + 'static>(
    start: bool,
    wait: Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, PlatformError> {
    let owner = if start {
        owner()
    } else {
        OWNER.get().and_then(Option::as_ref)
    }
    .ok_or(PlatformError::ClipboardBusy)?;
    let (reply, answer) = flume::bounded(1);
    owner.send(Request::Run(Box::new(move || {
        let _ = reply.send(job());
    })))?;
    answer.recv_timeout(wait).map_err(|err| {
        log::info!("clipboard owner did not answer: {err}");
        PlatformError::ClipboardBusy
    })
}

/// Before Arke exits: renders what no program asked for yet, so every format outlives the process.
/// Waits at most a few seconds; does nothing if Arke never put files on the clipboard.
pub(super) fn render_all_now() {
    let Some(Some(owner)) = OWNER.get() else {
        return;
    };
    let (reply, answer) = flume::bounded(1);
    if owner.send(Request::RenderAll { reply }).is_ok() {
        let _ = answer.recv_timeout(Duration::from_secs(5));
    }
}

/// Once Arke's last window closed: renders what no program asked for yet, on the owner thread,
/// without waiting for it. Then a program reading the clipboard while Arke waits in the background
/// gets every format from the clipboard itself (#1888). Does nothing if Arke never put files on
/// the clipboard; any thread.
pub(super) fn render_all_soon() {
    let Some(Some(owner)) = OWNER.get() else {
        return;
    };
    // Nobody waits for the answer.
    let (reply, _) = flume::bounded(1);
    let _ = owner.send(Request::RenderAll { reply });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Vec<PathBuf> {
        vec![
            PathBuf::from(r"C:\a\x.txt"),
            PathBuf::from(r"C:\a\y 報告.txt"),
        ]
    }

    /// A payload whose ID list builder counts its calls, and stops when told to.
    fn counted(ahead: bool, ok: bool) -> (Payload, Rc<Cell<usize>>) {
        let calls = Rc::new(Cell::new(0));
        let seen = Rc::clone(&calls);
        let build: IdListBuilder = Rc::new(move |_, go_on| {
            seen.set(seen.get() + 1);
            (ok && go_on()).then(|| vec![1, 2, 3])
        });
        (Payload::new(paths(), false, ahead, build), calls)
    }

    /// A server's files too: parsing those takes longest, and a paste meanwhile would get what was
    /// on the clipboard before.
    #[test]
    fn paths_and_effect_go_on_at_once_and_ids_are_promised() {
        for ahead in [false, true] {
            let (payload, calls) = counted(ahead, true);
            let immediate = payload.immediate();
            let formats: Vec<Format> = immediate.iter().map(|(f, _)| *f).collect();
            assert_eq!(formats, [Format::Hdrop, Format::DropEffect]);
            assert_eq!(payload.pending(), [Format::IdList]);
            assert_eq!(immediate[0].1, hdrop_bytes(&paths()));
            assert_eq!(calls.get(), 0, "nothing was parsed to put the files on");
        }
    }

    #[test]
    fn the_ids_are_made_when_first_asked_for_and_only_once() {
        let (mut payload, calls) = counted(false, true);
        assert_eq!(payload.pending(), [Format::IdList]);
        assert_eq!(payload.render(Format::IdList), Some(vec![1, 2, 3]));
        assert_eq!(calls.get(), 1);
        assert_eq!(payload.render(Format::IdList), Some(vec![1, 2, 3]));
        assert_eq!(calls.get(), 1, "a second paste reuses them");
        payload.given(Format::IdList);
        assert!(
            payload.pending().is_empty(),
            "nothing is left to render at exit"
        );
    }

    #[test]
    fn what_was_never_asked_for_is_still_pending_at_exit() {
        let (payload, calls) = counted(false, true);
        let _ = payload.immediate();
        assert_eq!(payload.pending(), [Format::IdList]);
        assert_eq!(calls.get(), 0);
    }

    /// A request that comes in while one is worked on (parsing paths dispatches messages) is done
    /// after it. Done in the middle, a copy of 32 files from a slow server went on the clipboard
    /// before the copy of one file it came after, which then replaced it.
    #[test]
    fn requests_are_done_in_order_even_if_one_dispatches_the_next() {
        let (requests, queue) = flume::unbounded();
        QUEUE.with(|q| *q.borrow_mut() = Some(queue));
        let (note, done) = flume::unbounded();
        let (next, later) = (requests.clone(), note.clone());
        let first = move || {
            let job = move || later.send("second").unwrap();
            next.send(Request::Run(Box::new(job))).unwrap();
            // What the window procedure does as the message for it is dispatched.
            drain(HWND::default());
            note.send("first").unwrap();
        };
        requests.send(Request::Run(Box::new(first))).unwrap();
        drain(HWND::default());
        assert_eq!(done.drain().collect::<Vec<_>>(), ["first", "second"]);
        assert!(!DRAINING.get(), "the next message is worked on again");
    }

    /// A server's files get their IDs made ahead of time once they are on the clipboard; another
    /// request stops that, and it is done again after it.
    #[test]
    fn ids_ahead_of_time_give_way_to_a_request() {
        let own = |payload: Payload| {
            let payload = Rc::new(RefCell::new(payload));
            STATE.with(|s| *s.borrow_mut() = Some(Rc::clone(&payload)));
            payload
        };
        let (payload, calls) = counted(true, true);
        let payload = own(payload);
        assert!(make_ids_ahead(false, &|| false), "look at the queue again");
        assert!(matches!(payload.borrow().ids, Ids::NotMade));
        assert!(make_ids_ahead(false, &|| true));
        assert_eq!(
            payload.borrow().pending(),
            [Format::IdList],
            "made, but not on the clipboard"
        );
        assert!(!make_ids_ahead(false, &|| true), "nothing is left to make");
        assert_eq!(
            payload.borrow_mut().render(Format::IdList),
            Some(vec![1, 2, 3])
        );
        assert_eq!(calls.get(), 2, "the one asked for was ready");

        let (payload, calls) = counted(false, true);
        let payload = own(payload);
        assert!(
            !make_ids_ahead(false, &|| true),
            "local files wait to be asked for"
        );
        assert_eq!(calls.get(), 0);
        // #1888: once Arke waits in the background, they are made too.
        assert!(make_ids_ahead(true, &|| true));
        assert_eq!(calls.get(), 1);
        assert!(matches!(payload.borrow().ids, Ids::Made(Some(_))));
    }

    /// #1888: while the ID list is made, a program that takes the clipboard (it sends the owner
    /// `WM_DESTROYCLIPBOARD` and waits) is answered at once, and the list for the files it
    /// replaced is given up.
    #[test]
    fn making_ids_answers_a_program_that_takes_the_clipboard() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, SMTO_NORMAL, SendMessageTimeoutW,
        };

        let hwnd = create_window().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        // Parses "forever", asking whether to go on as the real builder does before each path.
        let first_asked = Arc::clone(&started);
        let build: IdListBuilder = Rc::new(move |_, go_on| {
            first_asked.store(true, Ordering::Release);
            let until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < until {
                if !go_on() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Some(vec![1])
        });
        let payload = Rc::new(RefCell::new(Payload::new(paths(), false, true, build)));
        STATE.with(|s| *s.borrow_mut() = Some(Rc::clone(&payload)));

        let window = hwnd.0.expose_provenance();
        let taker = std::thread::spawn(move || {
            while !started.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let sent = Instant::now();
            // With a time limit, so a thread that doesn't answer fails the test instead of
            // hanging it (the test thread joins this one).
            // SAFETY: the window lives until this thread is joined below; no result is asked.
            let answered = unsafe {
                SendMessageTimeoutW(
                    HWND(std::ptr::with_exposed_provenance_mut(window)),
                    WM_DESTROYCLIPBOARD,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_NORMAL,
                    3000,
                    None,
                )
            };
            (answered.0 != 0, sent.elapsed())
        });
        let began = Instant::now();
        assert!(make_ids_ahead(false, &|| true));
        let (answered, waited) = taker.join().unwrap();
        assert!(answered, "the message was answered");
        assert!(
            waited < Duration::from_secs(2),
            "answered at once: {waited:?}"
        );
        assert!(began.elapsed() < Duration::from_secs(8), "given up");
        assert!(
            current().is_none(),
            "the files are no longer on the clipboard"
        );
        assert!(matches!(payload.borrow().ids, Ids::NotMade));
        // SAFETY: the window was created on this thread above.
        unsafe { DestroyWindow(hwnd) }.unwrap();
    }

    #[test]
    fn ids_that_cannot_be_made_leave_the_other_formats_alone() {
        let (mut payload, calls) = counted(true, false);
        let formats: Vec<Format> = payload.immediate().iter().map(|(f, _)| *f).collect();
        assert_eq!(formats, [Format::Hdrop, Format::DropEffect]);
        assert_eq!(payload.render(Format::IdList), None);
        assert_eq!(calls.get(), 1, "a failure isn't retried on every paste");
    }

    #[test]
    fn a_single_path_also_offers_its_file_name_at_once() {
        let build: IdListBuilder = Rc::new(|_, _| None);
        let one = PathBuf::from("x.txt");
        let payload = Payload::new(vec![one.clone()], false, false, build);
        let immediate = payload.immediate();
        let formats: Vec<Format> = immediate.iter().map(|(f, _)| *f).collect();
        assert_eq!(
            formats,
            [Format::Hdrop, Format::DropEffect, Format::FileNameW]
        );
        assert_eq!(immediate[2].1, file_name_bytes(&one));
        assert_eq!(&immediate[2].1[immediate[2].1.len() - 2..], [0, 0]);
    }

    #[test]
    fn a_null_from_a_promise_is_success_unless_an_error_is_set() {
        assert_eq!(promise_failed(true, 0), None);
        assert_eq!(promise_failed(false, 0), None);
        assert_eq!(promise_failed(false, 5), None, "a handle came back");
        assert_eq!(promise_failed(true, 5), Some(5));
    }

    #[test]
    fn the_drop_effect_follows_cut() {
        assert_eq!(drop_effect_bytes(true), DROPEFFECT_MOVE.to_le_bytes());
        assert_eq!(
            drop_effect_bytes(false),
            (DROPEFFECT_COPY | DROPEFFECT_LINK).to_le_bytes()
        );
        let payload = Payload::new(paths(), true, false, Rc::new(|_, _| None));
        assert_eq!(payload.immediate()[1].1, drop_effect_bytes(true));
    }

    #[test]
    fn a_cida_lists_offsets_then_the_folder_then_the_items() {
        let folder = vec![4, 0, 7, 7, 0, 0];
        let items = vec![vec![3, 0, 1, 0, 0], vec![3, 0, 2, 0, 0]];
        let bytes = cida_bytes(&folder, &items);
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(word(0), 2, "count");
        let header = 4 + 4 * 3;
        assert_eq!(word(4), header, "folder");
        assert_eq!(word(8), header + folder.len(), "first item");
        assert_eq!(
            word(12),
            header + folder.len() + items[0].len(),
            "second item"
        );
        assert_eq!(&bytes[word(4)..word(8)], folder);
        assert_eq!(&bytes[word(12)..], items[1]);
    }

    /// The real builder against the shell: a folder and one-level IDs, like a drag's.
    #[test]
    fn the_real_ids_hold_the_folder_and_each_item() {
        let dir =
            crate::windows::long_temp_dir().join(format!("arke-lazy-ids-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b 報告.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let _com = Com::init().unwrap();
        let bytes = ids_for_paths(&[a, b], &|| true).unwrap();
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        assert_eq!(word(0), 2);
        assert!(word(4) < word(8) && word(8) < word(12));
        assert!((word(12) as usize) < bytes.len());
        assert_eq!(ids_for_paths(&[], &|| true), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The paths the items of a CIDA stand for: the folder's ID joined with each item's.
    fn paths_in(cida: &[u8]) -> Vec<PathBuf> {
        use windows::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows::Win32::UI::Shell::{GPFIDL_DEFAULT, ILCombine, ILFree, SHGetPathFromIDListEx};
        let word = |at: usize| u32::from_le_bytes(cida[at..at + 4].try_into().unwrap()) as usize;
        // ITEMIDLIST is byte-aligned: a list can start anywhere in the bytes.
        let id = |ix: usize| cida[word(4 + 4 * ix)..].as_ptr().cast::<ITEMIDLIST>();
        (1..=word(0))
            .map(|ix| {
                // SAFETY: both are whole, zero-terminated lists inside `cida`; the result is a new
                // list, freed below.
                let full = unsafe { ILCombine(Some(id(0)), Some(id(ix))) };
                let mut buf = vec![0u16; 32_768];
                // SAFETY: full is a valid absolute list; buf is writable for its whole length.
                let got = unsafe { SHGetPathFromIDListEx(full, &mut buf, GPFIDL_DEFAULT) };
                // SAFETY: allocated by ILCombine above, freed once.
                unsafe { ILFree(Some(full.cast_const())) };
                assert!(got.as_bool(), "item {ix} has a path");
                let len = buf.iter().position(|&c| c == 0).unwrap();
                PathBuf::from(String::from_utf16_lossy(&buf[..len]))
            })
            .collect()
    }

    /// Items of one folder get their IDs by name in it: the folder and the items they stand for
    /// are those of each whole path parsed (the bytes may differ: the shell may reach the folder
    /// another way, through the user's folder say).
    #[test]
    fn ids_by_name_in_the_folder_are_those_of_the_whole_paths() {
        let tmp = crate::windows::long_tempdir("arke-lazy-ids-");
        let names = ["a.txt", "b 報告.txt", "sub"];
        let paths: Vec<PathBuf> = names.iter().map(|n| tmp.path().join(n)).collect();
        std::fs::write(&paths[0], "a").unwrap();
        std::fs::write(&paths[1], "b").unwrap();
        std::fs::create_dir(&paths[2]).unwrap();
        let _com = Com::init().unwrap();
        let by_name = ids_in_folder(tmp.path(), &paths, &|| true).unwrap();
        let whole = ids_by_whole_paths(&paths, &|| true).unwrap();
        assert_eq!(paths_in(&by_name), paths);
        assert_eq!(paths_in(&whole), paths);
        assert_eq!(
            ids_in_folder(tmp.path(), &paths, &|| false),
            None,
            "stops when told to"
        );
        let missing = vec![tmp.path().join("not there.txt")];
        assert_eq!(ids_in_folder(tmp.path(), &missing, &|| true), None);
    }

    /// Arke's own paste reads the files it put on the clipboard without opening it: a program
    /// asking for the promised ID list holds the clipboard open until it is rendered, and with
    /// 20,000 files a paste meanwhile failed as busy (12-18). Once something else is put there,
    /// the clipboard is read again.
    #[test]
    #[ignore = "uses the system clipboard: run by hand"]
    fn own_files_are_read_while_another_program_holds_the_clipboard() {
        let files = ClipboardFiles {
            paths: paths(),
            cut: true,
        };
        let seq = set(&files).unwrap();
        let (opened_tx, opened) = flume::bounded(1);
        let (done, done_rx) = flume::bounded::<()>(1);
        let holder = std::thread::spawn(move || {
            let held = OpenedClipboard::open(None).unwrap();
            opened_tx.send(()).unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
            drop(held);
        });
        opened.recv().unwrap();
        let started = std::time::Instant::now();
        let (read, read_seq) = super::super::clipboard_files().unwrap().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "it didn't wait for the clipboard"
        );
        assert_eq!((read, read_seq), (files, seq));
        done.send(()).unwrap();
        holder.join().unwrap();
        super::super::set_clipboard_text("other").unwrap();
        assert_eq!(own_files(), None);
    }
}

}


pub(crate) mod clipboard {
//! The file clipboard, in the formats Explorer reads and writes (CF_HDROP and Preferred
//! DropEffect, or the shell's own data object), and owned global memory for it.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::Duration;

use arke_core::wide;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{PCWSTR, w};

use super::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, lazy_clipboard};
use crate::error::PlatformError;
use crate::types::{ClipboardData, ClipboardFiles};
use crate::windows::long_path;

/// CF_HDROP payload: a DROPFILES header plus a double-NUL-terminated list of wide paths.
pub fn hdrop_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT::default(),
        fNC: false.into(),
        fWide: true.into(),
    };
    // SAFETY: DROPFILES is a #[repr(C)] plain-data struct; reading its bytes is sound.
    let header_bytes = unsafe {
        std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>())
    };
    let mut bytes = header_bytes.to_vec();
    for path in paths {
        for unit in wide(path.as_os_str()) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes
}

/// Owned HGLOBAL. Call `release` once ownership passes to the system; otherwise freed on drop.
pub struct Global(Option<HGLOBAL>);

impl Global {
    /// Movable global memory holding a copy of `bytes`.
    pub fn new(bytes: &[u8]) -> Result<Self, PlatformError> {
        // SAFETY: allocates movable global memory, owned by the guard below.
        let h = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }?;
        // Freed on drop until released, also when it can't be locked below.
        let global = Self(Some(h));
        // SAFETY: h was just allocated; unlocked below.
        let ptr = unsafe { GlobalLock(h) }.cast::<u8>();
        if ptr.is_null() {
            return Err(PlatformError::ClipboardLock);
        }
        // SAFETY: the locked block has room for bytes.len() bytes and doesn't overlap bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
        // The last unlock reports itself as a failure (zero with NO_ERROR): nothing to check.
        // SAFETY: pairs with the GlobalLock above.
        let _ = unsafe { GlobalUnlock(h) };
        Ok(global)
    }

    /// The memory, as clipboard and data object calls take it; `None` once released.
    pub fn handle(&self) -> Option<HANDLE> {
        self.0.map(|h| HANDLE(h.0))
    }

    /// The system owns the memory now: it isn't freed on drop.
    pub const fn release(&mut self) {
        self.0 = None;
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            // A failure leaves the block allocated; there is nothing else to do in a drop.
            // SAFETY: h was allocated here and not handed to the system.
            let _ = unsafe { GlobalFree(Some(h)) };
        }
    }
}

/// Paths in an HDROP.
pub(crate) fn parse_hdrop(hdrop: HDROP) -> Vec<PathBuf> {
    // SAFETY: hdrop is valid CF_HDROP memory; u32::MAX queries the count.
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
    (0..count)
        .map(|i| {
            // SAFETY: hdrop is valid CF_HDROP memory and i a valid index; no buffer queries the
            // length.
            let len = unsafe { DragQueryFileW(hdrop, i, None) } as usize;
            let mut buf = vec![0u16; len + 1];
            // SAFETY: as above; the buffer is sized from the reported length.
            let n = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) } as usize;
            PathBuf::from(OsString::from_wide(&buf[..n.min(len)]))
        })
        .collect()
}

/// Open clipboard, closed on drop.
pub(super) struct OpenedClipboard;

impl OpenedClipboard {
    /// Retries for about 0.5 s while another app holds the clipboard.
    pub(super) fn open(owner: Option<HWND>) -> Result<Self, PlatformError> {
        for _ in 0..25 {
            // SAFETY: owner is None or a window created on this thread.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(PlatformError::ClipboardBusy)
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: pairs with a successful OpenClipboard.
        if let Err(err) = unsafe { CloseClipboard() } {
            // Nothing to do in a drop, but a clipboard left open blocks every other program.
            log::warn!("clipboard: closing it failed: {err}");
        }
    }
}

/// Hidden window used only as clipboard owner; SetClipboardData fails after OpenClipboard(NULL).
struct MessageWindow(HWND);

impl MessageWindow {
    fn new() -> Result<Self, PlatformError> {
        // SAFETY: creates a message-only window (parent HWND_MESSAGE) with the built-in STATIC class.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("arke-clipboard"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }?;
        Ok(Self(hwnd))
    }
}

impl Drop for MessageWindow {
    fn drop(&mut self) {
        // A message-only window with no state; if it can't be destroyed it goes with the thread.
        // SAFETY: self.0 was created by this struct on the same thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

pub(super) fn drop_effect_format() -> u32 {
    // SAFETY: the argument is a static wide string.
    unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }
}

/// Shell data object, the same kind Explorer puts on the clipboard (CF_HDROP, Shell IDList
/// Array, file names, ...) plus Preferred DropEffect. Needed for Explorer's "Paste shortcut"
/// and apps like Outlook that only accept shell formats. Parsing network paths can block, so
/// call from a background thread with COM initialized.
pub(crate) fn shell_data_object(
    paths: &[PathBuf],
    cut: bool,
) -> Result<windows::Win32::System::Com::IDataObject, PlatformError> {
    use std::mem::ManuallyDrop;
    use windows::Win32::System::Com::{
        CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0,
        TYMED_HGLOBAL,
    };
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        BHID_DataObject, IShellItemArray, SHCreateShellItemArrayFromIDLists, SHParseDisplayName,
    };
    /// Parsed PIDLs, freed together.
    struct Pidls(Vec<*mut ITEMIDLIST>);
    impl Drop for Pidls {
        fn drop(&mut self) {
            for pidl in &self.0 {
                // SAFETY: allocated by SHParseDisplayName with CoTaskMemAlloc; freed once each.
                unsafe { CoTaskMemFree(Some(pidl.cast_const().cast())) };
            }
        }
    }
    if paths.is_empty() {
        return Err(PlatformError::ClipboardEmpty);
    }
    let mut pidls = Pidls(Vec::with_capacity(paths.len()));
    for path in paths {
        // Past `MAX_PATH`, by a form the shell can parse (#645).
        let name = wide(long_path::shell_form(path).as_os_str());
        let mut pidl = std::ptr::null_mut();
        // SAFETY: name is NUL-terminated; pidl is an out variable owned by Pidls on success.
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &raw mut pidl, 0, None) }?;
        pidls.0.push(pidl);
    }
    let list: Vec<*const ITEMIDLIST> = pidls.0.iter().map(|p| p.cast_const()).collect();
    // SAFETY: the PIDLs in list stay alive (Pidls) for the call; the array keeps its own copies.
    let array: IShellItemArray = unsafe { SHCreateShellItemArrayFromIDLists(&list) }?;
    // SAFETY: plain call on a valid array; the data object keeps its own copies.
    let object: IDataObject = unsafe { array.BindToHandler(None, &BHID_DataObject) }?;
    // Explorer uses COPY|LINK for copy and MOVE for cut.
    let effect = if cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY | DROPEFFECT_LINK
    };
    let mut mem = Global::new(&effect.to_le_bytes())?;
    let Some(handle) = mem.handle() else {
        return Err(PlatformError::GlobalMemory);
    };
    let format = FORMATETC {
        cfFormat: u16::try_from(drop_effect_format()).unwrap_or_default(),
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0.cast_unsigned(),
    };
    let medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0.cast_unsigned(),
        u: STGMEDIUM_0 {
            hGlobal: HGLOBAL(handle.0),
        },
        pUnkForRelease: ManuallyDrop::new(None),
    };
    // SAFETY: format and medium are valid for the call; with fRelease = true the data object
    // owns the memory on success.
    unsafe {
        object.SetData(
            std::ptr::from_ref(&format),
            std::ptr::from_ref(&medium),
            true,
        )
    }?;
    mem.release();
    Ok(object)
}

/// Puts a shell data object on the clipboard and flushes it (`OleFlushClipboard`) so the
/// data no longer depends on this thread or object staying alive.
fn set_clipboard_shell(files: &ClipboardFiles) -> Result<(), PlatformError> {
    use windows::Win32::System::Ole::{
        OleFlushClipboard, OleInitialize, OleSetClipboard, OleUninitialize,
    };
    // SAFETY: OLE init on this background thread, paired with OleUninitialize only on success.
    unsafe { OleInitialize(None) }?;
    let result = (|| {
        let object = shell_data_object(&files.paths, files.cut)?;
        // SAFETY: object is a valid data object; OLE is initialized on this thread.
        unsafe { OleSetClipboard(&object) }?;
        // SAFETY: OLE is initialized on this thread, which put the object on the clipboard.
        unsafe { OleFlushClipboard() }.map_err(PlatformError::from)
    })();
    // SAFETY: pairs with the successful OleInitialize above.
    unsafe { OleUninitialize() };
    result
}

/// Puts `files` on the clipboard, cut or copied, the way File Explorer does; returns the
/// clipboard's sequence number after it.
pub fn set_clipboard_files(files: &ClipboardFiles) -> Result<u32, PlatformError> {
    // Paths and drop effect at once, shell IDs only when a program asks for them: nothing is
    // parsed here, so thousands of files cost no more than a few.
    match lazy_clipboard::set(files) {
        Ok(seq) => return Ok(seq),
        Err(err) => log::info!("clipboard without delayed rendering: {err}"),
    }
    // Otherwise the shell data object (most formats); if e.g. a path can't be parsed, fall back
    // to a hand-built CF_HDROP.
    match set_clipboard_shell(files) {
        // SAFETY: only reads the sequence number.
        Ok(()) => return Ok(unsafe { GetClipboardSequenceNumber() }),
        Err(err) => log::info!("clipboard falling back to CF_HDROP: {err}"),
    }
    let mut hdrop = Global::new(&hdrop_bytes(&files.paths))?;
    // Explorer uses COPY|LINK for copy and MOVE for cut.
    let effect = if files.cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY | DROPEFFECT_LINK
    };
    let mut effect_mem = Global::new(&effect.to_le_bytes())?;
    let window = MessageWindow::new()?;
    {
        let _clipboard = OpenedClipboard::open(Some(window.0))?;
        // SAFETY: the clipboard is open on this thread.
        unsafe { EmptyClipboard() }?;
        // SAFETY: the clipboard is open on this thread; after SetClipboardData succeeds the
        // system owns the memory, hence release.
        unsafe { SetClipboardData(u32::from(CF_HDROP.0), hdrop.handle()) }?;
        hdrop.release();
        // SAFETY: as above.
        match unsafe { SetClipboardData(drop_effect_format(), effect_mem.handle()) } {
            Ok(_) => effect_mem.release(),
            // The files are on the clipboard; without the effect a paste copies them, even after
            // a cut.
            Err(err) => log::warn!("clipboard: no drop effect for the files: {err}"),
        }
    }
    // SAFETY: only reads the sequence number.
    Ok(unsafe { GetClipboardSequenceNumber() })
}

/// Before Arke exits: renders the clipboard formats no program has asked for yet, so the files
/// stay pasteable in full after Arke is gone. Does nothing if Arke put no files on the clipboard.
/// (Remote items, virtual files that can't be read without Arke, are the app's to take off.)
pub fn render_clipboard_on_quit() {
    lazy_clipboard::render_all_now();
}

/// Once Arke's last window closed and it waits in the background: makes the clipboard formats no
/// program has asked for yet and puts them there, on the clipboard's own thread, without waiting.
/// Programs reading the clipboard meanwhile (a paste, a Remote Desktop connection passing a copy
/// on) then never wait for Arke (#1888). Does nothing if Arke put no files on the clipboard.
pub fn render_clipboard_in_background() {
    lazy_clipboard::render_all_soon();
}

/// Puts `text` on the clipboard.
pub fn set_clipboard_text(text: &str) -> Result<(), PlatformError> {
    let units = wide(text);
    let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let mut mem = Global::new(&bytes)?;
    let window = MessageWindow::new()?;
    let _clipboard = OpenedClipboard::open(Some(window.0))?;
    // SAFETY: the clipboard is open on this thread.
    unsafe { EmptyClipboard() }?;
    // SAFETY: the clipboard is open on this thread; the system owns the memory on success.
    unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), mem.handle()) }?;
    mem.release();
    Ok(())
}

/// The files on the clipboard, and its sequence number; `None` when it holds none.
pub fn clipboard_files() -> Result<Option<(ClipboardFiles, u32)>, PlatformError> {
    // SAFETY: only queries the sequence number; the clipboard isn't opened.
    let seq = unsafe { GetClipboardSequenceNumber() };
    // Files Arke put there itself are known without opening it, which another program may hold
    // for a long while ([`lazy_clipboard::own_files`]).
    if let Some(files) = lazy_clipboard::own_files() {
        return Ok(Some((files, seq)));
    }
    // SAFETY: only queries the format; the clipboard isn't opened.
    let available = unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP.0)) }.is_ok();
    if !available {
        return Ok(None);
    }
    let _clipboard = OpenedClipboard::open(None)?;
    // The handles belong to the clipboard and are only read before it closes, never freed.
    // SAFETY: the clipboard is open.
    let Ok(handle) = (unsafe { GetClipboardData(u32::from(CF_HDROP.0)) }) else {
        return Ok(None);
    };
    let paths = parse_hdrop(HDROP(handle.0));
    // SAFETY: the clipboard is open.
    let cut = unsafe { GetClipboardData(drop_effect_format()) }
        .ok()
        .and_then(|h| {
            // SAFETY: clipboard memory, read while the clipboard is open.
            unsafe { global_u32(HGLOBAL(h.0)) }
        })
        .is_some_and(|effect| effect & DROPEFFECT_MOVE != 0);
    Ok((!paths.is_empty()).then_some((ClipboardFiles { paths, cut }, seq)))
}

/// The `u32` at the start of a block of global memory, `None` when the block is shorter (any
/// program can put a block of any size under the drop-effect format) or can't be locked.
///
/// # Safety
/// `mem` must be a valid HGLOBAL that stays valid during the call.
unsafe fn global_u32(mem: HGLOBAL) -> Option<u32> {
    // SAFETY: a valid HGLOBAL, as the caller guarantees.
    if unsafe { GlobalSize(mem) } < 4 {
        return None;
    }
    // SAFETY: a valid HGLOBAL, as the caller guarantees; unlocked below.
    let ptr = unsafe { GlobalLock(mem) }.cast::<u32>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the block is locked and at least 4 bytes long; read unaligned.
    let value = unsafe { ptr.read_unaligned() };
    // The last unlock reports itself as a failure (zero with NO_ERROR): nothing to check.
    // SAFETY: pairs with the GlobalLock above.
    let _ = unsafe { GlobalUnlock(mem) };
    Some(value)
}

/// Empties the clipboard if it still holds what it held at sequence number `seq` (cut files
/// that were moved).
pub fn clear_clipboard_if(seq: u32) {
    // SAFETY: only reads the sequence number. Clear only if unchanged, so content copied
    // later is kept.
    if unsafe { GetClipboardSequenceNumber() } != seq {
        return;
    }
    if let Ok(_clipboard) = OpenedClipboard::open(None) {
        // SAFETY: the clipboard is open.
        if let Err(err) = unsafe { EmptyClipboard() } {
            // The moved files stay on the clipboard; a paste of them finds nothing to move.
            log::debug!("clipboard: clearing it failed: {err}");
        }
    }
}

/// The clipboard's sequence number, which changes whenever its content does.
pub fn clipboard_seq() -> u32 {
    // SAFETY: only reads the sequence number; non-blocking.
    unsafe { GetClipboardSequenceNumber() }
}

/// Whether the clipboard offers files, on disk or virtual. Doesn't open it.
pub fn clipboard_has_files() -> bool {
    // SAFETY: only checks format availability; non-blocking.
    unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP.0)) }.is_ok()
        || crate::windows::virtual_drop::clipboard_has_virtual_files()
}

/// The registered `PNG` clipboard format, which programs that keep a picture's transparency offer.
fn png_format() -> u32 {
    static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *FORMAT.get_or_init(|| {
        // SAFETY: the argument is a static wide string.
        unsafe { RegisterClipboardFormatW(w!("PNG")) }
    })
}

/// Whether a clipboard format is offered. Doesn't open the clipboard.
fn offers(format: u32) -> bool {
    // SAFETY: only checks format availability; non-blocking.
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// Whether the clipboard offers a picture or text (#675). A format check only: the clipboard
/// isn't opened and nothing is read, so it is fine to ask while a menu opens.
pub fn clipboard_has_data() -> bool {
    offers(png_format()) || offers(u32::from(CF_DIB.0)) || offers(u32::from(CF_UNICODETEXT.0))
}

/// The picture or text on the clipboard (a picture first, as the more specific of the two);
/// `None` when it holds neither, or only empty text. Background thread.
pub fn clipboard_data() -> Result<Option<ClipboardData>, PlatformError> {
    let (png, dib, text) = (
        png_format(),
        u32::from(CF_DIB.0),
        u32::from(CF_UNICODETEXT.0),
    );
    if !(offers(png) || offers(dib) || offers(text)) {
        return Ok(None);
    }
    let _clipboard = OpenedClipboard::open(None)?;
    // The handles belong to the clipboard and are only read before it closes, never freed.
    let read = |format: u32| {
        // SAFETY: the clipboard is open.
        let handle = unsafe { GetClipboardData(format) }.ok()?;
        // SAFETY: clipboard memory, read while the clipboard is open.
        unsafe { global_bytes(HGLOBAL(handle.0)) }
    };
    if offers(png)
        && let Some(bytes) = read(png)
    {
        return Ok(Some(ClipboardData::Png(bytes)));
    }
    if offers(dib)
        && let Some(bytes) = read(dib)
    {
        return Ok(Some(ClipboardData::Dib(bytes)));
    }
    if offers(text)
        && let Some(bytes) = read(text)
    {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|&unit| unit != 0)
            .collect();
        if !units.is_empty() {
            return Ok(Some(ClipboardData::Text(String::from_utf16_lossy(&units))));
        }
    }
    Ok(None)
}

/// A copy of a block of global memory, `None` when it can't be locked.
///
/// # Safety
/// `mem` must be a valid HGLOBAL that stays valid during the call.
unsafe fn global_bytes(mem: HGLOBAL) -> Option<Vec<u8>> {
    // SAFETY: a valid HGLOBAL, as the caller guarantees.
    let size = unsafe { GlobalSize(mem) };
    // SAFETY: a valid HGLOBAL, as the caller guarantees; unlocked below.
    let ptr = unsafe { GlobalLock(mem) }.cast::<u8>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the block is locked and `size` bytes long.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
    // The last unlock reports itself as a failure (zero with NO_ERROR): nothing to check.
    // SAFETY: pairs with the GlobalLock above.
    let _ = unsafe { GlobalUnlock(mem) };
    Some(bytes)
}

#[cfg(test)]
mod shell_clipboard_tests {
    use super::*;
    use crate::windows::fileops::Com;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};

    /// Shell data object, inspected without the clipboard: CF_HDROP with the same paths,
    /// Shell IDList Array, and the cut marker.
    #[test]
    fn shell_data_object_has_files_ids_and_the_cut_flag() {
        let tmp_dir = crate::windows::long_tempdir("arke-clip-");
        let dir = tmp_dir.path().to_path_buf();
        let a = dir.join("a.txt");
        // Non-ASCII on purpose: paths must survive the data object intact.
        let b = dir.join("b 報告.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let _com = Com::init().unwrap();
        let object = shell_data_object(&[a.clone(), b.clone()], true).unwrap();
        let format = |cf: u16| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0.cast_unsigned(),
        };
        // SAFETY: registers (or looks up) a format name.
        let ids = unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) };
        // SAFETY: format is valid for the call.
        let offered = unsafe { object.QueryGetData(&format(ids as u16)) };
        assert!(offered.is_ok(), "Shell IDList Array");
        // SAFETY: format is valid for the call; the medium is released below.
        let mut medium = unsafe { object.GetData(&format(CF_HDROP.0)) }.unwrap();
        // SAFETY: a CF_HDROP medium holds an HGLOBAL.
        let hdrop = unsafe { medium.u.hGlobal };
        let paths = parse_hdrop(HDROP(hdrop.0));
        assert_eq!(paths, [a, b]);
        // SAFETY: releases the medium GetData returned, once.
        unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&raw mut medium) };
        // SAFETY: format is valid for the call; the HGLOBAL is only read.
        let effect = unsafe { object.GetData(&format(drop_effect_format() as u16)) }.unwrap();
        // SAFETY: a drop effect medium holds an HGLOBAL.
        let effect = unsafe { effect.u.hGlobal };
        // SAFETY: a valid HGLOBAL; unlocked below.
        let ptr = unsafe { GlobalLock(effect) }.cast::<u32>();
        // SAFETY: the block is locked and holds the drop effect; read unaligned.
        let value = unsafe { ptr.read_unaligned() };
        assert_eq!(value & DROPEFFECT_MOVE, DROPEFFECT_MOVE, "cut");
        // The last unlock reports itself as a failure (zero with NO_ERROR): nothing to check.
        // SAFETY: pairs with the GlobalLock above.
        let _ = unsafe { GlobalUnlock(effect) };
    }

    /// CF_HDROP round trip without touching the system clipboard.
    #[test]
    fn hdrop_round_trip() {
        // Non-ASCII and spaces on purpose: the UTF-16 encoding is what's under test.
        let paths = vec![
            PathBuf::from(r"C:\Users\測試\報告 2026.docx"),
            PathBuf::from(r"\\server\share\a b.txt"),
        ];
        let global = Global::new(&hdrop_bytes(&paths)).unwrap();
        let parsed = parse_hdrop(HDROP(global.0.unwrap().0));
        assert_eq!(parsed, paths);
    }

    /// A drop-effect block shorter than a `u32`, as another program may put on the clipboard,
    /// reads as no effect instead of past its end.
    #[test]
    fn short_drop_effect_is_ignored() {
        let short = Global::new(&[2, 0]).unwrap();
        // SAFETY: a valid HGLOBAL, alive until the end of the test.
        assert_eq!(unsafe { global_u32(short.0.unwrap()) }, None);
        let full = Global::new(&DROPEFFECT_MOVE.to_le_bytes()).unwrap();
        // SAFETY: a valid HGLOBAL, alive until the end of the test.
        let read = unsafe { global_u32(full.0.unwrap()) };
        assert_eq!(read, Some(DROPEFFECT_MOVE));
    }
}

}

mod drag {
//! Dragging files out to other programs: the data object, Windows' drag loop, and the drop
//! source that hands the drag back to Arke when the cursor returns to its window.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use arke_core::wide;
use windows::Win32::Foundation::{HGLOBAL, HWND, POINT};
use windows::Win32::System::Ole::CF_HDROP;
use windows::core::PCWSTR;

use super::clipboard::{Global, hdrop_bytes};
use crate::error::PlatformError;
use crate::windows::long_path;

/// Drags files out to other apps (browser uploads, mail attachments, Explorer, desktop).
///
/// The data object carries CF_HDROP, plus Shell IDList Array for files on local drives (see
/// [`drag_data_object`]). The drop target picks copy, move or link.
///
/// Call on the UI thread (GPUI has called OleInitialize) while the left button is down, with
/// GPUI told the modal drag loop runs (`gpui_windows::begin_modal_drag`).
/// Runs Windows' modal drag loop until drop or cancel; the window keeps repainting.
/// Returns what the target did, or `None` if nothing was dropped. `image` is the
/// precomputed drag image. `after_lost_press`: see the app's `Shell::drag_out`.
pub fn drag_out(
    paths: &[PathBuf],
    offers: crate::types::DragOffers,
    image: Option<&crate::types::DragImage>,
    after_lost_press: bool,
) -> Result<Option<DragOutcome>, PlatformError> {
    use windows::Win32::System::Ole::{
        DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
    };

    if paths.is_empty() {
        return Ok(None);
    }
    let effect = |offered: bool, effect: DROPEFFECT| if offered { effect } else { DROPEFFECT_NONE };
    let effects = DROPEFFECT(
        effect(offers.copy, DROPEFFECT_COPY).0
            | effect(offers.moves, DROPEFFECT_MOVE).0
            | effect(offers.links, DROPEFFECT_LINK).0,
    );
    let data = DragData::new(paths)?;
    drag_object_out(&data.object, image, after_lost_press, effects)
}

/// What a drag of local files offers the program they are dropped on, for as long as it runs.
struct DragData {
    object: windows::Win32::System::Com::IDataObject,
    _background: BackgroundDrop,
}

impl DragData {
    fn new(paths: &[PathBuf]) -> Result<Self, PlatformError> {
        let background = BackgroundDrop::allow();
        let object = drag_data_object(paths)?;
        add_hdrop(&object, paths)?;
        Ok(Self {
            object,
            _background: background,
        })
    }
}

/// Lets the program files are dropped on copy them in the background while this lives (#1583).
///
/// The shell's data object offers that (`IDataObjectAsyncCapability`) only on a thread with a
/// thread reference, and without one ignores `SetAsyncMode` and still reports success. File
/// Explorer then copies within its `Drop`, and it and Arke, waiting in the drag loop, both stand
/// still until the last byte. Set for the drag only, so no other shell call on this thread starts
/// to work differently.
struct BackgroundDrop {
    before: Option<windows::core::IUnknown>,
}

impl BackgroundDrop {
    fn allow() -> Self {
        use std::cell::OnceCell;
        use windows::Win32::UI::Shell::{SHCreateThreadRef, SHGetThreadRef, SHSetThreadRef};
        use windows::core::IUnknown;

        thread_local! {
            /// This thread's reference, with the count it keeps. Made once and kept: a copy may
            /// hold on to it after the drag is over.
            static REFERENCE: OnceCell<Option<IUnknown>> = const { OnceCell::new() };
        }
        // SAFETY: a plain query about this thread; fails when it has no reference.
        let before = unsafe { SHGetThreadRef() }.ok();
        REFERENCE.with(|reference| {
            let reference = reference.get_or_init(|| {
                let count: &'static mut i32 = Box::leak(Box::new(0));
                let mut made = None;
                // SAFETY: the count is never freed, so it outlives the reference; made is a valid
                // out pointer.
                unsafe { SHCreateThreadRef(count, &raw mut made) }.ok()?;
                made
            });
            // Without it the drag still works, as it did: the drop just isn't in the background.
            // SAFETY: a valid reference of this thread, which the thread-local keeps alive.
            if let Err(err) = unsafe { SHSetThreadRef(reference.as_ref()) } {
                log::info!("drag out: the drop can't go on in the background: {err}");
            }
        });
        Self { before }
    }
}

impl Drop for BackgroundDrop {
    fn drop(&mut self) {
        // SAFETY: puts back what this thread had before the drag, a valid reference or none.
        let _ = unsafe { windows::Win32::UI::Shell::SHSetThreadRef(self.before.as_ref()) };
    }
}

/// Reads the shell's own IDs of Recycle Bin `items`, so they can be dragged out to other programs
/// as the shell's items (see [`drag_out_recycled`]): a program that takes them moves them out of
/// the bin by the shell's own way, which is what File Explorer's bin does. Walks the bin's
/// listing, so it runs in the background (COM is set up here), when the drag starts. Fails when
/// an item isn't found (it was restored or deleted meanwhile).
pub fn recycle_ids(
    items: &[crate::types::RecycledItem],
) -> Result<crate::types::RecycleIds, PlatformError> {
    use std::collections::HashMap;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::Common::{ITEMIDLIST, STRRET};
    use windows::Win32::UI::Shell::{
        FOLDERID_RecycleBinFolder, IEnumIDList, ILGetSize, IShellFolder, SHCONTF_FOLDERS,
        SHCONTF_INCLUDEHIDDEN, SHCONTF_NONFOLDERS, SHGDN_FORPARSING, SHGetDesktopFolder,
        SHGetKnownFolderIDList, StrRetToStrW,
    };
    use windows::core::PWSTR;

    /// The bytes of an ID list, terminator included.
    ///
    /// # Safety
    /// `pidl` is a valid, zero-terminated ID list.
    unsafe fn bytes(pidl: *const ITEMIDLIST) -> Vec<u8> {
        // SAFETY: guaranteed by the caller.
        let size = unsafe { ILGetSize(Some(pidl)) } as usize;
        // SAFETY: ILGetSize says how many bytes the list takes.
        unsafe { std::slice::from_raw_parts(pidl.cast::<u8>(), size) }.to_vec()
    }

    let _com = super::Com::init()?;
    // `$R` items are found by their names in the bin: unique enough among one user's bins.
    let wanted: HashMap<String, usize> = items
        .iter()
        .enumerate()
        .filter_map(|(ix, item)| {
            let name = Path::new(&item.now).file_name()?.to_str()?.to_lowercase();
            Some((name, ix))
        })
        .collect();
    let mut children: Vec<Vec<u8>> = vec![Vec::new(); items.len()];
    // SAFETY: plain call; the ID list it returns is freed below.
    let folder_id = unsafe { SHGetKnownFolderIDList(&FOLDERID_RecycleBinFolder, 0, None) }?;
    let walked = (|| -> Result<(), PlatformError> {
        // SAFETY: plain COM calls on this thread, where COM is initialized; folder_id is valid.
        let desktop = unsafe { SHGetDesktopFolder() }?;
        // SAFETY: as above.
        let folder: IShellFolder = unsafe { desktop.BindToObject(folder_id, None) }?;
        let mut list: Option<IEnumIDList> = None;
        let flags =
            (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0 | SHCONTF_INCLUDEHIDDEN.0).cast_unsigned();
        // SAFETY: list is a valid out pointer.
        if unsafe { folder.EnumObjects(HWND::default(), flags, &raw mut list) }.is_err() {
            return Ok(());
        }
        let Some(list) = list else {
            return Ok(());
        };
        let mut found = 0usize;
        while found < children.len() {
            let mut child = [std::ptr::null_mut::<ITEMIDLIST>()];
            let mut got = 0u32;
            // SAFETY: one slot to fill and a count, both ours; the child ID is freed below.
            if unsafe { list.Next(&mut child, Some(&raw mut got)) }.is_err() || got == 0 {
                break;
            }
            let mut name = STRRET::default();
            let mut text = PWSTR::null();
            // SAFETY: child[0] is a valid child ID of folder; the out pointers are ours.
            let named = unsafe { folder.GetDisplayNameOf(child[0], SHGDN_FORPARSING, &raw mut name) }
                .is_ok()
                // SAFETY: as above; StrRetToStrW frees the STRRET's own string.
                && unsafe { StrRetToStrW(&raw mut name, Some(child[0].cast_const()), &raw mut text) }
                    .is_ok();
            let parsed = named
                // SAFETY: a NUL-terminated string the call allocated.
                .then(|| unsafe { text.to_string() }.ok())
                .flatten();
            if named {
                // SAFETY: allocated with CoTaskMemAlloc for this caller; not used after this.
                unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
            }
            let hit = parsed
                .and_then(|full| {
                    let file_name = full.rsplit('\\').next()?.to_lowercase();
                    wanted.get(&file_name).copied()
                })
                .filter(|&ix| children[ix].is_empty());
            if let Some(ix) = hit {
                // SAFETY: child[0] is a valid, zero-terminated ID the shell gave us.
                children[ix] = unsafe { bytes(child[0]) };
                found += 1;
            }
            // SAFETY: allocated by the shell with the COM allocator; freed once, here.
            unsafe { CoTaskMemFree(Some(child[0].cast_const().cast())) };
        }
        Ok(())
    })();
    // SAFETY: folder_id is valid; the bytes below are a copy.
    let folder = unsafe { bytes(folder_id) };
    // SAFETY: allocated by the shell with the COM allocator; freed once, here.
    unsafe { CoTaskMemFree(Some(folder_id.cast_const().cast())) };
    walked?;
    if let Some(ix) = children.iter().position(Vec::is_empty) {
        return Err(PlatformError::Missing {
            name: items[ix].name.clone(),
        });
    }
    Ok(crate::types::RecycleIds { folder, children })
}

/// Drags Recycle Bin items out to other programs as the shell's own items (File Explorer's way):
/// the bin's data object for `ids` ([`recycle_ids`]), offering a move only, since the bin has no
/// copy. A program that takes them restores them where they were let go. UI thread (see
/// [`drag_out`]).
pub fn drag_out_recycled(
    ids: &crate::types::RecycleIds,
    image: Option<&crate::types::DragImage>,
    after_lost_press: bool,
) -> Result<Option<DragOutcome>, PlatformError> {
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::DROPEFFECT_MOVE;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{IShellFolder, SHGetDesktopFolder};

    if ids.folder.is_empty() || ids.children.is_empty() {
        return Ok(None);
    }
    let folder_id = ids.folder.as_ptr().cast::<ITEMIDLIST>();
    let children: Vec<*const ITEMIDLIST> = ids
        .children
        .iter()
        .map(|child| child.as_ptr().cast::<ITEMIDLIST>())
        .collect();
    // SAFETY: a plain shell call with no arguments.
    let desktop = unsafe { SHGetDesktopFolder() }?;
    // SAFETY: folder_id is a whole, zero-terminated ID list (ITEMIDLIST is byte-aligned) that
    // outlives the call.
    let folder: IShellFolder = unsafe { desktop.BindToObject(folder_id, None) }?;
    // SAFETY: the children are whole, zero-terminated ID lists relative to the folder that outlive
    // the call; the data object keeps its own copies.
    let data: IDataObject = unsafe { folder.GetUIObjectOf(HWND::default(), &children, None) }?;
    drag_object_out(&data, image, after_lost_press, DROPEFFECT_MOVE)
}

/// Runs Windows' drag loop for `data`, offering `effects` to the drop target (see
/// [`drag_out`]). UI thread, with GPUI told the modal drag loop runs.
pub fn drag_object_out(
    data: &windows::Win32::System::Com::IDataObject,
    image: Option<&crate::types::DragImage>,
    after_lost_press: bool,
    effects: windows::Win32::System::Ole::DROPEFFECT,
) -> Result<Option<DragOutcome>, PlatformError> {
    run_drag(data, image, after_lost_press, effects, None)
}

/// The window under the pointer of a drag out, and what its program says to the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Over {
    /// Its top-level window.
    pub window: isize,
    /// It is Windows' own: File Explorer, the desktop or the taskbar.
    pub explorer: bool,
    /// Its program would take the data.
    pub takes: bool,
}

/// How long a program has to turn a drag down before it is taken at its word: browsers say no as
/// the pointer enters, and yes once their page has answered.
const REFUSED_FOR: std::time::Duration = std::time::Duration::from_millis(200);

/// What the program under the pointer of a watched drag answered, window by window.
#[derive(Default)]
struct Answers {
    window: isize,
    explorer: bool,
    /// Since when it turns the data down, while it does.
    refused: Option<std::time::Instant>,
    /// The last answer passed on.
    told: Option<bool>,
}

impl Answers {
    /// The program of `window` answered whether it `takes` the data. Returns what is new about
    /// it: another window, or another answer, a refusal only once it lasted [`REFUSED_FOR`].
    fn answered(
        &mut self,
        window: isize,
        explorer: impl FnOnce() -> bool,
        takes: bool,
        now: std::time::Instant,
    ) -> Option<Over> {
        if self.window != window {
            *self = Self {
                window,
                explorer: explorer(),
                refused: None,
                told: None,
            };
        }
        if takes {
            self.refused = None;
        }
        let refuses = !takes && now.duration_since(*self.refused.get_or_insert(now)) >= REFUSED_FOR;
        self.tell(!refuses)
    }

    /// The button was let go: a refusal counts now, however short.
    fn released(&mut self) -> Option<Over> {
        self.refused.and_then(|_| self.tell(false))
    }

    fn tell(&mut self, takes: bool) -> Option<Over> {
        (self.told.replace(takes) != Some(takes)).then_some(Over {
            window: self.window,
            explorer: self.explorer,
            takes,
        })
    }
}

/// Follows a drag whose data may change on the way ([`drag_object_out_watched`]).
pub struct DragWatch {
    /// Set once the button was let go over a window: what its program asks for from then on is
    /// for the drop, not to see what is being dragged.
    pub dropped: Rc<std::cell::Cell<bool>>,
    /// Asked whenever the pointer is over another window, or its program answers differently.
    /// `true` ends this drag as [`DragOutcome::Again`].
    pub change: Box<dyn Fn(Over) -> bool>,
    /// This drag goes on from one that ended so: the button is down and the pointer off Arke.
    pub goes_on: bool,
}

/// [`drag_object_out`] with `watch`, which may ask to go on with other data: a program is only
/// told what a drag holds as the pointer enters its window, so changing that takes a new drag.
pub fn drag_object_out_watched(
    data: &windows::Win32::System::Com::IDataObject,
    image: Option<&crate::types::DragImage>,
    after_lost_press: bool,
    effects: windows::Win32::System::Ole::DROPEFFECT,
    watch: DragWatch,
) -> Result<Option<DragOutcome>, PlatformError> {
    run_drag(data, image, after_lost_press, effects, Some(watch))
}

fn run_drag(
    data: &windows::Win32::System::Com::IDataObject,
    image: Option<&crate::types::DragImage>,
    after_lost_press: bool,
    effects: windows::Win32::System::Ole::DROPEFFECT,
    watch: Option<DragWatch>,
) -> Result<Option<DragOutcome>, PlatformError> {
    use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows::Win32::UI::Shell::SHDoDragDrop;

    if let Some(image) = image {
        crate::windows::dragimage::attach(data, image);
    }
    // Custom drop source: cancel when the cursor returns to the Arke window so Arke's
    // internal drag can take over.
    let home = drag_home();
    let source = drag_source::ReturnAware::new(home, after_lost_press, watch);
    let returned = Rc::clone(&source.returned);
    let (end, target) = (Rc::clone(&source.end), Rc::clone(&source.target));
    let source: windows::Win32::System::Ole::IDropSource = source.into();
    // SAFETY: SHDoDragDrop runs on the UI thread, which is OLE-initialized.
    let effect = unsafe { SHDoDragDrop(None, data, &source, effects) };
    let effect = match effect {
        Ok(effect) => effect,
        Err(err) => {
            log::info!("drag out: failed to run: {err}");
            return Err(err.into());
        }
    };
    log::info!(
        "{}",
        end_line(end.get(), target.borrow().as_deref(), effect.0)
    );
    if end.get() == End::Again {
        return Ok(Some(DragOutcome::Again));
    }
    if returned.get() {
        // Arke's drag goes on: it takes the mouse back, so it still sees the pointer when it
        // goes on over another program's window on top of Arke (the one it was dragged to over
        // the taskbar) and hands the drag out again there, and sees the release. Without it,
        // the pointer over that window reached nobody, and the drop went nowhere (#1261).
        // SAFETY: home is a window of this thread; a button is down, so the capture holds over
        // other programs' windows too.
        unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(home);
        }
        return Ok(Some(DragOutcome::Returned));
    }
    Ok(if effect.0 & DROPEFFECT_MOVE.0 != 0 {
        Some(DragOutcome::Moved)
    } else if effect.0 & (DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0) != 0 {
        Some(DragOutcome::Copied)
    } else {
        None
    })
}

/// How a drag out ended, as far as the drop source could tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Windows ended it without asking the source to: the drag lost capture, or another program
    /// took the mouse.
    Open,
    /// Esc.
    Escape,
    /// The button was released before the hand-over was seen.
    ReleasedEarly,
    /// Dropped on a window.
    Dropped,
    /// The pointer came back over Arke, whose own drag goes on.
    HandedBack,
    /// It goes on as another drag, with other data ([`DragWatch::change`]).
    Again,
}

/// The one log line a drag out ends with: where it was dropped (the program's file name) and what
/// the target answered, or why it didn't end in a drop. `effect` is the target's answer.
fn end_line(end: End, target: Option<&str>, effect: u32) -> String {
    match end {
        End::Dropped if effect == 0 => format!(
            "drag out: dropped on {}, no effect (it refused it, or moves the files itself)",
            target.unwrap_or("an unknown program")
        ),
        End::Dropped => format!(
            "drag out: dropped on {}, effect {effect:#x}",
            target.unwrap_or("an unknown program")
        ),
        End::Escape => "drag out: cancelled with Esc".to_owned(),
        End::ReleasedEarly => {
            "drag out: cancelled, the button was released before the hand-over was seen".to_owned()
        }
        End::HandedBack => "drag out: back over Arke, its own drag goes on".to_owned(),
        End::Again => "drag out: goes on with other data".to_owned(),
        End::Open => format!(
            "drag out: ended by Windows with no drop (capture lost or another program took the \
             mouse), effect {effect:#x}"
        ),
    }
}

/// The file name of the program that owns the window `hwnd` ("notepad.exe"), `None` when it can't
/// be told (a protected process).
fn exe_of_window(hwnd: HWND) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    use windows::core::{Owned, PWSTR};
    let mut pid = 0u32;
    // SAFETY: a plain window query with a valid out pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == 0 {
        return None;
    }
    // SAFETY: query-only access; no pointers.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    // SAFETY: OpenProcess returned a new handle that only this function holds.
    let process = unsafe { Owned::new(process) };
    let mut buf = [0u16; 1024];
    let mut len = u32::try_from(buf.len()).unwrap_or(0);
    // SAFETY: buf is writable for `len` characters; the handle is open with query access.
    unsafe {
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .ok()?;
    let full = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
    full.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// The top-level window under the cursor.
fn root_at_cursor() -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, WindowFromPoint,
    };
    let mut cursor = POINT::default();
    // SAFETY: a plain query with a valid out pointer.
    unsafe { GetCursorPos(&raw mut cursor) }.ok()?;
    // SAFETY: a plain window query.
    let hit = unsafe { WindowFromPoint(cursor) };
    if hit.is_invalid() {
        return None;
    }
    // SAFETY: a plain window query; hit is a valid window handle.
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    Some(if root.is_invalid() { hit } else { root })
}

/// The program under the cursor, for the log of a drop: the top-level window there.
fn program_at_cursor() -> Option<String> {
    exe_of_window(root_at_cursor()?)
}

/// The Arke window the drag started in: the one holding the mouse since the press. A press on a
/// window behind another program doesn't activate it (like Explorer, so the window doesn't cover
/// the drop target), so the active window can be none; it is the fallback.
fn drag_home() -> HWND {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
    // SAFETY: a plain query about this thread's windows.
    let captured = unsafe { GetCapture() };
    if captured.is_invalid() {
        // SAFETY: a plain query about this thread's windows.
        unsafe { GetActiveWindow() }
    } else {
        // SAFETY: a plain query about a window of this thread.
        unsafe { GetAncestor(captured, GA_ROOT) }
    }
}

/// Puts the paths on `data` as CF_HDROP, the format most drop targets read.
fn add_hdrop(
    data: &windows::Win32::System::Com::IDataObject,
    paths: &[PathBuf],
) -> Result<(), PlatformError> {
    use std::mem::ManuallyDrop;
    use windows::Win32::System::Com::{
        DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
    };
    let mut mem = Global::new(&hdrop_bytes(paths))?;
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0.cast_unsigned(),
    };
    let Some(handle) = mem.handle() else {
        return Err(PlatformError::GlobalMemory);
    };
    let medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0.cast_unsigned(),
        u: STGMEDIUM_0 {
            hGlobal: HGLOBAL(handle.0),
        },
        pUnkForRelease: ManuallyDrop::new(None),
    };
    // SAFETY: the data object takes ownership of the HGLOBAL once SetData succeeds
    // (fRelease = true); format and medium are valid for the call.
    unsafe {
        data.SetData(
            std::ptr::from_ref(&format),
            std::ptr::from_ref(&medium),
            true,
        )
    }?;
    mem.release();
    Ok(())
}

/// The data object for a drag, before CF_HDROP is added. For files on local drives it also
/// carries Shell IDList Array, as Explorer's drags do: some targets take only that, such as
/// shortcuts on launcher toolbars (#109). `SHCreateDataObject` builds the shell's own object from
/// the PIDLs without binding any handler for the items (Explorer's `GetUIObjectOf` can load a
/// file type's data handler), so no third-party code loads. Network paths keep the plain object:
/// parsing them could wait on the network, and this runs on the UI thread.
///
/// Items of one folder are given as that folder plus one-level child IDs, so the object has the
/// shape of the one Explorer's folder hands out for the same files: a target may expect every ID
/// to be a direct child of the folder in the array, as it always is in Explorer's drags.
/// Items from different folders (search results) use the desktop as the folder and full IDs.
fn drag_data_object(
    paths: &[PathBuf],
) -> windows::core::Result<windows::Win32::System::Com::IDataObject> {
    use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        ILFindLastID, IPersistFolder2, SHBindToParent, SHCreateDataObject, SHParseDisplayName,
    };
    struct Pidls(Vec<*mut ITEMIDLIST>);
    impl Drop for Pidls {
        fn drop(&mut self) {
            for pidl in &self.0 {
                // SAFETY: allocated with CoTaskMemAlloc (SHParseDisplayName, GetCurFolder);
                // freed once each.
                unsafe { CoTaskMemFree(Some(pidl.cast_const().cast())) };
            }
        }
    }
    let plain = || {
        // SAFETY: an empty shell data object, no items, nothing loaded.
        unsafe { SHCreateDataObject::<_, IDataObject>(None, None, None::<&IDataObject>) }
    };
    if paths.iter().any(|p| crate::windows::is_network_path(p)) {
        return plain();
    }
    let parse = |path: &Path| {
        // Past `MAX_PATH`, by a form the shell can parse (#645).
        let name = wide(long_path::shell_form(path).as_os_str());
        let mut pidl = std::ptr::null_mut();
        // SAFETY: name is NUL-terminated; pidl is an out variable, owned by the caller on success.
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &raw mut pidl, 0, None) }
            .ok()
            .map(|()| pidl)
    };
    let mut pidls = Pidls(Vec::with_capacity(paths.len() + 1));
    for path in paths {
        let Some(pidl) = parse(path) else {
            return plain();
        };
        pidls.0.push(pidl);
    }
    // The folder's ID as the folder itself gives it (what Explorer's drags carry), which can be
    // shorter than the parsed path's.
    let folder = common_parent(paths).and_then(|_| {
        // SAFETY: the first item's PIDL is valid (Pidls owns it).
        let parent = unsafe { SHBindToParent::<IPersistFolder2>(pidls.0[0].cast_const(), None) };
        let pidl = parent
            // SAFETY: plain call on a valid folder; the folder's copy of its own ID is
            // CoTaskMemAlloc'ed and freed with the others (Pidls).
            .and_then(|folder| unsafe { folder.GetCurFolder() })
            .ok()?;
        pidls.0.push(pidl);
        Some(pidl)
    });
    let last_id = |pidl: &*mut ITEMIDLIST| {
        // SAFETY: pidl is a valid, zero-terminated list from SHParseDisplayName; its last ID
        // points into it and stays valid while Pidls is alive.
        unsafe { ILFindLastID(pidl.cast_const()) }.cast_const()
    };
    let (folder, list): (*const ITEMIDLIST, Vec<*const ITEMIDLIST>) = match folder {
        Some(folder) => (
            folder.cast_const(),
            pidls.0[..paths.len()].iter().map(last_id).collect(),
        ),
        // The desktop (an empty PIDL) as the folder, so full PIDLs are its children and items
        // from different folders go in one object.
        None => (
            DESKTOP_PIDL.as_ptr().cast::<ITEMIDLIST>(),
            pidls.0.iter().map(|p| p.cast_const()).collect(),
        ),
    };
    // SAFETY: the folder and item IDs stay alive (Pidls, or the static empty list) for the call,
    // and the data object keeps its own copy.
    unsafe { SHCreateDataObject::<_, IDataObject>(Some(folder), Some(&list), None::<&IDataObject>) }
        .or_else(|_| plain())
}

/// An empty ITEMIDLIST (the desktop): just its zero terminator.
static DESKTOP_PIDL: [u16; 1] = [0];

/// The folder all `paths` are directly in, if there is one (a drive root has none).
pub(super) fn common_parent(paths: &[PathBuf]) -> Option<&Path> {
    let (first, rest) = paths.split_first()?;
    let parent = first.parent().filter(|p| !p.as_os_str().is_empty())?;
    rest.iter()
        .all(|p| p.parent() == Some(parent))
        .then_some(parent)
}

/// Whether Esc is down now, or was pressed since this was last asked.
pub fn escape_pressed() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
    // SAFETY: a plain key state query.
    unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) != 0 }
}

/// Whether the top-level window under the cursor is another one than `home`: another program's
/// window on top of Arke (a launcher toolbar, an always-on-top window), or outside Arke
/// altogether. Windows that ignore the mouse (the drag image) aren't counted.
pub fn other_window_at_cursor(home: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, WindowFromPoint,
    };
    if home.is_invalid() {
        return false;
    }
    let mut cursor = POINT::default();
    // SAFETY: a plain query with a valid out pointer.
    if unsafe { GetCursorPos(&raw mut cursor) }.is_err() {
        return false;
    }
    // SAFETY: a plain window query.
    let hit = unsafe { WindowFromPoint(cursor) };
    if hit.is_invalid() {
        return false;
    }
    // SAFETY: a plain window query; hit is a valid window handle.
    unsafe { GetAncestor(hit, GA_ROOT) != home }
}

/// For the log: the cursor, the window under it and its top-level window, and `home` (#1261).
fn cursor_window_note(home: HWND) -> String {
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, WindowFromPoint,
    };
    let class = |hwnd: HWND| {
        let mut buf = [0u16; 64];
        // SAFETY: a plain window query into a buffer of the given size.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        String::from_utf16_lossy(&buf[..usize::try_from(len).unwrap_or(0)])
    };
    let mut cursor = POINT::default();
    // SAFETY: a plain query with a valid out pointer.
    let _ = unsafe { GetCursorPos(&raw mut cursor) };
    // SAFETY: plain window queries.
    let hit = unsafe { WindowFromPoint(cursor) };
    // SAFETY: as above.
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    format!(
        "cursor {},{}; window {:?} {}; top-level {:?} {}; home {:?}",
        cursor.x,
        cursor.y,
        hit.0,
        class(hit),
        root.0,
        class(root),
        home.0
    )
}

/// The top-level window under the cursor and the cursor in its client area (physical pixels).
pub fn window_at_cursor() -> Option<(isize, (i32, i32))> {
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, WindowFromPoint,
    };
    let mut cursor = POINT::default();
    // SAFETY: a plain query with a valid out pointer.
    unsafe { GetCursorPos(&raw mut cursor) }.ok()?;
    // SAFETY: a plain window query.
    let hit = unsafe { WindowFromPoint(cursor) };
    if hit.is_invalid() {
        return None;
    }
    // SAFETY: a plain window query; hit is a valid window handle.
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    if root.is_invalid() {
        return None;
    }
    // SAFETY: root is a valid window handle; cursor is a valid in/out pointer.
    if !unsafe { ScreenToClient(root, &raw mut cursor) }.as_bool() {
        return None;
    }
    Some((root.0 as isize, (cursor.x, cursor.y)))
}

/// What the drop target did with dragged-out files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragOutcome {
    /// The target copied (or linked) them.
    Copied,
    /// The target moved them.
    Moved,
    /// Dragged back onto the Arke window; the Windows drag was cancelled.
    Returned,
    /// Ended to go on as another drag, with other data ([`DragWatch::change`]).
    Again,
}

/// Drop source for dragging out. Behaves like the system default (Esc cancels, releasing
/// the button drops, default cursors), but also cancels once the cursor is back inside the
/// Arke client area so Arke's own drag takes over. Otherwise GPUI reports every drop as a
/// copy and drop targets don't highlight. `#[implement]` output trips two pedantic lints,
/// allowed for this module.
#[expect(
    clippy::ref_as_ptr,
    clippy::inline_always,
    reason = "code generated by #[implement]"
)]
mod drag_source {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Instant;

    use windows::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, POINT, RECT,
    };
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Ole::{DROPEFFECT, IDropSource, IDropSource_Impl};
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, SetCursorPos};
    use windows::core::{BOOL, HRESULT};

    /// Distance inside the client edge that counts as "back", so a drag just leaving the
    /// window isn't caught again immediately.
    const INSET: i32 = 8;

    /// [`ReturnAware::answer`].
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Answer {
        Drop,
        Cancel,
        /// Back over Arke: cancel, and Arke's own drag goes on.
        Home,
        Go,
    }

    #[windows::core::implement(IDropSource)]
    pub(super) struct ReturnAware {
        home: HWND,
        pub(super) returned: Rc<Cell<bool>>,
        /// Handed over after another program took the mouse (Alt+Tab, #326): see
        /// the app's `Shell::drag_out`.
        after_lost_press: bool,
        /// Windows has reported the button down in this drag.
        seen_down: Cell<bool>,
        /// The pointer has been seen off Arke in this drag.
        been_away: Cell<bool>,
        /// Windows has asked whether to go on at least once (for the log).
        asked: Cell<bool>,
        /// How the drag ended, for the log line it ends with.
        pub(super) end: Rc<Cell<super::End>>,
        /// The program a drop went to (its file name), for the same line.
        pub(super) target: Rc<RefCell<Option<String>>>,
        /// Whether the drag's data should change, if it can.
        watch: Option<super::DragWatch>,
        /// What the program under the pointer says.
        over: RefCell<super::Answers>,
        /// It should: this drag ends for another.
        again: Cell<bool>,
    }

    impl ReturnAware {
        pub(super) fn new(
            home: HWND,
            after_lost_press: bool,
            watch: Option<super::DragWatch>,
        ) -> Self {
            let goes_on = watch.as_ref().is_some_and(|w| w.goes_on);
            Self {
                home,
                end: Rc::new(Cell::new(super::End::Open)),
                target: Rc::default(),
                returned: Rc::default(),
                after_lost_press,
                seen_down: Cell::new(goes_on),
                been_away: Cell::new(goes_on),
                asked: Cell::new(goes_on),
                watch,
                over: RefCell::default(),
                again: Cell::default(),
            }
        }

        /// The program under the pointer answered `effect`.
        fn note_answer(&self, effect: DROPEFFECT) {
            if self.watch.is_none() || self.again.get() {
                return;
            }
            let Some(window) = super::root_at_cursor().filter(|w| *w != self.home) else {
                return;
            };
            let explorer = || {
                super::exe_of_window(window)
                    .is_some_and(|exe| exe.eq_ignore_ascii_case("explorer.exe"))
            };
            let news = self.over.borrow_mut().answered(
                window.0 as isize,
                explorer,
                effect.0 != 0,
                Instant::now(),
            );
            if !news.is_some_and(|over| self.changes(over)) {
                return;
            }
            // The drag loop only looks again at the next mouse message, and the pointer may rest
            // from here on.
            let mut cursor = POINT::default();
            // SAFETY: a valid out pointer.
            if unsafe { GetCursorPos(&raw mut cursor) }.is_ok() {
                // SAFETY: plain call; the pointer stays where it is.
                let _ = unsafe { SetCursorPos(cursor.x, cursor.y) };
            }
        }

        /// Whether the drag ends for another, with other data for the window under the pointer.
        fn changes(&self, over: super::Over) -> bool {
            let again = self.watch.as_ref().is_some_and(|w| (w.change)(over));
            if again {
                self.again.set(true);
            }
            again
        }

        /// What to do with the button state Windows reports. Released: drop, unless the drag
        /// was handed over after a lost press and the button was never seen down in it (then
        /// it may have been released before the hand-over, and nothing was aimed: cancel).
        /// Held over Arke again after being off it: hand back to Arke's own drag (not after a
        /// lost press, which has ended it). Arke hands the drag over as the pointer leaves, and
        /// Windows may ask before the pointer is off the window (on its edge, a maximized window
        /// above the taskbar): handing it back then would end the drag where Arke no longer sees
        /// the pointer, and the drop would go nowhere (#1261).
        pub(super) fn answer(&self, button_down: bool, over_home: impl FnOnce() -> bool) -> Answer {
            if !button_down {
                return if self.after_lost_press && !self.seen_down.get() {
                    Answer::Cancel
                } else {
                    Answer::Drop
                };
            }
            self.seen_down.set(true);
            if self.after_lost_press {
                return Answer::Go;
            }
            if over_home() {
                if self.been_away.get() {
                    return Answer::Home;
                }
            } else {
                self.been_away.set(true);
            }
            Answer::Go
        }

        /// Whether the cursor is inside the Arke client area, on Arke itself rather than on
        /// another program's window on top of it (#128).
        fn cursor_home(&self) -> bool {
            if self.home.is_invalid() || super::other_window_at_cursor(self.home) {
                return false;
            }
            // Pointers are valid; home is this thread's window and can't close during the drag
            // loop.
            let mut cursor = POINT::default();
            let mut rect = RECT::default();
            // SAFETY: a valid out pointer.
            if unsafe { GetCursorPos(&raw mut cursor) }.is_err() {
                return false;
            }
            // SAFETY: home is a live window of this thread; a valid out pointer.
            if unsafe { GetClientRect(self.home, &raw mut rect) }.is_err() {
                return false;
            }
            let mut origin = POINT::default();
            // SAFETY: home is a live window of this thread; a valid in/out pointer.
            if !unsafe { ClientToScreen(self.home, &raw mut origin) }.as_bool() {
                return false;
            }
            let (x, y) = (cursor.x - origin.x, cursor.y - origin.y);
            x >= INSET && y >= INSET && x < rect.right - INSET && y < rect.bottom - INSET
        }
    }

    impl IDropSource_Impl for ReturnAware_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            if escape.as_bool() {
                self.end.set(super::End::Escape);
                return DRAGDROP_S_CANCEL;
            }
            let down = keys.0 & (MK_LBUTTON.0 | MK_RBUTTON.0) != 0;
            if !down && !self.again.get() {
                let refused = self.over.borrow_mut().released();
                if let Some(over) = refused {
                    self.changes(over);
                }
            }
            // Also when the button was let go: the next drag starts by entering the window here,
            // and drops on it.
            if self.again.get() {
                self.end.set(super::End::Again);
                return DRAGDROP_S_CANCEL;
            }
            let (asked, away) = (self.asked.replace(true), self.been_away.get());
            if !asked {
                log::info!(
                    "drag out: first asked ({})",
                    super::cursor_window_note(self.home)
                );
            }
            let answer = self.answer(down, || self.cursor_home());
            if !away && self.been_away.get() {
                log::info!(
                    "drag out: off Arke ({})",
                    super::cursor_window_note(self.home)
                );
            }
            match answer {
                Answer::Drop => {
                    // The program under the pointer now is the one the drop goes to.
                    self.end.set(super::End::Dropped);
                    *self.target.borrow_mut() = super::program_at_cursor();
                    if let Some(watch) = &self.watch {
                        watch.dropped.set(true);
                    }
                    DRAGDROP_S_DROP
                }
                Answer::Cancel => {
                    self.end.set(super::End::ReleasedEarly);
                    DRAGDROP_S_CANCEL
                }
                Answer::Home => {
                    log::info!(
                        "drag out: the pointer is back over Arke ({}), handing back",
                        super::cursor_window_note(self.home)
                    );
                    self.end.set(super::End::HandedBack);
                    self.returned.set(true);
                    DRAGDROP_S_CANCEL
                }
                Answer::Go => HRESULT(0),
            }
        }

        fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
            self.note_answer(effect);
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }
}

#[cfg(test)]
mod drag_tests {
    use super::*;
    use windows::Win32::System::Com::{
        CoCreateInstance, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL,
    };
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::HDROP;
    use windows::core::w;

    use crate::windows::fileops::Com;
    use crate::windows::fileops::clipboard::parse_hdrop;

    /// Each way a drag out can end has its own line, naming the program a drop went to.
    #[test]
    fn a_drag_ends_with_one_line_saying_why() {
        assert_eq!(
            end_line(End::Dropped, Some("notepad.exe"), 1),
            "drag out: dropped on notepad.exe, effect 0x1"
        );
        assert_eq!(
            end_line(End::Dropped, None, 0),
            "drag out: dropped on an unknown program, no effect (it refused it, or moves the files \
             itself)"
        );
        assert_eq!(
            end_line(End::Escape, None, 0),
            "drag out: cancelled with Esc"
        );
        assert!(end_line(End::ReleasedEarly, None, 0).contains("released before"));
        assert!(end_line(End::HandedBack, None, 0).contains("back over Arke"));
        assert!(end_line(End::Open, None, 0).contains("capture lost"));
    }

    fn format(cf: u16) -> FORMATETC {
        FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0.cast_unsigned(),
        }
    }

    /// Drops `data` on `target` through the shell's own drop target for it, the way a launcher
    /// toolbar or Explorer does when files land on a shortcut.
    fn drop_on(target: &Path, data: &windows::Win32::System::Com::IDataObject) {
        use windows::Win32::Foundation::{HWND, POINTL};
        use windows::Win32::System::Ole::{DROPEFFECT, IDropTarget};
        use windows::Win32::System::SystemServices::MK_LBUTTON;
        use windows::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows::Win32::UI::Shell::{
            ILFindLastID, IShellFolder, SHBindToParent, SHParseDisplayName,
        };
        let name = wide(target.as_os_str());
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: name is NUL-terminated; the PIDL is freed at the end.
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &raw mut pidl, 0, None) }.unwrap();
        // SAFETY: pidl is a valid absolute PIDL.
        let folder: IShellFolder = unsafe { SHBindToParent(pidl, None) }.unwrap();
        // SAFETY: pidl is valid; the child points into it, which lives until the end.
        let child = [unsafe { ILFindLastID(pidl) }.cast_const()];
        // SAFETY: a valid folder and child ID for the call.
        let drop: IDropTarget =
            unsafe { folder.GetUIObjectOf(HWND::default(), &child, None) }.unwrap();
        let keys = windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS(MK_LBUTTON.0);
        let mut effect = DROPEFFECT(7);
        // SAFETY: a valid data object and a valid in/out effect.
        unsafe { drop.DragEnter(data, keys, POINTL::default(), &raw mut effect) }.unwrap();
        let mut effect = DROPEFFECT(7);
        // SAFETY: a valid data object and a valid in/out effect.
        unsafe { drop.Drop(data, keys, POINTL::default(), &raw mut effect) }.unwrap();
        // SAFETY: allocated by SHParseDisplayName with the COM allocator; not used after this.
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(pidl.cast_const().cast())) };
    }

    /// #109 for real: files dropped on a shortcut reach the program it starts. A shortcut to a
    /// script that writes its arguments stands in for Notepad on a launcher toolbar.
    #[test]
    #[ignore = "starts cmd.exe through the shell; run by hand"]
    fn files_dropped_on_a_shortcut_reach_its_program() {
        let tmp_dir = crate::windows::long_tempdir("arke-drop-");
        let dir = tmp_dir.path().to_path_buf();
        let file = dir.join("dropped.txt");
        std::fs::write(&file, "x").unwrap();
        let script = dir.join("args.cmd");
        std::fs::write(&script, "@echo %*> \"%~dp0args.txt\"\r\n").unwrap();
        let _com = Com::init().unwrap();
        let shortcut = dir.join("args.lnk");
        // A ShellLink object saved through IPersistFile; strings are NUL-terminated.
        {
            use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, IPersistFile};
            use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
            use windows::core::Interface as _;
            // SAFETY: COM is initialized on this thread.
            let link: IShellLinkW =
                unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.unwrap();
            let target = wide(script.as_os_str());
            // SAFETY: target is NUL-terminated and outlives the call.
            unsafe { link.SetPath(PCWSTR(target.as_ptr())) }.unwrap();
            let save = wide(shortcut.as_os_str());
            let file = link.cast::<IPersistFile>().unwrap();
            // SAFETY: save is NUL-terminated and outlives the call.
            unsafe { file.Save(PCWSTR(save.as_ptr()), true) }.unwrap();
        }
        let wait = |what: &str| {
            let out = dir.join("args.txt");
            for _ in 0..50 {
                if let Ok(text) = std::fs::read_to_string(&out) {
                    let _ = std::fs::remove_file(&out);
                    return text;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            panic!("{what}: the script never ran");
        };

        let data = drag_data_object(std::slice::from_ref(&file)).unwrap();
        add_hdrop(&data, std::slice::from_ref(&file)).unwrap();
        drop_on(&shortcut, &data);
        let got = wait("Arke's drag");
        assert!(got.contains("dropped.txt"), "{got:?}");
    }

    /// Items in the object's Shell IDList Array (a CIDA: item count, then offsets); `None` when
    /// it can't be read.
    fn id_count(object: &windows::Win32::System::Com::IDataObject, ids: u16) -> Option<u32> {
        // SAFETY: format is valid for the call; the medium is released below.
        let mut medium = unsafe { object.GetData(&format(ids)) }.ok()?;
        // SAFETY: a Shell IDList Array medium holds an HGLOBAL.
        let global = unsafe { medium.u.hGlobal };
        // SAFETY: a valid HGLOBAL; unlocked below.
        let ptr = unsafe { GlobalLock(global) }.cast::<u32>();
        // SAFETY: the block is locked and starts with the item count; read unaligned.
        let count = unsafe { ptr.read_unaligned() };
        // The last unlock reports itself as a failure (zero with NO_ERROR): nothing to check.
        // SAFETY: pairs with the GlobalLock above.
        let _ = unsafe { GlobalUnlock(global) };
        // SAFETY: releases the medium GetData returned, once.
        unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&raw mut medium) };
        Some(count)
    }

    /// #109: dragged local files carry their Shell IDList Array, like Explorer's drags. The empty
    /// shell object used before offered that format too, with no items in it, so targets that
    /// take only it (launcher toolbar shortcuts) got nothing. Network paths aren't parsed (it
    /// could wait on the network) and keep the plain object.
    #[test]
    fn drags_of_local_files_carry_shell_ids() {
        let tmp_dir = crate::windows::long_tempdir("arke-drag-");
        let dir = tmp_dir.path().to_path_buf();
        let a = dir.join("a.txt");
        let b = dir.join("b 報告.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let _com = Com::init().unwrap();
        // SAFETY: registers (or looks up) a format name.
        let ids = unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) } as u16;
        assert_eq!(id_count(&drag_data_object(&[a, b]).unwrap(), ids), Some(2));
        let network = drag_data_object(&[PathBuf::from(r"\\no-such-server\share\a.txt")]);
        let network = network.unwrap();
        // Offered, but there is nothing in it: what every drag used to give.
        // SAFETY: format is valid for the call.
        assert!(unsafe { network.QueryGetData(&format(ids)) }.is_ok());
        assert_eq!(
            id_count(&network, ids).unwrap_or(0),
            0,
            "network paths stay plain"
        );
    }

    /// #1583: File Explorer copies within the drop, with both programs waiting, unless the dragged
    /// object says the copy can go on in the background.
    #[test]
    fn a_drop_can_go_on_in_the_background() {
        use windows::Win32::UI::Shell::IDataObjectAsyncCapability;
        use windows::core::Interface as _;
        let tmp_dir = crate::windows::long_tempdir("arke-drag-async-");
        let file = tmp_dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let _com = Com::init().unwrap();
        let data = DragData::new(&[file]).unwrap();
        let capability = data.object.cast::<IDataObjectAsyncCapability>().unwrap();
        // SAFETY: a plain call on a valid object.
        let background = unsafe { capability.GetAsyncMode() }.unwrap();
        assert!(
            background.as_bool(),
            "the drop would hold up both programs until the files are copied"
        );
    }

    /// The formats an object offers, in its own order, as (format, storage media).
    fn formats(object: &windows::Win32::System::Com::IDataObject) -> Vec<(u16, u32)> {
        use windows::Win32::System::Com::DATADIR_GET;
        let mut found = Vec::new();
        // SAFETY: a plain call on a valid data object.
        let list = unsafe { object.EnumFormatEtc(DATADIR_GET.0.cast_unsigned()) }.unwrap();
        loop {
            let mut one = [FORMATETC::default()];
            let mut got = 0u32;
            // SAFETY: the enumerator fills one FORMATETC at a time into a valid buffer.
            if unsafe { list.Next(&mut one, Some(&raw mut got)) }.is_err() || got == 0 {
                break;
            }
            found.push((one[0].cfFormat, one[0].tymed));
        }
        found
    }

    /// The bytes of one format, `None` when it can't be read.
    fn bytes(object: &windows::Win32::System::Com::IDataObject, cf: u16) -> Option<Vec<u8>> {
        // SAFETY: format is valid for the call; the medium is released below.
        let mut medium = unsafe { object.GetData(&format(cf)) }.ok()?;
        // SAFETY: an HGLOBAL medium was asked for.
        let global = unsafe { medium.u.hGlobal };
        // SAFETY: a valid HGLOBAL.
        let size = unsafe { windows::Win32::System::Memory::GlobalSize(global) };
        // SAFETY: a valid HGLOBAL; unlocked below.
        let ptr = unsafe { GlobalLock(global) }.cast::<u8>();
        let read = (!ptr.is_null()).then(|| {
            // SAFETY: the block is locked and `size` bytes long.
            unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec()
        });
        // The last unlock reports itself as a failure (zero with NO_ERROR): nothing to check.
        // SAFETY: pairs with the GlobalLock above.
        let _ = unsafe { GlobalUnlock(global) };
        // SAFETY: releases the medium GetData returned, once.
        unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&raw mut medium) };
        read
    }

    /// The data object Explorer drags for `paths` (all in one folder): the folder's own, from
    /// `IShellFolder::GetUIObjectOf`.
    fn explorer_object(paths: &[PathBuf]) -> windows::Win32::System::Com::IDataObject {
        use windows::Win32::UI::Shell::Common::ITEMIDLIST;
        use windows::Win32::UI::Shell::{
            ILFindLastID, IShellFolder, SHBindToParent, SHParseDisplayName,
        };
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
        // The PIDLs are freed at the end, after the call that reads the children pointing into
        // them.
        for path in paths {
            let name = wide(path.as_os_str());
            let mut pidl = std::ptr::null_mut();
            // SAFETY: name is NUL-terminated; pidl is an out variable, freed at the end.
            unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &raw mut pidl, 0, None) }
                .unwrap();
            pidls.push(pidl);
        }
        // SAFETY: the first PIDL is a valid absolute one.
        let folder: IShellFolder = unsafe { SHBindToParent(pidls[0], None) }.unwrap();
        let children: Vec<*const ITEMIDLIST> = pidls
            .iter()
            // SAFETY: each PIDL is valid; its last ID points into it, which lives until the end.
            .map(|p| unsafe { ILFindLastID(p.cast_const()) }.cast_const())
            .collect();
        // SAFETY: a valid folder and child IDs for the call.
        let object = unsafe { folder.GetUIObjectOf(HWND::default(), &children, None) }.unwrap();
        for pidl in pidls {
            // SAFETY: allocated by SHParseDisplayName with the COM allocator; freed once each.
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(pidl.cast_const().cast())) };
        }
        object
    }

    /// A Shell IDList Array (CIDA) taken apart: the folder's ID list and each item's, as bytes
    /// with their terminators.
    fn cida(bytes: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let list = |mut at: usize| {
            let start = at;
            loop {
                let size = usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
                at += size.max(2);
                if size == 0 {
                    return bytes[start..at].to_vec();
                }
            }
        };
        let count = word(0);
        let items = (1..=count).map(|i| list(word(4 + 4 * i))).collect();
        (list(word(4)), items)
    }

    /// The file system path of an ID list, empty when it has none (the desktop).
    fn path_of(ids: &[u8]) -> String {
        let mut path = [0u16; 260];
        // A list without a file system path leaves the buffer empty, which is the answer then.
        // SAFETY: ids is a whole, zero-terminated ID list (ITEMIDLIST is byte-aligned).
        let _ = unsafe {
            windows::Win32::UI::Shell::SHGetPathFromIDListW(
                ids.as_ptr()
                    .cast::<windows::Win32::UI::Shell::Common::ITEMIDLIST>(),
                &mut path,
            )
        };
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        String::from_utf16_lossy(&path[..end])
    }

    /// Chat apps (WeChat) take files dragged from Explorer but not from Arke. Arke's drag of files
    /// from one folder is now shaped like Explorer's: the same formats in the same order, the same
    /// bytes for the file list and the first file's name, and shell IDs given as the folder plus
    /// one-level items, the items byte for byte. Before, they were full IDs under the desktop, a
    /// shape Explorer never drags. The folder's own ID differs between any two binds (a field
    /// changes each time, even between two Explorer objects), so it is compared by its path and
    /// its length.
    #[test]
    fn drags_from_one_folder_match_explorers() {
        let tmp_dir = crate::windows::long_tempdir("arke-drag-ex-");
        let dir = tmp_dir.path().to_path_buf();
        let a = dir.join("a.txt");
        let b = dir.join("b 報告.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let paths = [a, b];
        let _com = Com::init().unwrap();
        let arke = drag_data_object(&paths).unwrap();
        add_hdrop(&arke, &paths).unwrap();
        let explorer = explorer_object(&paths);
        assert_eq!(formats(&arke), formats(&explorer));
        // SAFETY: registers (or looks up) a format name.
        let ids = unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) } as u16;
        // SAFETY: registers (or looks up) a format name.
        let name = unsafe { RegisterClipboardFormatW(w!("FileNameW")) } as u16;
        for (cf, what) in [(CF_HDROP.0, "CF_HDROP"), (name, "FileNameW")] {
            let theirs = bytes(&explorer, cf);
            assert!(theirs.is_some(), "Explorer offers {what}");
            assert_eq!(bytes(&arke, cf), theirs, "{what}");
        }
        let (our_folder, our_items) = cida(&bytes(&arke, ids).unwrap());
        let (their_folder, their_items) = cida(&bytes(&explorer, ids).unwrap());
        assert_eq!(our_items, their_items, "items");
        assert_eq!(path_of(&our_folder), dir.to_string_lossy());
        assert_eq!(path_of(&our_folder), path_of(&their_folder));
        assert_eq!(our_folder.len(), their_folder.len(), "folder ID length");
    }

    /// Items from different folders (search results) still go in one object, all of them.
    #[test]
    fn drags_from_several_folders_carry_every_id() {
        let tmp_dir = crate::windows::long_tempdir("arke-drag-mix-");
        let dir = tmp_dir.path().to_path_buf();
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let a = dir.join("a.txt");
        let b = sub.join("b.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let paths = [a, b];
        let _com = Com::init().unwrap();
        let object = drag_data_object(&paths).unwrap();
        add_hdrop(&object, &paths).unwrap();
        // SAFETY: registers (or looks up) a format name.
        let ids = unsafe { RegisterClipboardFormatW(w!("Shell IDList Array")) } as u16;
        assert_eq!(id_count(&object, ids), Some(2));
        // SAFETY: format is valid for the call; the medium is released below.
        let mut medium = unsafe { object.GetData(&format(CF_HDROP.0)) }.unwrap();
        // SAFETY: a CF_HDROP medium holds an HGLOBAL.
        let hdrop = unsafe { medium.u.hGlobal };
        assert_eq!(parse_hdrop(HDROP(hdrop.0)), paths);
        // SAFETY: releases the medium GetData returned, once.
        unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&raw mut medium) };
    }

    #[test]
    fn the_common_folder_is_found_only_when_all_share_it() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(
            common_parent(&[p(r"C:\a\x.txt"), p(r"C:\a\y")]),
            Some(Path::new(r"C:\a"))
        );
        assert_eq!(common_parent(&[p(r"C:\a\x.txt"), p(r"C:\b\y")]), None);
        assert_eq!(common_parent(&[p(r"C:\a\x.txt"), p(r"C:\a\sub\y")]), None);
        assert_eq!(common_parent(&[p(r"C:\")]), None, "a drive has no folder");
        assert_eq!(common_parent(&[]), None);
    }

    /// #1433: a program that turns a drag down for a moment, as browsers do, isn't said to refuse
    /// it; one that keeps to it is, and at the drop any refusal counts.
    #[test]
    fn a_refusal_counts_once_it_lasts_or_at_the_drop() {
        let start = std::time::Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        let over = |window, takes| {
            Some(Over {
                window,
                explorer: false,
                takes,
            })
        };
        let no = || false;
        let mut answers = Answers::default();
        assert_eq!(answers.answered(1, no, false, at(0)), over(1, true));
        assert_eq!(answers.answered(1, no, false, at(100)), None);
        assert_eq!(answers.answered(1, no, true, at(150)), None, "it does");
        assert_eq!(answers.answered(1, no, false, at(160)), None);
        assert_eq!(
            answers.answered(1, no, false, at(300)),
            None,
            "counted anew"
        );
        assert_eq!(answers.answered(1, no, false, at(360)), over(1, false));
        assert_eq!(answers.released(), None, "said already");

        assert_eq!(answers.answered(2, no, false, at(400)), over(2, true));
        assert_eq!(answers.released(), over(2, false));
        assert_eq!(answers.answered(3, no, true, at(500)), over(3, true));
        assert_eq!(answers.released(), None, "it takes them");
    }

    /// #326: a drag handed to Windows after Alt+Tab took the mouse drops only once Windows has
    /// seen the button down in it (Arke, in the background, can't read the button), and passing
    /// over Arke doesn't hand it back. An ordinary drag out drops on release and returns home.
    #[test]
    fn a_drag_after_a_lost_press_drops_only_once_the_button_was_seen() {
        use super::drag_source::{Answer, ReturnAware};
        use windows::Win32::Foundation::HWND;
        let lost = ReturnAware::new(HWND::default(), true, None);
        assert_eq!(
            lost.answer(false, || true),
            Answer::Cancel,
            "never seen down"
        );
        assert_eq!(lost.answer(true, || true), Answer::Go, "over Arke: goes on");
        assert_eq!(lost.answer(false, || false), Answer::Drop);

        let ordinary = ReturnAware::new(HWND::default(), false, None);
        assert_eq!(ordinary.answer(true, || false), Answer::Go);
        assert_eq!(ordinary.answer(true, || true), Answer::Home);
        assert_eq!(ordinary.answer(false, || false), Answer::Drop);

        // #1261: handed over with the pointer still on Arke's edge, the drag stays Windows'
        // until the pointer has been off Arke; then coming back hands it back.
        let edge = ReturnAware::new(HWND::default(), false, None);
        assert_eq!(edge.answer(true, || true), Answer::Go, "not off Arke yet");
        assert_eq!(edge.answer(true, || true), Answer::Go);
        assert_eq!(edge.answer(true, || false), Answer::Go, "off Arke");
        assert_eq!(edge.answer(true, || true), Answer::Home, "back over Arke");
    }
}

}

mod engine {
//! Running an operation through `IFileOperation`, the copy engine: queuing its items, the flags
//! that keep the engine from asking about names Arke has settled, what is done here instead of
//! by the engine (paths past `MAX_PATH`), and turning what the progress sink recorded into
//! failures and an undo.

use std::path::{Path, PathBuf};

use arke_core::wide;
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    BIND_OPTS, BIND_OPTS3, CLSCTX_ALL, CLSCTX_LOCAL_SERVER, CoCreateInstance, CoGetObject,
    IClassFactory,
};
use windows::Win32::UI::Shell::{
    FILEOPERATION_FLAGS, FOF_ALLOWUNDO, FOF_NO_UI, FOF_NOCONFIRMATION, FOF_NOCONFIRMMKDIR,
    FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT, FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE,
    FOFX_REQUIREELEVATION, FileOperation, IFileOperation, IFileOperationProgressSink, IShellItem,
    SHCreateItemFromParsingName,
};
use windows::core::{Interface as _, PCWSTR};

use super::recorder::{CancelWindow, Done, Recorder};
use super::{
    COPYENGINE_E_USER_CANCELLED, Com, Guard, HIDE_PROGRESS, TopItems, WINDOWS_ASKS, explain,
    failures, message, shell_item,
};
use crate::error::PlatformError;
use crate::types::WindowRef;
use crate::types::{FileOp, ItemFailure, Landing, OpOutcome, PutBack, SettledOp, Undo};
use crate::windows::stuck_io::{Cutter, IoThreads};
use crate::windows::{long_path, shell_notify};

/// Turns completed items into undo steps.
fn undo_from(done: Vec<Done>) -> Option<Undo> {
    if done.is_empty() {
        return None;
    }
    if done.iter().all(|d| matches!(d, Done::Created(_))) {
        return Some(Undo::Remove(
            done.into_iter()
                .filter_map(|d| match d {
                    Done::Created(p) => Some(p),
                    Done::Relocated { .. } => None,
                })
                .collect(),
        ));
    }
    let items: Vec<PutBack> = done
        .into_iter()
        .filter_map(|d| match d {
            Done::Relocated { from, now } => Some(PutBack {
                now,
                parent: from.parent()?.to_path_buf(),
                name: from.file_name()?.to_string_lossy().into_owned(),
            }),
            Done::Created(_) => None,
        })
        .collect();
    (!items.is_empty()).then_some(Undo::PutBack(items))
}

/// What the copy engine's part of an operation leaves to undo.
pub(super) enum EngineUndo {
    /// Recorded item by item by the progress sink (`None`: nothing to undo).
    Recorded(Option<Undo>),
    /// The engine didn't take the progress sink, so what it did is unknown: the operation can't
    /// be undone, not even the part Arke did itself.
    Unrecorded,
}

impl EngineUndo {
    pub(super) fn recorded(self) -> Option<Undo> {
        match self {
            Self::Recorded(undo) => undo,
            Self::Unrecorded => None,
        }
    }

    /// The undo of two parts of one operation run one after the other.
    pub(super) fn and(self, then: Self) -> Self {
        match (self, then) {
            (Self::Unrecorded, _) | (_, Self::Unrecorded) => Self::Unrecorded,
            (Self::Recorded(None), other) | (other, Self::Recorded(None)) => other,
            (Self::Recorded(Some(Undo::Remove(mut a))), Self::Recorded(Some(Undo::Remove(b)))) => {
                a.extend(b);
                Self::Recorded(Some(Undo::Remove(a)))
            }
            (
                Self::Recorded(Some(Undo::PutBack(mut a))),
                Self::Recorded(Some(Undo::PutBack(b))),
            ) => {
                a.extend(b);
                Self::Recorded(Some(Undo::PutBack(a)))
            }
            // One part created items and the other moved them: no single undo does both.
            (Self::Recorded(Some(_)), Self::Recorded(Some(_))) => Self::Unrecorded,
        }
    }
}

/// Runs `op` through the copy engine with the [`Recorder`] as its progress sink. `settled`: where
/// the items of a copy or move land (a copy or move without it goes under the items' own names,
/// [`SettledOp::unchecked`]), or for another operation run as administrator, that operation.
/// `elevate`: run it as administrator ([`perform_elevated`](super::perform_elevated)).
pub(super) fn perform_recorded(
    op: &FileOp,
    owner: Option<WindowRef>,
    silent: bool,
    progress: Option<std::sync::Arc<crate::types::OpProgress>>,
    settled: Option<&SettledOp>,
    elevate: bool,
) -> (Result<OpOutcome, PlatformError>, EngineUndo) {
    let unchecked;
    let settled = match settled {
        None if matches!(op, FileOp::Copy { .. } | FileOp::Move { .. }) => {
            unchecked = SettledOp::unchecked(op.clone());
            Some(&unchecked)
        }
        other => other,
    };
    let recycled = match op {
        FileOp::Delete {
            paths,
            recycle: true,
        } => Some(paths.as_slice()),
        _ => None,
    };
    // The engine reports items past `MAX_PATH` by their 8.3 names: recycled ones, and moved ones
    // (#645), whose undo would otherwise put them back under those names.
    let shorts = match (recycled, settled) {
        (Some(paths), _) => short_forms(paths.iter().map(PathBuf::as_path)),
        (None, Some(settled)) if settled.is_move() => {
            short_forms(settled.items.iter().map(|item| item.source.as_path()))
        }
        _ => Vec::new(),
    };
    let top = match op {
        // A permanent delete run as administrator goes through the engine too (Arke's own walk
        // can't), which also reports what is inside each item.
        FileOp::Delete { paths, .. } if recycled.is_some() || elevate => {
            Some(TopItems::new(paths, &shorts))
        }
        _ => None,
    };
    // A copy or move always: the engine asks about nothing (`run`), so every target is checked.
    // Run as administrator, an operation whose names the engine doesn't settle by renaming.
    let guard = settled.and_then(|settled| match &settled.op {
        FileOp::Copy { .. } | FileOp::Move { .. } => Some(Guard::new(settled.replaced.clone())),
        _ if elevate && !settled.renames_on_collision() => Some(Guard::new(Vec::new())),
        _ => None,
    });
    if let Some(progress) = &progress {
        progress.log.ran(if elevate {
            "copy engine (admin)"
        } else {
            "copy engine"
        });
    }
    let cancel = progress.clone();
    let recorder: IFileOperationProgressSink = Recorder {
        done: std::cell::RefCell::new(Vec::new()),
        progress,
        failed: std::cell::RefCell::new(Vec::new()),
        top,
        guard,
    }
    .into();
    let mut failed = Vec::new();
    let mut unrecorded = false;
    let mut direct = Vec::new();
    // Run as administrator, everything goes through the engine: only it runs elevated.
    let engine_part = if elevate {
        Some(std::borrow::Cow::Borrowed(op))
    } else {
        direct_part(op, cancel.as_deref(), &mut direct, &mut failed)
    };
    let result = match engine_part {
        Some(part) => run(
            &part,
            owner,
            silent,
            Some(&recorder),
            &mut failed,
            &mut unrecorded,
            settled,
            elevate,
        ),
        None => Ok(OpOutcome::Done),
    };
    // SAFETY: recorder wraps the Recorder created above on this thread; as_impl returns it.
    let sink = unsafe { windows::core::AsImpl::<Recorder>::as_impl(&recorder) };
    let mut done = direct;
    done.extend(sink.done.take());
    failed.extend(failures(sink.failed.take()));
    long_names_back(&shorts, &mut done);
    if let Some(paths) = recycled {
        let cancelled = cancel.is_some_and(|p| p.cancel.load(std::sync::atomic::Ordering::Relaxed));
        if matches!(result, Ok(OpOutcome::Cancelled)) && !cancelled {
            bad_names_inside(paths, &done, &mut failed);
        }
    }
    explain(&mut failed);
    // With Arke's own progress there is no error UI (FOF_NOERRORUI); report failures at the end.
    // An item refused because its name was taken stops the engine, which may then report the
    // whole operation as failed: what was refused is what to report.
    let refused = failed
        .iter()
        .any(|f| f.reason == arke_core::failure::FailReason::NameTaken);
    let result = match result {
        Ok(_) if !failed.is_empty() => Err(PlatformError::Items { failed }),
        Err(_) if refused => Err(PlatformError::Items { failed }),
        other => other,
    };
    if unrecorded {
        return (result, EngineUndo::Unrecorded);
    }
    (result, EngineUndo::Recorded(undo_from(done)))
}

/// Copies the items of `data`, the clipboard's data object, into `dest` through the copy engine,
/// with the [`Recorder`] as its progress sink, as File Explorer's paste does (#678).
///
/// For the files a virtual machine's tools put on the clipboard: they list paths that aren't
/// there (just a name, or a folder of theirs that is still empty), and bring the files over only
/// once the copy engine takes the data object itself. Nothing else does it: reading the list,
/// asking for the data, saying the paste happened or copying the listed paths (fast copy, or the
/// engine given the paths). Handed the data object, the engine gets them, and runs as any copy
/// here does: Arke's progress, no window of its own. A name already taken gets a new one, as
/// Arke can't settle names it only learns as they land.
pub(super) fn perform_data_object(
    data: &windows::Win32::System::Com::IDataObject,
    dest: &Path,
    owner: Option<WindowRef>,
    progress: std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, EngineUndo) {
    let recorder: IFileOperationProgressSink = Recorder {
        done: std::cell::RefCell::new(Vec::new()),
        progress: Some(progress),
        failed: std::cell::RefCell::new(Vec::new()),
        top: None,
        guard: None,
    }
    .into();
    let mut unrecorded = false;
    let result = (|| {
        let _com = Com::init()?;
        // SAFETY: COM is initialized on this thread.
        let fo: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }?;
        let items: windows::core::IUnknown = data.cast()?;
        // SAFETY: valid interfaces that outlive the call.
        unsafe { fo.CopyItems(&items, &shell_item(dest)?) }?;
        // SAFETY: valid interfaces; the sink stays registered until Unadvise below.
        let cookie = unsafe { fo.Advise(&recorder) }
            .inspect_err(|e| {
                log::warn!("copy engine didn't take the progress sink: {e}");
                unrecorded = true;
            })
            .ok();
        // SAFETY: the sink is a Recorder of this process.
        unsafe { cancel_anytime(&fo, &recorder) };
        // SAFETY: COM is initialized on this thread and fo was created on it.
        let result = unsafe {
            finish(
                &fo,
                FOF_RENAMEONCOLLISION | FOF_NOCONFIRMMKDIR,
                owner,
                false,
                false,
            )
        };
        if let Some(cookie) = cookie {
            // SAFETY: the cookie came from Advise on this operation.
            let _ = unsafe { fo.Unadvise(cookie) };
        }
        result
    })();
    // SAFETY: recorder wraps the Recorder created above on this thread; as_impl returns it.
    let sink = unsafe { windows::core::AsImpl::<Recorder>::as_impl(&recorder) };
    let done = sink.done.take();
    let mut failed = failures(sink.failed.take());
    explain(&mut failed);
    let result = match result {
        Ok(_) if !failed.is_empty() => Err(PlatformError::Items { failed }),
        other => other,
    };
    if unrecorded {
        return (result, EngineUndo::Unrecorded);
    }
    (result, EngineUndo::Recorded(undo_from(done)))
}

/// A recycled item's key for [`long_names_back`]: its folder in long form ([`arke_core::path::key`])
/// plus its own name, lowercased. The folder still exists after the item is gone, so it can be
/// expanded, and any mix of short and long folder names (a temp folder like `RUNNER~1`) compares
/// equal.
pub(super) fn recycled_key(folder: &Path, name: &std::ffi::OsStr) -> (String, String) {
    (
        arke_core::path::key(&long_form(folder)),
        name.to_string_lossy().to_lowercase(),
    )
}

/// `path` with every 8.3 component expanded, or as given when that fails.
pub(crate) fn long_form(path: &Path) -> PathBuf {
    use windows::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide = windows::core::HSTRING::from(arke_core::path::verbatim(path).as_os_str());
    let mut buf = vec![0u16; 32_768];
    // SAFETY: `wide` is NUL-terminated and buf is writable for its whole length.
    let len = unsafe { GetLongPathNameW(&wide, Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return path.to_path_buf();
    }
    arke_core::path::unverbatim(&PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// Short (8.3) names of items whose paths are past `MAX_PATH`, which the copy engine reports
/// recycled and moved items by. Mapped back with [`long_names_back`] so undo restores the real
/// names. Costs nothing more than a length count for a path that fits.
fn short_forms<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<((String, String), PathBuf)> {
    paths
        .filter(|p| arke_core::path::over_max_path(p))
        .filter_map(|path| {
            let folder = path.parent()?;
            let short = long_path::short_form(path)?;
            let name = short.file_name()?.to_os_string();
            Some((recycled_key(folder, &name), path.to_path_buf()))
        })
        .collect()
}

/// Replaces short (8.3) origins of recycled or moved items with the paths that were asked for.
fn long_names_back(shorts: &[((String, String), PathBuf)], done: &mut [Done]) {
    if shorts.is_empty() {
        return;
    }
    for item in done {
        if let Done::Relocated { from, .. } = item {
            let from_plain = arke_core::path::unverbatim(from);
            let (Some(folder), Some(name)) = (from_plain.parent(), from_plain.file_name()) else {
                continue;
            };
            let key = recycled_key(folder, name);
            if let Some((_, long)) = shorts.iter().find(|(short, _)| *short == key) {
                from.clone_from(long);
            }
        }
    }
}

/// What of `op` is done here rather than by the engine: a rename, a new folder or a new file whose
/// path is past `MAX_PATH` (#645). The shell can't take such a path on a share at all, and on a
/// drive the engine works by 8.3 names and reports the item by them, so its undo would bring back
/// the 8.3 name. Done here by the file system with `\\?\` paths ([`long_path`]), each as the
/// engine would do it: nothing is replaced, and what fails is reported with the rest, and the shell
/// is told what was done ([`shell_notify`]). Returns what is left for the engine, `None` when
/// nothing is; for an operation with no such path, all of it.
fn direct_part<'a>(
    op: &'a FileOp,
    progress: Option<&crate::types::OpProgress>,
    done: &mut Vec<Done>,
    failed: &mut Vec<ItemFailure>,
) -> Option<std::borrow::Cow<'a, FileOp>> {
    use arke_core::path::over_max_path;
    use std::borrow::Cow;
    let long = |path: &Path, name: &str| {
        over_max_path(path) || path.parent().is_some_and(|p| over_max_path(&p.join(name)))
    };
    let mut changes = Vec::new();
    let rest = match op {
        FileOp::Rename { path, new_name } if long(path, new_name) => {
            direct_rename(path, new_name, progress, done, failed, &mut changes);
            None
        }
        FileOp::RenameMany { items } if items.iter().any(|(p, n)| long(p, n)) => {
            let mut rest = Vec::new();
            for (path, new_name) in items {
                if long(path, new_name) {
                    direct_rename(path, new_name, progress, done, failed, &mut changes);
                } else {
                    rest.push((path.clone(), new_name.clone()));
                }
            }
            (!rest.is_empty()).then_some(Cow::Owned(FileOp::RenameMany { items: rest }))
        }
        FileOp::NewFolder { parent, name } | FileOp::NewFile { parent, name }
            if over_max_path(&parent.join(name)) =>
        {
            let path = parent.join(name);
            let folder = matches!(op, FileOp::NewFolder { .. });
            match long_path::create(&path, folder) {
                Ok(change) => {
                    changes.push(change);
                    done.push(Done::Created(path));
                    if let Some(p) = progress {
                        p.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Err(error) => failed.push(ItemFailure::new(
                    path,
                    arke_core::failure::from_io(&error),
                    error.to_string(),
                )),
            }
            None
        }
        _ => Some(Cow::Borrowed(op)),
    };
    shell_notify::tell(&changes);
    rest
}

/// Renames `path` to `new_name` in its folder with `\\?\` paths ([`direct_part`]); what it did
/// goes to `changes`, for the shell.
fn direct_rename(
    path: &Path,
    new_name: &str,
    progress: Option<&crate::types::OpProgress>,
    done: &mut Vec<Done>,
    failed: &mut Vec<ItemFailure>,
    changes: &mut Vec<shell_notify::Change>,
) {
    let Some(folder) = path.parent() else {
        return;
    };
    let target = folder.join(new_name);
    match long_path::rename(path, &target) {
        Ok(change) => {
            changes.push(change);
            done.push(Done::Relocated {
                from: path.to_path_buf(),
                now: target.to_string_lossy().into_owned(),
            });
            if let Some(p) = progress {
                p.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Err(error) => failed.push(
            ItemFailure::new(
                path.to_path_buf(),
                arke_core::failure::from_hresult(error.code().0),
                message(&error),
            )
            .with_code(error.code().0.cast_unsigned()),
        ),
    }
}

/// Entries looked at, at most, when finding out why a folder couldn't be recycled.
const SCAN_MAX: usize = 20_000;

/// The copy engine gives up on a folder holding names it can't handle (`x.`, `con`) and reports
/// the whole operation as cancelled, with no error. When the user didn't cancel, finds such
/// folders among those not recycled so the report says why.
fn bad_names_inside(paths: &[PathBuf], done: &[Done], failed: &mut Vec<ItemFailure>) {
    for path in paths {
        let recycled = done
            .iter()
            .any(|d| matches!(d, Done::Relocated { from, .. } if from == path));
        if recycled || failed.iter().any(|f| f.path == *path) {
            continue;
        }
        if holds_bad_name(&arke_core::path::verbatim(path)) {
            failed.push(ItemFailure::new(
                path.clone(),
                arke_core::failure::FailReason::BadNameInside,
                String::new(),
            ));
        }
    }
}

/// Whether the folder at `root` (a `\\?\` path) holds an item the shell can't handle.
fn holds_bad_name(root: &Path) -> bool {
    let mut dirs = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > SCAN_MAX {
                return false;
            }
            if entry
                .file_name()
                .to_str()
                .is_some_and(arke_core::path::shell_unsafe_name)
            {
                return true;
            }
            if entry
                .file_type()
                .is_ok_and(|t| t.is_dir() && !t.is_symlink())
            {
                dirs.push(entry.path());
            }
        }
    }
    false
}

/// Why a path to delete couldn't even be handed to the copy engine; `None` when it is already
/// gone (deleted meanwhile, which counts as done).
fn unqueued(path: &Path, error: &windows::core::Error) -> Option<ItemFailure> {
    use arke_core::failure::FailReason;
    if std::fs::symlink_metadata(arke_core::path::verbatim(path))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return None;
    }
    let reason = arke_core::failure::from_hresult(error.code().0);
    // It exists, so "not found" or "bad device" means the shell can't parse its name.
    let bad_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(arke_core::path::shell_unsafe_name)
        || reason == FailReason::Gone
        || error.code() == windows::Win32::Foundation::ERROR_BAD_DEVICE.to_hresult()
        || error.code() == windows::Win32::Foundation::ERROR_INVALID_NAME.to_hresult();
    Some(
        ItemFailure::new(
            path.to_path_buf(),
            if bad_name {
                FailReason::BadName
            } else {
                reason
            },
            message(error),
        )
        .with_code(error.code().0.cast_unsigned()),
    )
}

/// Runs `op` through the copy engine. Items to delete that the engine can't even take (their
/// names, say) go to `skipped` while the rest still run; items already gone are left out.
/// `unrecorded` is set when the engine ran without taking `sink`, so the sink saw none of it.
/// `settled`: for a copy or move, where its items land (without it, under their own names into
/// the destination); `elevate`: run as administrator.
#[expect(
    clippy::too_many_lines,
    reason = "each kind of operation queued in turn"
)]
pub(super) fn run(
    op: &FileOp,
    owner: Option<WindowRef>,
    silent: bool,
    sink: Option<&IFileOperationProgressSink>,
    skipped: &mut Vec<ItemFailure>,
    unrecorded: &mut bool,
    settled: Option<&SettledOp>,
    elevate: bool,
) -> Result<OpOutcome, PlatformError> {
    let _com = Com::init()?;
    let fo: IFileOperation = if elevate {
        // SAFETY: COM is initialized on this thread.
        unsafe { elevated_engine(owner) }?
    } else {
        // SAFETY: COM is initialized on this thread.
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }?
    };
    let mut flags = if silent {
        FOF_NO_UI
    } else {
        FILEOPERATION_FLAGS(0)
    };
    // IFileOperation arguments below are valid interfaces or wide strings that outlive the
    // calls; per-item sinks are always None.
    match op {
        FileOp::Copy { .. } | FileOp::Move { .. } => {
            let unchecked;
            let settled = if let Some(settled) = settled {
                settled
            } else {
                unchecked = SettledOp::unchecked(op.clone());
                &unchecked
            };
            let is_copy = matches!(op, FileOp::Copy { .. });
            flags |= settled_flags(settled);
            if settled.items.is_empty() {
                return Ok(OpOutcome::Done);
            }
            let mut folder: Option<(&Path, IShellItem)> = None;
            for placed in &settled.items {
                let item = shell_item(&placed.source)?;
                // Most items go into the same folder as the one before.
                let known = folder
                    .as_ref()
                    .filter(|(path, _)| *path == placed.folder.as_path())
                    .map(|(_, into)| into.clone());
                let into = if let Some(into) = known {
                    into
                } else {
                    let into = shell_item(&placed.folder)?;
                    folder = Some((placed.folder.as_path(), into.clone()));
                    into
                };
                // "Keep both": the free name Arke picked. An item past `MAX_PATH` may be handed
                // over by its 8.3 name (`shell_item`): it keeps its own (#645).
                let new_name = placed
                    .new_name()
                    .map(wide)
                    .or_else(|| own_name_if_shortened(&placed.source).map(wide));
                let name = new_name
                    .as_ref()
                    .map_or_else(PCWSTR::null, |n| PCWSTR(n.as_ptr()));
                if is_copy {
                    // SAFETY: valid interfaces, a null or live wide string; no per-item sink.
                    unsafe { fo.CopyItem(&item, &into, name, None) }
                } else {
                    // SAFETY: valid interfaces, a null or live wide string; no per-item sink.
                    unsafe { fo.MoveItem(&item, &into, name, None) }
                }?;
            }
        }
        FileOp::Delete { paths, recycle } => {
            if *recycle {
                // Arke hands over only what fits its drive's bin (`Limits::take`). Where it can't
                // tell, Windows asks before deleting anything for good, as in File Explorer
                // (`WINDOWS_ASKS`), instead of doing it without a word (#586, #1132).
                flags |= FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING;
            } else {
                // Arke has already confirmed the permanent delete.
                flags |= FOF_NOCONFIRMATION;
            }
            let mut queued = 0usize;
            for path in paths {
                let w = wide(path.as_os_str());
                // SAFETY: w is a NUL-terminated wide string that outlives the call.
                let item = unsafe {
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None)
                };
                match item {
                    Ok(item) => {
                        // SAFETY: a valid interface; no per-item sink.
                        unsafe { fo.DeleteItem(&item, None) }?;
                        queued += 1;
                    }
                    Err(error) => skipped.extend(unqueued(path, &error)),
                }
            }
            if queued == 0 {
                return Ok(OpOutcome::Done);
            }
        }
        FileOp::Rename { path, new_name } => {
            let name = wide(new_name);
            // SAFETY: a valid interface and a live wide string; no per-item sink.
            unsafe { fo.RenameItem(&shell_item(path)?, PCWSTR(name.as_ptr()), None) }?;
        }
        FileOp::RenameMany { items } => {
            for (path, new_name) in items {
                let name = wide(new_name);
                // SAFETY: a valid interface and a live wide string; no per-item sink.
                unsafe { fo.RenameItem(&shell_item(path)?, PCWSTR(name.as_ptr()), None) }?;
            }
        }
        FileOp::NewFolder { parent, name } => {
            if elevate && settled.is_some_and(SettledOp::renames_on_collision) {
                flags |= FOF_RENAMEONCOLLISION;
            }
            let name = wide(name);
            // SAFETY: a valid interface and a live wide string; no template, no per-item sink.
            unsafe {
                fo.NewItem(
                    &shell_item(parent)?,
                    FILE_ATTRIBUTE_DIRECTORY.0,
                    PCWSTR(name.as_ptr()),
                    PCWSTR::null(),
                    None,
                )
            }?;
        }
        FileOp::NewFile { parent, name } => {
            if elevate && settled.is_some_and(SettledOp::renames_on_collision) {
                flags |= FOF_RENAMEONCOLLISION;
            }
            let name = wide(name);
            // SAFETY: a valid interface and a live wide string; no template, no per-item sink.
            unsafe {
                fo.NewItem(
                    &shell_item(parent)?,
                    FILE_ATTRIBUTE_NORMAL.0,
                    PCWSTR(name.as_ptr()),
                    PCWSTR::null(),
                    None,
                )
            }?;
        }
    }
    let cookie = sink.and_then(|sink| {
        // SAFETY: valid interfaces; the sink stays registered until Unadvise below.
        unsafe { fo.Advise(sink) }
            .inspect_err(|e| {
                // The operation still runs, but nothing records what it does.
                log::warn!("copy engine didn't take the progress sink: {e}");
                *unrecorded = true;
            })
            .ok()
    });
    if let Some(sink) = sink {
        // SAFETY: every sink given here is a Recorder of this process.
        unsafe { cancel_anytime(&fo, sink) };
    }
    // SAFETY: COM is initialized on this thread and fo was created on it.
    let result = unsafe { finish(&fo, flags, owner, silent, elevate) };
    if let Some(cookie) = cookie {
        // The operation is over and fo is released right after, sink and all: nothing to do if
        // this fails.
        // SAFETY: the cookie came from Advise on this operation.
        let _ = unsafe { fo.Unadvise(cookie) };
    }
    result
}

thread_local! {
    /// The copy engine's class object in its elevated server while [`Elevated`] lives on this
    /// thread: every part of an operation run as administrator comes from it, so the user is
    /// asked once.
    static ELEVATED: std::cell::RefCell<Option<IClassFactory>> =
        const { std::cell::RefCell::new(None) };
}

/// The copy engine's elevated server for one operation run as administrator (#586). The engine
/// in Arke's own process can't elevate with no window of its own (`FOF_NO_UI`): it fails with
/// "access denied" and never asks. So the engine itself runs elevated, in a COM surrogate
/// started through the elevation moniker, which is when the system asks the user (UAC). Each
/// [`run`] on this thread with `elevate` gets its engine from it until this drops. Create it
/// once COM is initialized on the thread and drop it before COM is uninitialized.
pub(super) struct Elevated(());

impl Elevated {
    /// Starts the elevated server; the prompt is owned by `owner`. Fails with `ERROR_CANCELLED`
    /// when the user says no.
    ///
    /// # Safety
    /// COM must be initialized on this thread.
    pub(super) unsafe fn begin(owner: Option<WindowRef>) -> windows::core::Result<Self> {
        // SAFETY: guaranteed by the caller.
        let factory = unsafe { elevated_class(owner) }?;
        ELEVATED.with_borrow_mut(|slot| *slot = Some(factory));
        Ok(Self(()))
    }
}

impl Drop for Elevated {
    fn drop(&mut self) {
        // Releases the server, which then exits.
        ELEVATED.with_borrow_mut(|slot| *slot = None);
    }
}

/// The copy engine's class object in a new elevated server. The class object rather than
/// `new:`, so the parts of one operation share one server and one prompt.
///
/// # Safety
/// COM must be initialized on this thread.
unsafe fn elevated_class(owner: Option<WindowRef>) -> windows::core::Result<IClassFactory> {
    let mut options = BIND_OPTS3::default();
    options.Base.Base.cbStruct = size_of::<BIND_OPTS3>() as u32;
    options.Base.dwClassContext = CLSCTX_LOCAL_SERVER.0;
    if let Some(owner) = owner {
        // Owns the prompt, so it comes up in front of Arke.
        options.hwnd = HWND(owner.raw() as *mut _);
    }
    // SAFETY: COM is initialized (the caller); options is a BIND_OPTS3 whose cbStruct says so,
    // alive for the call.
    unsafe {
        CoGetObject(
            ELEVATED_ENGINE,
            Some(std::ptr::from_ref(&options).cast::<BIND_OPTS>()),
        )
    }
}

/// The class object of `CLSID_FileOperation`, the copy engine, in an elevated server. Windows
/// registers the class for elevation (its `Elevation\Enabled` key).
const ELEVATED_ENGINE: PCWSTR =
    windows::core::w!("Elevation:Administrator!clsid:{3AD05575-8857-4850-9277-11B85BDB8E09}");

/// A copy engine in the elevated server of [`Elevated`]; outside one, in a server of its own,
/// which asks the user again.
///
/// # Safety
/// COM must be initialized on this thread.
unsafe fn elevated_engine(owner: Option<WindowRef>) -> windows::core::Result<IFileOperation> {
    let factory = match ELEVATED.with_borrow(Clone::clone) {
        Some(factory) => factory,
        // SAFETY: guaranteed by the caller.
        None => unsafe { elevated_class(owner) }?,
    };
    // SAFETY: COM is initialized (the caller); no aggregation.
    unsafe { factory.CreateInstance(None) }
}

/// The item's own name when [`shell_item`] hands it to the engine by its 8.3 name, which the
/// engine would otherwise give the copy; `None` for every path that fits `MAX_PATH`.
fn own_name_if_shortened(path: &Path) -> Option<&std::ffi::OsStr> {
    let name = path.file_name()?;
    (long_path::shell_form(path).file_name() != Some(name)).then_some(name)
}

/// What a copy or move adds to the engine's flags, so that its conflict dialog never comes up. Arke
/// has settled every name, and the sink refuses any target taken by anything else
/// ([`guard`](super::guard)) before the engine gets to it; a folder of the same name never reaches
/// the engine either (Arke hands over its items instead). Files the user chose to replace run on
/// their own ([`engine_settled`](super::perform::engine_settled)) and are written over without
/// asking (`FOF_NOCONFIRMATION`). Everything else gets a new name should its name be taken after
/// all, in the moment between the sink's look and the write (`FOF_RENAMEONCOLLISION`), which is
/// also how the engine names a copy beside itself, as File Explorer does ("a - Copy.txt"). Other
/// confirmations stay as Windows asks them; with Arke's progress there is no window to ask in
/// (`FOF_NOERRORUI`), so an item whose properties the destination can't keep fails
/// ([`FailReason::PropertiesLost`]) and Arke asks. Run again once the user agrees
/// ([`SettledOp::drop_properties`]), it goes without them (`FOF_NOCONFIRMATION`).
///
/// [`FailReason::PropertiesLost`]: arke_core::failure::FailReason::PropertiesLost
fn settled_flags(settled: &SettledOp) -> FILEOPERATION_FLAGS {
    let flags = if settled.renames_on_collision() {
        FOF_RENAMEONCOLLISION | FOF_NOCONFIRMMKDIR
    } else {
        debug_assert!(
            settled
                .items
                .iter()
                .all(|item| item.landing == Landing::Replaces),
            "only files to replace run without a question"
        );
        FOF_NOCONFIRMATION | FOF_NOCONFIRMMKDIR
    };
    if settled.drop_properties {
        flags | FOF_NOCONFIRMATION
    } else {
        flags
    }
}

/// Logs while the copy engine is still in `PerformOperations` after [`EngineWatch::FIRST`] and
/// then every [`EngineWatch::EVERY`], so an operation that hangs inside it (a lock, a shell
/// extension, a dialog nobody sees) shows in the log while it hangs, not only once it ends. Once
/// the operation is cancelled (`progress`), cuts short the I/O the engine's thread (`io`) is stuck
/// in (`stuck_io.rs`): the engine looks at a cancel only between two reads or writes. Dropping it
/// stops the watch.
struct EngineWatch(Option<std::sync::mpsc::Sender<()>>);

impl EngineWatch {
    const FIRST: std::time::Duration = std::time::Duration::from_secs(10);
    const EVERY: std::time::Duration = std::time::Duration::from_secs(30);

    fn start(
        flags: FILEOPERATION_FLAGS,
        progress: Option<std::sync::Arc<crate::types::OpProgress>>,
        io: std::sync::Arc<IoThreads>,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("copy engine watch".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let mut log_at = Self::FIRST;
                let mut cutter = Cutter::default();
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(Cutter::EVERY)
                {
                    if let Some(progress) = &progress {
                        cutter.look(&progress.cancel, &io);
                    }
                    if started.elapsed() >= log_at {
                        log::info!(
                            "copy engine: still running after {:?} (flags {:#x})",
                            started.elapsed(),
                            flags.0
                        );
                        log_at += Self::EVERY;
                    }
                }
            });
        Self(spawned.is_ok().then_some(tx))
    }
}

thread_local! {
    /// The progress of the operation about to run on this thread, from its sink
    /// ([`cancel_anytime`]), for [`finish`]'s watch.
    static WATCHED: std::cell::RefCell<Option<std::sync::Arc<crate::types::OpProgress>>> =
        const { std::cell::RefCell::new(None) };
}

impl Drop for EngineWatch {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// With Arke's progress, lets a cancel stop the engine in the middle of an item ([`CancelWindow`]).
///
/// # Safety
/// `fo` must be valid on this thread and `sink` wrap a [`Recorder`] of this process.
pub(super) unsafe fn cancel_anytime(fo: &IFileOperation, sink: &IFileOperationProgressSink) {
    // SAFETY: guaranteed by the caller.
    let progress = unsafe { CancelWindow::progress_of(sink) };
    WATCHED.with(|watched| *watched.borrow_mut() = progress);
    if !HIDE_PROGRESS.get() || WINDOWS_ASKS.get() {
        return;
    }
    // SAFETY: guaranteed by the caller.
    if let Some(window) = unsafe { CancelWindow::of(sink) } {
        // Without it a cancel still stops the engine after the item.
        // SAFETY: both are valid interfaces; the engine keeps its own reference.
        if let Err(err) = unsafe { fo.SetProgressDialog(&window) } {
            log::info!("copy engine didn't take the progress window: {err}");
        }
    }
}

/// Sets flags and owner window, performs the operations and maps the result. `elevate`: `fo` runs
/// in an elevated server ([`Elevated`]) and shows no window of its own; progress goes to the sink.
///
/// # Safety
/// COM must be initialized on this thread and `fo` created on it.
pub(super) unsafe fn finish(
    fo: &IFileOperation,
    flags: FILEOPERATION_FLAGS,
    owner: Option<WindowRef>,
    silent: bool,
    elevate: bool,
) -> Result<OpOutcome, PlatformError> {
    let flags = if silent { flags | FOF_NO_UI } else { flags };
    let flags = if elevate {
        flags | FOFX_REQUIREELEVATION | FOF_NO_UI
    } else {
        flags
    };
    // With Arke's own progress: no progress window (FOF_SILENT) and no error UI
    // (FOF_NOERRORUI; failures are skipped and reported at the end). Confirmations remain, but
    // the engine asks some of them in its progress window: a name conflict it put off to the end
    // of a long copy (COPYENGINE_S_PENDING) is asked there, hidden, and the operation waits for
    // ever with neither progress nor a way to cancel (#642, in 0.10, when Windows still asked
    // about a paste's names). So nothing that can meet a taken name runs here without
    // FOF_NOCONFIRMATION or FOF_RENAMEONCOLLISION (`settled_flags`, `undo_with`).
    let flags = if HIDE_PROGRESS.get() {
        flags | FOF_SILENT | FOF_NOERRORUI
    } else {
        flags
    };
    // Its question about items that don't fit the Recycle Bin needs its window (#1132).
    let flags = if WINDOWS_ASKS.get() {
        FILEOPERATION_FLAGS(flags.0 & !FOF_SILENT.0)
    } else {
        flags
    };
    // SAFETY: guaranteed by the caller, see `# Safety`.
    unsafe { fo.SetOperationFlags(flags) }?;
    if let (Some(hwnd), false) = (owner, silent) {
        // Parent dialogs to the Arke window; failure doesn't affect the operation.
        // SAFETY: guaranteed by the caller; the window handle is only a parent for dialogs.
        let _ = unsafe { fo.SetOwnerWindow(HWND(hwnd.raw() as *mut _)) };
    }
    let started = std::time::Instant::now();
    let io = std::sync::Arc::new(IoThreads::default());
    let entered = io.enter();
    let progress = WATCHED.with(|watched| watched.borrow_mut().take());
    let watch = EngineWatch::start(flags, progress, std::sync::Arc::clone(&io));
    // SAFETY: guaranteed by the caller, see `# Safety`.
    let result = unsafe { fo.PerformOperations() };
    drop(watch);
    drop(entered);
    // SAFETY: guaranteed by the caller, see `# Safety`.
    let aborted = unsafe { fo.GetAnyOperationsAborted() }.is_ok_and(windows::core::BOOL::as_bool);
    log::info!(
        "copy engine: {} in {:?} (flags {:#x})",
        match &result {
            Ok(()) if aborted => "aborted".to_owned(),
            Ok(()) => "done".to_owned(),
            Err(e) => format!("failed {:#010x}", e.code().0),
        },
        started.elapsed(),
        flags.0
    );
    match result {
        Ok(()) if aborted => Ok(OpOutcome::Cancelled),
        Ok(()) => Ok(OpOutcome::Done),
        Err(e)
            if e.code() == ERROR_CANCELLED.to_hresult()
                || e.code() == COPYENGINE_E_USER_CANCELLED =>
        {
            Ok(OpOutcome::Cancelled)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run as administrator, the engine comes from the elevation moniker for the copy engine's
    /// own class, asked for its class object so one prompt serves every part (#586).
    #[test]
    fn elevated_engine_is_the_copy_engine() {
        // SAFETY: a static NUL-terminated wide string.
        let moniker = unsafe { ELEVATED_ENGINE.to_string() }.unwrap();
        let (prefix, clsid) = moniker.split_once("!clsid:").unwrap();
        assert_eq!(prefix, "Elevation:Administrator");
        let clsid = clsid.strip_prefix('{').unwrap().strip_suffix('}').unwrap();
        assert_eq!(windows::core::GUID::try_from(clsid).unwrap(), FileOperation);
    }

    /// No copy or move lets the engine ask about a name: a run of files to replace writes over
    /// them, and any other run renames what turns out to be taken (which also names a copy beside
    /// itself); a run never mixes the two.
    #[test]
    fn copies_and_moves_never_let_windows_ask() {
        let has =
            |flags: FILEOPERATION_FLAGS, flag: FILEOPERATION_FLAGS| (flags.0 & flag.0) == flag.0;
        let copy = FileOp::Copy {
            sources: vec![PathBuf::from(r"C:\s\a.txt")],
            dest: PathBuf::from(r"C:\d"),
        };
        let moved = FileOp::Move {
            sources: vec![PathBuf::from(r"C:\s\a.txt")],
            dest: PathBuf::from(r"C:\d"),
        };
        let beside = FileOp::Copy {
            sources: vec![PathBuf::from(r"C:\s\a.txt")],
            dest: PathBuf::from(r"C:\s"),
        };
        for op in [copy.clone(), moved, beside] {
            let flags = settled_flags(&SettledOp::unchecked(op.clone()));
            assert!(has(flags, FOF_RENAMEONCOLLISION), "{op:?}");
            assert!(has(flags, FOF_NOCONFIRMMKDIR), "{op:?}");
            assert!(!has(flags, FOF_NOCONFIRMATION), "{op:?}");
        }
        let mut replacing = SettledOp::unchecked(copy.clone());
        replacing.items[0].landing = Landing::Replaces;
        let flags = settled_flags(&replacing);
        assert!(has(flags, FOF_NOCONFIRMATION));
        assert!(
            !has(flags, FOF_RENAMEONCOLLISION),
            "it would skip the replace"
        );
        // Items run again without the properties the destination can't keep (#613): the engine
        // goes on without them instead of failing, and still renames rather than replaces.
        let dropping = SettledOp {
            drop_properties: true,
            ..SettledOp::unchecked(copy)
        };
        let flags = settled_flags(&dropping);
        assert!(has(flags, FOF_NOCONFIRMATION));
        assert!(has(flags, FOF_RENAMEONCOLLISION));
        assert!(has(flags, FOF_NOCONFIRMMKDIR));
    }
}

}

mod long_retry {
//! What the copy engine leaves of an item with a path past `MAX_PATH` (#1905).
//!
//! The engine can't copy such a path. It reports the first item it can't take (as an 8.3 name, or
//! as a bare name with no folder, `SEGMEN~1`) and stops the whole operation there, so besides that
//! item what comes after it is never tried and nothing says so. After it ran,
//! [`complete`] finds the items of the copy that hold the failed path, and copies here, by
//! [`fast_copy::copy_too_long`], whatever of them is not at the destination yet (the same for the
//! items it never got to), to any drive. Costs nothing when the engine had no such failure.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::failure::FailReason;

use super::engine::EngineUndo;
use crate::error::PlatformError;
use crate::types::{ItemFailure, Landing, OpOutcome, OpProgress, SettledOp, Undo};
use crate::windows::{fast_copy, long_path};

/// Entries looked at, at most, when finding a failed item by its short name or what is left to
/// copy of a folder.
const SCAN_MAX: usize = 200_000;

/// Whether the engine failed on `failure` for a path it can't take: its reason (every code the
/// engine and Windows give for a path too long map to [`FailReason::PathTooLong`], in
/// `arke_core::failure`), or a path past `MAX_PATH` whatever it says (a long path that "isn't
/// found" is one the engine couldn't parse).
fn too_long(failure: &ItemFailure) -> bool {
    failure.reason == FailReason::PathTooLong || long_path::engine_cannot_take(&failure.path)
}

/// `path` relative to `base`, the names compared without regard to case; `None` when it isn't in it.
fn relative_to(path: &Path, base: &Path) -> Option<PathBuf> {
    use arke_core::path::unverbatim;
    let (path, base) = (unverbatim(path), unverbatim(base));
    let lower = |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
    let mut inside = path.components();
    for part in base.components() {
        if lower(inside.next()?) != lower(part) {
            return None;
        }
    }
    Some(inside.as_path().to_path_buf())
}

/// Whether anything under `root` is named `short` (an 8.3 name) or has it as its short name.
fn holds_short_name(root: &Path, short: &std::ffi::OsStr) -> bool {
    let mut dirs = vec![arke_core::path::verbatim(root)];
    let mut seen = 0usize;
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > SCAN_MAX {
                return false;
            }
            let path = entry.path();
            let named = entry.file_name().eq_ignore_ascii_case(short)
                || long_path::short_form(&path)
                    .and_then(|s| s.file_name().map(|n| n.eq_ignore_ascii_case(short)))
                    .unwrap_or(false);
            if named {
                return true;
            }
            if entry
                .file_type()
                .is_ok_and(|t| t.is_dir() && !t.is_symlink())
            {
                dirs.push(path);
            }
        }
    }
    false
}

/// Which of `sources` (the items being copied) holds `failed`, as the engine reported it: by a
/// path (in 8.3 form or not, read back to the long names), or, when it gave only a name, by that
/// name looked for inside each (as its short name too).
fn owner_of(sources: &[&Path], failed: &Path) -> Option<usize> {
    let has_folder = failed.parent().is_some_and(|p| !p.as_os_str().is_empty());
    if has_folder {
        let long = super::long_form(failed);
        // A source can be given in 8.3 form too (a temp folder under C:\Users\RUNNER~1): both
        // sides are compared by their long names as well.
        return sources.iter().position(|source| {
            relative_to(failed, source).is_some()
                || relative_to(&long, source).is_some()
                || relative_to(&long, &super::long_form(source)).is_some()
        });
    }
    let name = failed.file_name()?;
    sources
        .iter()
        .position(|source| holds_short_name(source, name))
}

/// What of the folder `source` isn't in its copy `copy` yet: each missing entry with the folder it
/// goes into. Folders in both are looked into.
fn missing_in(source: &Path, copy: &Path, out: &mut Vec<(PathBuf, PathBuf)>, seen: &mut usize) {
    use arke_core::path::verbatim;
    let Ok(entries) = std::fs::read_dir(verbatim(source)) else {
        return;
    };
    for entry in entries.flatten() {
        *seen += 1;
        if *seen > SCAN_MAX {
            return;
        }
        let name = entry.file_name();
        let (from, into) = (source.join(&name), copy.join(&name));
        match std::fs::symlink_metadata(verbatim(&into)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.push((from, copy.to_path_buf()));
            }
            Ok(there)
                if there.is_dir()
                    && entry
                        .file_type()
                        .is_ok_and(|t| t.is_dir() && !t.is_symlink()) =>
            {
                missing_in(&from, &into, out, seen);
            }
            _ => {}
        }
    }
}

/// What finishing one item of the operation here came to ([`finish_item`]).
struct Finished {
    /// What failed while copying, or couldn't be taken.
    failed: Vec<ItemFailure>,
    /// Top-level copies made, for the undo.
    made_top: Vec<PathBuf>,
    /// Everything of the item is now at its copy.
    clean: bool,
}

/// Copies here what is missing of `item` at `copy` (all of it when nothing is there), folder by
/// folder. Sets `cancelled` when the operation is cancelled; stops then.
fn finish_item(
    item: &crate::types::Placed,
    copy: &Path,
    progress: &Arc<OpProgress>,
    cancelled: &mut bool,
) -> Finished {
    let mut parts: Vec<(PathBuf, PathBuf)> = Vec::new();
    if fast_copy::absent(&arke_core::path::verbatim(copy)) {
        parts.push((item.source.clone(), item.folder.clone()));
    } else {
        missing_in(&item.source, copy, &mut parts, &mut 0);
    }
    let mut done = Finished {
        failed: Vec::new(),
        made_top: Vec::new(),
        clean: true,
    };
    let mut folders: Vec<PathBuf> = Vec::new();
    for (_, folder) in &parts {
        if !folders.contains(folder) {
            folders.push(folder.clone());
        }
    }
    for folder in folders {
        if *cancelled || progress.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            *cancelled = true;
            break;
        }
        let from: Vec<PathBuf> = parts
            .iter()
            .filter(|(_, into)| *into == folder)
            .map(|(from, _)| from.clone())
            .collect();
        let copied = fast_copy::copy_too_long(&from, &folder, progress);
        *cancelled = copied.cancelled;
        done.clean &= copied.failed.is_empty() && copied.rest.is_empty();
        done.failed.extend(copied.failed);
        // What it couldn't take stays unsaid by the engine too: say it here.
        done.failed.extend(
            copied
                .rest
                .into_iter()
                .map(|(_, path)| ItemFailure::new(path, FailReason::Other, String::new())),
        );
        if folder == item.folder {
            done.made_top
                .extend(copied.made.into_iter().map(|(_, shown)| shown));
        }
    }
    done
}

/// After the copy engine ran with `done`: copies here what it couldn't for a path past `MAX_PATH`
/// (module docs). What that copies is no longer a failure and joins the undo; what can't be taken
/// stays reported, and what fails there is reported with its own reason.
pub(super) fn complete(
    op: &SettledOp,
    (result, undo): (Result<OpOutcome, PlatformError>, EngineUndo),
    progress: &Arc<OpProgress>,
) -> (Result<OpOutcome, PlatformError>, EngineUndo) {
    let Err(PlatformError::Items { failed }) = &result else {
        return (result, undo);
    };
    let longs: Vec<usize> = (0..failed.len())
        .filter(|&at| too_long(&failed[at]))
        .collect();
    if longs.is_empty() {
        return (result, undo);
    }
    let items: Vec<_> = op
        .items
        .iter()
        .filter(|item| item.landing == Landing::Free && item.source.file_name().is_some())
        .collect();
    let sources: Vec<&Path> = items.iter().map(|item| item.source.as_path()).collect();
    let copy_of = |at: usize| {
        let item = items[at];
        item.folder
            .join(item.source.file_name().unwrap_or_default())
    };
    let owners: Vec<(usize, usize)> = longs
        .iter()
        .filter_map(|&at| Some((at, owner_of(&sources, &failed[at].path)?)))
        .collect();
    // The items holding a failure, and those the engine never got to (nothing of them is there,
    // and nothing says why).
    let mut wanted: BTreeSet<usize> = owners.iter().map(|&(_, item)| item).collect();
    for (at, item) in items.iter().enumerate() {
        let untouched = fast_copy::absent(&arke_core::path::verbatim(&copy_of(at)))
            && !failed
                .iter()
                .any(|f| relative_to(&f.path, &item.source).is_some());
        if untouched {
            wanted.insert(at);
        }
    }
    let mut extra: Vec<ItemFailure> = Vec::new();
    let mut made_top: Vec<PathBuf> = Vec::new();
    let mut whole: BTreeSet<usize> = BTreeSet::new();
    let mut cancelled = false;
    for &at in &wanted {
        let done = finish_item(items[at], &copy_of(at), progress, &mut cancelled);
        extra.extend(done.failed);
        made_top.extend(done.made_top);
        if done.clean {
            whole.insert(at);
        }
    }
    let resolved: BTreeSet<usize> = owners
        .iter()
        .filter(|(_, item)| whole.contains(item))
        .map(|&(at, _)| at)
        .collect();
    if resolved.is_empty() && extra.is_empty() && made_top.is_empty() && !cancelled {
        return (result, undo);
    }
    let mut remaining: Vec<ItemFailure> = failed
        .iter()
        .enumerate()
        .filter(|(at, _)| !resolved.contains(at))
        .map(|(_, fail)| fail.clone())
        .collect();
    remaining.extend(extra);
    let result = if cancelled {
        Ok(OpOutcome::Cancelled)
    } else if remaining.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        Err(PlatformError::Items { failed: remaining })
    };
    let undo = if made_top.is_empty() {
        undo
    } else {
        undo.and(EngineUndo::Recorded(Some(Undo::Remove(made_top))))
    };
    (result, undo)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// A failed path is found inside its item whatever its case or `\\?\` form.
    #[test]
    fn a_failed_path_is_found_inside_its_item() {
        let base = Path::new(r"C:\Src\Folder");
        assert_eq!(
            relative_to(Path::new(r"c:\src\folder\a\b.txt"), base),
            Some(PathBuf::from(r"a\b.txt"))
        );
        assert_eq!(
            relative_to(Path::new(r"\\?\C:\Src\Folder"), base),
            Some(PathBuf::new())
        );
        assert_eq!(relative_to(Path::new(r"C:\Src\Other\a.txt"), base), None);
        assert_eq!(relative_to(Path::new(r"C:\Src"), base), None);
    }

    /// Every code the engine and Windows give for a path too long counts, and so does a failure
    /// of a path past the limit whatever its reason.
    #[test]
    fn a_too_long_failure_is_told_by_code_or_by_path() {
        let of = |hr: u32, path: &str| {
            ItemFailure::new(
                PathBuf::from(path),
                arke_core::failure::from_hresult(hr.cast_signed()),
                String::new(),
            )
        };
        // COPYENGINE_E_PATH_TOO_DEEP_SRC / _DEST, ERROR_FILENAME_EXCED_RANGE as an HRESULT.
        for hr in [0x8027_001D, 0x8027_001E, 0x8007_00CE] {
            assert!(too_long(&of(hr, r"C:\a")), "{hr:#x}");
        }
        assert!(!too_long(&of(0x8007_0005, r"C:\a")), "access denied");
        let deep = format!(r"C:\{}", "d".repeat(270));
        assert!(
            too_long(&of(0x8007_0003, &deep)),
            "not found on a long path"
        );
    }

    /// The engine reports the first long folder as `SEGMEN~1`, with its folder or with nothing:
    /// either finds the item that holds it. Needs 8.3 names on the temp drive.
    #[test]
    fn a_short_name_finds_its_item() {
        let tmp = tempfile::Builder::new()
            .prefix("arke-test-longretry-")
            .tempdir()
            .unwrap();
        let (one, two) = (tmp.path().join("one"), tmp.path().join("two"));
        let chain = one.join("segment-of-a-long-path-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
        fs::create_dir_all(&chain).unwrap();
        fs::write(chain.join("deep.txt"), b"x").unwrap();
        fs::create_dir_all(&two).unwrap();
        let Some(short) = long_path::short_form(&chain) else {
            return;
        };
        let sources = [two.as_path(), one.as_path()];
        assert_eq!(owner_of(&sources, &short), Some(1), "by its 8.3 path");
        let bare = PathBuf::from(short.file_name().unwrap());
        assert_eq!(owner_of(&sources, &bare), Some(1), "by the name alone");
        assert_eq!(owner_of(&sources, Path::new("NOTHER~1")), None);
    }

    /// What of a folder isn't in its copy yet, however deep, and not what is.
    #[test]
    fn what_is_missing_from_a_copy_is_found() {
        let tmp = tempfile::Builder::new()
            .prefix("arke-test-longretry-")
            .tempdir()
            .unwrap();
        let (src, copy) = (tmp.path().join("src"), tmp.path().join("copy"));
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::create_dir_all(copy.join("a")).unwrap();
        fs::write(src.join("a/there.txt"), b"1").unwrap();
        fs::write(copy.join("a/there.txt"), b"1").unwrap();
        fs::write(src.join("a/b/deep.txt"), b"2").unwrap();
        fs::write(src.join("top.txt"), b"3").unwrap();
        let mut out = Vec::new();
        missing_in(&src, &copy, &mut out, &mut 0);
        out.sort();
        assert_eq!(
            out,
            [
                (src.join("a/b"), copy.join("a")),
                (src.join("top.txt"), copy.clone()),
            ]
        );
    }
}

}

mod perform {
//! The file operations the app runs: copies and moves Arke has settled, with its own fast paths
//! for what they can take and the copy engine for the rest, recycling and permanent deletes,
//! and operations run as administrator; and how their parts' results and undo steps merge.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::Win32::Foundation::ERROR_CANCELLED;

use super::engine::{Elevated, EngineUndo, perform_recorded};
use super::recycle::{ask_over, recycle_tracked};
use super::{Com, HIDE_PROGRESS, WINDOWS_ASKS, run_on_sta};
use crate::error::PlatformError;
use crate::types::WindowRef;
use crate::types::{FileOp, ItemFailure, Landing, OpOutcome, Placed, PutBack, SettledOp, Undo};
use crate::windows::{fast_copy, fast_move, fast_recycle, purge, shell_notify};

/// Runs a file operation. `silent` suppresses all dialogs, including the permanent
/// delete confirmation; tests only.
pub fn perform(
    op: &FileOp,
    owner: Option<WindowRef>,
    silent: bool,
) -> Result<OpOutcome, PlatformError> {
    perform_undoable(op, owner, silent).0
}

/// Runs a file operation and records how to undo it. A copy or move goes under the items' own
/// names: one whose name is taken is refused ([`SettledOp::unchecked`]), never replaced, and
/// Windows asks nothing about it.
pub fn perform_undoable(
    op: &FileOp,
    owner: Option<WindowRef>,
    silent: bool,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let _watches = arke_core::watches::hold(op.leaving());
    let (result, undo) = perform_recorded(op, owner, silent, None, None, false);
    (result, undo.recorded())
}

/// Pastes the clipboard's own data object into `dest` through the copy engine, with progress
/// reported to `progress` and no window of the engine's own (#678): for files the clipboard lists
/// that aren't there, which their program (a virtual machine's tools) brings over only then
/// ([`perform_data_object`](super::engine::perform_data_object)). OLE must be up on this thread
/// (`ComThread::ole`).
pub fn perform_clipboard_paste(
    dest: &Path,
    owner: Option<WindowRef>,
    progress: &Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    // SAFETY: plain call; OLE is initialized on this thread by the caller.
    let data = match unsafe { windows::Win32::System::Ole::OleGetClipboard() } {
        Ok(data) => data,
        Err(e) => return (Err(e.into()), None),
    };
    let started = std::time::Instant::now();
    let (result, undo) =
        super::engine::perform_data_object(&data, dest, owner, Arc::clone(progress));
    log::info!(
        "paste: the clipboard's data object copied by the engine in {:?}: {}",
        started.elapsed(),
        if result.is_ok() { "done" } else { "failed" }
    );
    (result, undo.recorded())
}

/// Runs a file operation with progress reported to `progress` instead of Windows'
/// progress window. A copy or move Arke hasn't settled goes under the items' own names, and one
/// whose name is taken is refused ([`SettledOp::unchecked`]); Windows shows no conflict dialog.
pub fn perform_tracked(
    op: &FileOp,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    summarized(op, progress, || tracked(op, owner, progress))
}

/// Runs `run`, an operation of Arke's with `progress`, and leaves the line that sums it up on
/// `progress.log` for the app's log (see [`crate::op_summary`]). Only copies, moves and deletes
/// get one: a rename or a new folder says all there is in the app's own line.
fn summarized<T>(
    op: &FileOp,
    progress: &crate::types::OpProgress,
    run: impl FnOnce() -> (Result<OpOutcome, PlatformError>, T),
) -> (Result<OpOutcome, PlatformError>, T) {
    let items = match op {
        FileOp::Copy { sources: paths, .. }
        | FileOp::Move { sources: paths, .. }
        | FileOp::Delete { paths, .. } => paths.len(),
        _ => return run(),
    };
    let started = std::time::Instant::now();
    let done = run();
    summarize(items, started, progress, &done.0);
    done
}

/// Leaves the summary line of an operation of `items` items that began at `started` and ended in
/// `result` on `progress.log`. Looks up which programs hold the first few files in use that
/// weren't looked up already, which is why this runs on the operation's own thread, after it.
pub(super) fn summarize(
    items: usize,
    started: std::time::Instant,
    progress: &crate::types::OpProgress,
    result: &Result<OpOutcome, PlatformError>,
) {
    use std::sync::atomic::Ordering;
    let failed: &[ItemFailure] = match result {
        Err(PlatformError::Items { failed } | PlatformError::Stopped { failed, .. }) => failed,
        _ => &[],
    };
    let ran = progress.log.paths();
    let facts = crate::op_summary::Facts {
        items,
        entries: progress.done.load(Ordering::Relaxed),
        bytes: progress.bytes.load(Ordering::Relaxed),
        took: started.elapsed(),
        ran: &ran,
        files: &progress.log.files,
        failed,
    };
    progress.log.set_line(crate::op_summary::summary(
        &facts,
        crate::windows::inuse::holders,
    ));
}

/// [`perform_tracked`], without the summary.
fn tracked(
    op: &FileOp,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    if matches!(op, FileOp::Copy { .. } | FileOp::Move { .. }) {
        return settled(&SettledOp::unchecked(op.clone()), owner, progress);
    }
    if let FileOp::Delete {
        paths,
        recycle: true,
    } = op
    {
        return recycle_tracked(paths, owner, progress);
    }
    let _watches = arke_core::watches::hold(op.leaving());
    // Permanent deletes are done by Arke (no Windows error UI, links removed without touching
    // their targets; see windows/purge.rs). Nothing to undo.
    if let FileOp::Delete {
        paths,
        recycle: false,
    } = op
    {
        return (purge::purge(paths, progress), None);
    }
    HIDE_PROGRESS.set(true);
    let (result, undo) =
        perform_recorded(op, owner, false, Some(Arc::clone(progress)), None, false);
    HIDE_PROGRESS.set(false);
    (result, undo.recorded())
}

/// Runs a copy or move whose name conflicts Arke has settled with the user ([`SettledOp`]), with
/// Arke's progress: every item lands where it says, the engine asks nothing, and a target taken by
/// anything the user didn't choose to replace is refused ([`guard`](super::guard)). Same-volume
/// renames and fast copies take what they can of the items going under their own names, as before.
/// A move removes the folders it emptied by moving their items one by one into folders of the same
/// names. Any other operation runs as [`perform_tracked`] runs it.
pub fn perform_settled(
    op: &SettledOp,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    summarized(&op.op, progress, || settled(op, owner, progress))
}

/// [`perform_settled`], without the summary.
fn settled(
    op: &SettledOp,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    match &op.op {
        // With fast copy off too when items come from WSL, which the engine can't copy (#594).
        FileOp::Copy { sources, dest } if fast_copy::takes(sources, fast_copy::enabled()) => {
            copy_tracked(op, dest, owner, progress)
        }
        FileOp::Copy { .. } => {
            let (result, undo) = engine_settled(op, owner, progress, false);
            (result, undo.recorded())
        }
        FileOp::Move { .. } => move_tracked(op, owner, progress),
        other => tracked(other, owner, progress),
    }
}

/// What undoes an operation that Arke did in part itself (`fast`) and in part through the
/// engine. Nothing when the engine's part went unrecorded: an undo of only some of the items
/// would look like it undid the whole operation.
pub(super) fn with_fast(engine: EngineUndo, fast: Vec<PutBack>) -> Option<Undo> {
    match engine {
        EngineUndo::Unrecorded => None,
        EngineUndo::Recorded(undo) if fast.is_empty() => undo,
        EngineUndo::Recorded(Some(Undo::PutBack(mut items))) => {
            items.extend(fast);
            Some(Undo::PutBack(items))
        }
        EngineUndo::Recorded(_) => Some(Undo::PutBack(fast)),
    }
}

/// The result of two parts of one operation run one after the other: failures of both, or the
/// first that stopped it.
pub(super) fn and_then(
    first: Result<OpOutcome, PlatformError>,
    then: Result<OpOutcome, PlatformError>,
) -> Result<OpOutcome, PlatformError> {
    match first {
        Ok(OpOutcome::Done) => then,
        Err(PlatformError::Items { failed }) => with_failures(then, failed),
        stopped => stopped,
    }
}

/// Whether the second part of an operation should still run after `first`.
fn goes_on(first: &Result<OpOutcome, PlatformError>) -> bool {
    matches!(
        first,
        Ok(OpOutcome::Done) | Err(PlatformError::Items { .. })
    )
}

/// Runs the items of a settled copy or move through the engine, with Arke's progress (and as
/// administrator when `elevate`). The files to replace need the engine to write over them without
/// asking (`FOF_NOCONFIRMATION`), everything else to get a new name rather than a question if its
/// name is taken after all (see [`settled_flags`](super::engine::settled_flags)): when both kinds
/// are there, they run one after the other.
pub(super) fn engine_settled(
    op: &SettledOp,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
    elevate: bool,
) -> (Result<OpOutcome, PlatformError>, EngineUndo) {
    if op.items.is_empty() {
        return (Ok(OpOutcome::Done), EngineUndo::Recorded(None));
    }
    let replacing = |item: &Placed| item.landing == Landing::Replaces;
    if op.items.iter().any(replacing) && !op.items.iter().all(replacing) {
        let (replace, rest): (Vec<Placed>, Vec<Placed>) =
            op.items.iter().cloned().partition(replacing);
        let (first, first_undo) = engine_settled(&op.with_items(rest), owner, progress, elevate);
        if !goes_on(&first) {
            return (first, first_undo);
        }
        let (then, then_undo) = engine_settled(&op.with_items(replace), owner, progress, elevate);
        return (and_then(first, then), first_undo.and(then_undo));
    }
    HIDE_PROGRESS.set(true);
    let done = perform_recorded(
        &op.op,
        owner,
        false,
        Some(Arc::clone(progress)),
        Some(op),
        elevate,
    );
    HIDE_PROGRESS.set(false);
    // The one place every copy meets the engine, so the one place what it can't copy is taken over
    // (#1905). An elevated run is another process's: its failures are reported as they are.
    if !elevate && matches!(op.op, FileOp::Copy { .. }) && done.0.is_err() {
        return super::long_retry::complete(op, done, progress);
    }
    done
}

/// Whether `placed` goes under its own name straight into the folder `dest`: what the fast paths
/// may take.
fn free_in(placed: &Placed, dest: &Path) -> bool {
    placed.landing == Landing::Free
        && arke_core::path::key(&placed.folder) == arke_core::path::key(dest)
}

/// A settled copy with fast copy on, or with items from WSL (windows/fast_copy.rs): Arke copies
/// what it can take of the items going under their own names into the destination, then the
/// engine copies the rest, so whatever it renames sees Arke's copies. Failures and undo are
/// merged.
fn copy_tracked(
    op: &SettledOp,
    dest: &Path,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let (free, others): (Vec<&Placed>, Vec<&Placed>) =
        op.items.iter().partition(|item| free_in(item, dest));
    let sources: Vec<PathBuf> = free.iter().map(|item| item.source.clone()).collect();
    let fast = fast_copy::copy(&sources, dest, progress);
    finish_copy(op, dest, fast, &free, others, &mut |part| {
        // The engine reports its own work, starting from nothing.
        progress.reset_work();
        engine_settled(part, owner, progress, false)
    })
}

/// Runs a part of a settled copy through the engine.
type Engine<'a> = dyn FnMut(&SettledOp) -> (Result<OpOutcome, PlatformError>, EngineUndo) + 'a;

/// The rest of [`copy_tracked`] once Arke copied what it could (`fast`, of the items `free`): the
/// `engine` copies what Arke left and the `others`, then tries what Arke was refused
/// ([`retry_denied`]).
fn finish_copy(
    op: &SettledOp,
    dest: &Path,
    mut fast: fast_copy::Copied,
    free: &[&Placed],
    others: Vec<&Placed>,
    engine: &mut Engine<'_>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    if fast.cancelled {
        // Like the engine: what is copied stays, and undo removes it.
        let undo = fast_copy::merged_undo(&fast, dest, None);
        return (Ok(OpOutcome::Cancelled), undo);
    }
    let left: Vec<Placed> = fast
        .rest
        .iter()
        .filter_map(|(ix, _)| free.get(*ix).copied().cloned())
        .chain(others.into_iter().cloned())
        .collect();
    let (mut result, mut engine_undo) = if left.is_empty() {
        (Ok(OpOutcome::Done), EngineUndo::Recorded(None))
    } else {
        engine(&op.with_items(left))
    };
    if !fast.denied.is_empty() && goes_on(&result) {
        let (tried, created) = retry_denied(op, &fast.denied, engine);
        result = and_then(result, tried);
        fast.date_again();
        engine_undo = match created {
            Some(created) => {
                let others = fast.adopt(created);
                let others = (!others.is_empty()).then_some(Undo::Remove(others));
                engine_undo.and(EngineUndo::Recorded(others))
            }
            None => EngineUndo::Unrecorded,
        };
    }
    let undo = match engine_undo {
        EngineUndo::Recorded(engine) => fast_copy::merged_undo(&fast, dest, engine),
        // See EngineUndo::Unrecorded.
        EngineUndo::Unrecorded => None,
    };
    (with_failures(result, fast.failed), undo)
}

/// How many refused items the engine tries before the others ([`retry_denied`]).
const TRY_FIRST: usize = 16;

/// Has the `engine`, without administrator permission, copy what Windows refused Arke
/// ([`fast_copy::Denied`], #993), and only that: each refused item into the folder it was going to,
/// where nothing has its name. Permission is asked for only after this fails too. When it gets none
/// of the first few through, permission really is missing, and the others are reported as they
/// were refused instead of failing one by one a second time. Also returns what the engine made;
/// `None` when that went unrecorded ([`EngineUndo::Unrecorded`]).
fn retry_denied(
    op: &SettledOp,
    denied: &[fast_copy::Denied],
    engine: &mut Engine<'_>,
) -> (Result<OpOutcome, PlatformError>, Option<Vec<PathBuf>>) {
    let mut created = Some(Vec::new());
    let mut result = Ok(OpOutcome::Done);
    let (first, others) = denied.split_at(denied.len().min(TRY_FIRST));
    for part in [first, others] {
        if part.is_empty() {
            break;
        }
        let refused = || part.iter().map(|item| item.failure.clone()).collect();
        // Nothing got through before: no use trying the others.
        if !std::ptr::eq(part, first) && created.as_ref().is_some_and(Vec::is_empty) {
            result = with_failures(result, refused());
            break;
        }
        let items = part
            .iter()
            .map(|item| Placed {
                source: item.source.clone(),
                folder: item.folder.clone(),
                landing: Landing::Free,
            })
            .collect();
        let (tried, undo) = engine(&op.with_items(items));
        match undo {
            EngineUndo::Recorded(Some(Undo::Remove(made))) => {
                if let Some(created) = created.as_mut() {
                    created.extend(made);
                }
            }
            EngineUndo::Recorded(_) => {}
            EngineUndo::Unrecorded => created = None,
        }
        let tried = match tried {
            // It couldn't start: what Arke was told is what to report.
            Err(error) if !matches!(error, PlatformError::Items { .. }) => {
                log::info!("fast copy: Windows could not try the refused items: {error}");
                Err(PlatformError::Items { failed: refused() })
            }
            other => other,
        };
        result = and_then(result, tried);
        if !goes_on(&result) {
            break;
        }
    }
    log::info!(
        "fast copy: {} refused items handed to Windows, which made {}",
        denied.len(),
        created.as_ref().map_or(0, Vec::len)
    );
    (result, created)
}

/// A settled move: what is only a rename on one volume is renamed here (windows/fast_move.rs),
/// folder by folder, the rest goes through the engine. Then the folders whose items were moved
/// one by one into folders of the same names are removed when nothing is left in them.
fn move_tracked(
    op: &SettledOp,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let _watches = hold_watches(op);
    let mut fast = Vec::new();
    let mut left: Vec<Placed> = Vec::new();
    // The items going under their own names, by the folder they go into, in order.
    let mut groups: Vec<(PathBuf, Vec<&Placed>)> = Vec::new();
    for item in &op.items {
        if item.landing != Landing::Free {
            left.push(item.clone());
            continue;
        }
        match groups.iter_mut().find(|(folder, _)| free_in(item, folder)) {
            Some((_, group)) => group.push(item),
            None => groups.push((item.folder.clone(), vec![item])),
        }
    }
    for (folder, group) in groups {
        let sources: Vec<PathBuf> = group.iter().map(|item| item.source.clone()).collect();
        let renamed = fast_move::rename(&sources, &folder, progress);
        fast.extend(renamed.put_back);
        if renamed.cancelled {
            let undo = (!fast.is_empty()).then_some(Undo::PutBack(fast));
            remove_emptied(&op.emptied);
            return (Ok(OpOutcome::Cancelled), undo);
        }
        let rest: std::collections::HashSet<String> = renamed
            .rest
            .iter()
            .map(|p| arke_core::path::key(p))
            .collect();
        left.extend(
            group
                .into_iter()
                .filter(|item| rest.contains(&arke_core::path::key(&item.source)))
                .cloned(),
        );
    }
    let (result, undo) = if left.is_empty() {
        (Ok(OpOutcome::Done), EngineUndo::Recorded(None))
    } else {
        engine_settled(&op.with_items(left), owner, progress, false)
    };
    remove_emptied(&op.emptied);
    (result, with_fast(undo, fast))
}

/// Closes Arke's own folder watches inside what a settled operation takes away until the guard
/// drops: its items, and the folders a merging move empties and removes. A directory handle open
/// anywhere inside a folder, even one that shares delete, makes Windows refuse to move, rename or
/// delete the folder ("in use", #1131). See `arke_core::watches`.
fn hold_watches(op: &SettledOp) -> arke_core::watches::Hold<'static> {
    let emptied = op.emptied.iter().map(PathBuf::as_path);
    arke_core::watches::hold(op.op.leaving().into_iter().chain(emptied))
}

/// Removes each of `folders` (deepest first) that a move left empty, and tells the shell which
/// went. One that still holds anything (an item skipped or refused) stays as it is: only an empty
/// folder can be removed.
fn remove_emptied(folders: &[PathBuf]) {
    let mut removed = Vec::new();
    for folder in folders {
        match std::fs::remove_dir(arke_core::path::verbatim(folder)) {
            Ok(()) => removed.push(shell_notify::Change::Removed {
                path: folder.clone(),
                is_dir: true,
            }),
            Err(error) => log::debug!("{} stays: {error}", folder.display()),
        }
    }
    shell_notify::tell(&removed);
}

/// `result` with the items kept back as too big for the Recycle Bin added to its failures. A
/// cancel, or a failure of the whole operation, stays what is reported; those items are still
/// where they were.
pub(super) fn with_too_big(
    result: Result<OpOutcome, PlatformError>,
    too_big: Vec<PathBuf>,
) -> Result<OpOutcome, PlatformError> {
    use arke_core::failure::FailReason;
    let big = too_big
        .into_iter()
        .map(|path| ItemFailure::new(path, FailReason::TooBigForBin, String::new()))
        .collect();
    with_failures(result, big)
}

/// `result` with `failed` added to its failures. A cancel, or a failure of the whole operation,
/// stays what is reported.
pub(super) fn with_failures(
    result: Result<OpOutcome, PlatformError>,
    failed: Vec<ItemFailure>,
) -> Result<OpOutcome, PlatformError> {
    if failed.is_empty() {
        return result;
    }
    match result {
        Ok(OpOutcome::Done) => Err(PlatformError::Items { failed }),
        Err(PlatformError::Items { failed: mut all }) => {
            all.extend(failed);
            Err(PlatformError::Items { failed: all })
        }
        other => other,
    }
}

/// Runs `op` as administrator (#586), after it failed for lack of permission. The system asks for
/// that permission (UAC) once, before anything runs, and the copy engine then runs in an elevated
/// server (`engine::Elevated`); a "no" comes back as a cancel. The engine shows no window of its
/// own (`FOF_NO_UI`): progress goes to `progress`, and setting `progress.cancel` stops it before
/// the next item, as for any operation Arke tracks. Arke has settled every name conflict
/// ([`SettledOp`]); a name taken after that stops the operation instead of being replaced
/// ([`guard`](super::guard)). Items that don't fit the Recycle Bin are asked about first, before
/// the system asks for permission, as in [`perform_tracked`]. Nothing is recorded to undo: putting the items back would
/// need the same permission.
///
/// The engine runs on a thread of its own, a single-threaded apartment ([`run_on_sta`]); this
/// waits for it. Background thread.
pub fn perform_elevated(
    op: &SettledOp,
    owner: Option<WindowRef>,
    progress: &Arc<crate::types::OpProgress>,
) -> Result<OpOutcome, PlatformError> {
    summarized(&op.op, progress, || (elevated(op, owner, progress), ())).0
}

/// [`perform_elevated`], without the summary.
fn elevated(
    op: &SettledOp,
    owner: Option<WindowRef>,
    progress: &Arc<crate::types::OpProgress>,
) -> Result<OpOutcome, PlatformError> {
    let mut too_big = Vec::new();
    let mut unsure = false;
    let going;
    let op = match &op.op {
        FileOp::Delete {
            paths,
            recycle: true,
        } => {
            let Some(sorted) = fast_recycle::Limits::default().sort(paths, progress) else {
                return Ok(OpOutcome::Cancelled);
            };
            let Some(kept) = ask_over(paths.len(), sorted.over, progress) else {
                return Ok(OpOutcome::Cancelled);
            };
            too_big = kept;
            unsure = !sorted.windows.is_empty();
            // The elevated engine runs once for all of them.
            let mut rest = sorted.windows;
            rest.extend(sorted.fits.into_iter().map(|item| item.path));
            if rest.is_empty() {
                return with_too_big(Ok(OpOutcome::Done), too_big);
            }
            going = SettledOp::plain(FileOp::Delete {
                paths: rest,
                recycle: true,
            });
            &going
        }
        _ => op,
    };
    let _watches = hold_watches(op);
    let is_transfer = matches!(op.op, FileOp::Copy { .. } | FileOp::Move { .. });
    if is_transfer && op.items.is_empty() {
        // Every item was skipped when its name was settled: nothing to ask permission for.
        remove_emptied(&op.emptied);
        return Ok(OpOutcome::Done);
    }
    let progress = Arc::clone(progress);
    let result = run_on_sta(move || -> Result<OpOutcome, PlatformError> {
        // Held across every part, so the elevated server (and its proxies) outlive them all.
        let _com = Com::init()?;
        // The system asks here, once, before anything runs. Declared after `_com`: dropped first.
        // SAFETY: COM is initialized on this thread until `_com` drops.
        let _elevated = match unsafe { Elevated::begin(owner) } {
            Ok(elevated) => elevated,
            // The user said no, or the prompt went away without an answer (ended, timed out):
            // nothing ran, as with Cancel, and the card asks again.
            Err(e) => {
                if e.code() != ERROR_CANCELLED.to_hresult() {
                    log::warn!("elevation: the prompt ended without an answer: {e}");
                }
                progress
                    .refused
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return Ok(OpOutcome::Cancelled);
            }
        };
        progress
            .approved
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if is_transfer {
            let (result, _) = engine_settled(op, owner, &progress, true);
            remove_emptied(&op.emptied);
            result
        } else {
            // This thread ends with the operation, and the setting with it.
            WINDOWS_ASKS.set(unsure);
            perform_recorded(&op.op, owner, false, Some(progress), Some(op), true).0
        }
    })
    .unwrap_or_else(|e| Err(e.into()));
    with_too_big(result, too_big)
}

/// How to undo moving `from` to `now`.
pub(super) fn put_back(from: &Path, now: &Path) -> Option<PutBack> {
    Some(PutBack {
        now: now.to_string_lossy().into_owned(),
        parent: from.parent()?.to_path_buf(),
        name: from.file_name()?.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use arke_core::failure::FailReason;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};

    use super::*;
    use crate::types::OpProgress;
    use crate::windows::fast_copy::REFUSED;

    type Ran = (Result<OpOutcome, PlatformError>, Option<Undo>);

    /// `src` and `dst` in a temp folder of their own, deleted with it, and that folder's path: by
    /// its 8.3 name where it has one (as %TEMP% itself can be), while the engine reports what it
    /// made by long names.
    struct Place(
        #[expect(dead_code, reason = "held for its Drop, which deletes the folder")]
        tempfile::TempDir,
        PathBuf,
    );

    impl Place {
        fn new() -> Self {
            let dir = tempfile::Builder::new()
                .prefix("arke-test-refused-")
                .tempdir()
                .unwrap();
            fs::create_dir(dir.path().join("src")).unwrap();
            fs::create_dir(dir.path().join("dst")).unwrap();
            let path = crate::windows::long_path::short_form(dir.path())
                .unwrap_or_else(|| dir.path().to_path_buf());
            Self(dir, path)
        }

        fn src(&self, rel: &str) -> PathBuf {
            self.1.join("src").join(rel)
        }

        fn dst(&self, rel: &str) -> PathBuf {
            self.1.join("dst").join(rel)
        }

        fn file(&self, rel: &str) -> PathBuf {
            let path = self.src(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, rel).unwrap();
            path
        }

        /// Copies `sources` to `dst` as [`copy_tracked`] does, on whatever disk %TEMP% is on.
        fn copy(&self, sources: Vec<PathBuf>, engine: &mut Engine<'_>) -> Ran {
            let dest = self.1.join("dst");
            let progress = OpProgress::default();
            let fast = fast_copy::copy_with(&sources, &dest, &progress, false, true);
            let op = SettledOp::unchecked(FileOp::Copy {
                sources,
                dest: dest.clone(),
            });
            let free: Vec<&Placed> = op.items.iter().collect();
            finish_copy(&op, &dest, fast, &free, Vec::new(), engine)
        }
    }

    /// The Windows engine, which the test refusal doesn't reach.
    fn windows(part: &SettledOp) -> (Result<OpOutcome, PlatformError>, EngineUndo) {
        engine_settled(part, None, &Arc::new(OpProgress::default()), false)
    }

    /// #993: what Arke alone is refused goes through Windows, only that, and the copy ends as if
    /// nothing had happened: complete, dated, and undone by its top-level copies in order.
    #[test]
    fn what_arke_is_refused_windows_copies() {
        let at = Place::new();
        let inner = format!(r"tree\sub\{REFUSED}.txt");
        let folder = format!(r"tree\{REFUSED}-folder\deep\b.txt");
        let sources = vec![
            at.file("a.txt"),
            at.file(&format!("{REFUSED}.txt")),
            at.src("tree"),
            at.file("z.txt"),
        ];
        at.file(&inner);
        at.file(&folder);
        at.file(r"tree\sub\plain.txt");
        // Long ago, so a folder that keeps the time it got its last item shows.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(416_666);
        for rel in [r"tree\sub", "tree"] {
            use std::os::windows::fs::OpenOptionsExt as _;
            fs::OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES.0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(at.src(rel))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let mut asked = Vec::new();
        let (result, undo) = at.copy(sources, &mut |part| {
            asked.extend(part.items.iter().map(|item| item.source.clone()));
            windows(part)
        });
        assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
        asked.sort();
        let mut refused = vec![
            at.src(&format!("{REFUSED}.txt")),
            at.src(&inner),
            at.src(&format!(r"tree\{REFUSED}-folder")),
        ];
        refused.sort();
        assert_eq!(asked, refused, "only what was refused, each once");
        for rel in [&inner, &folder, r"tree\sub\plain.txt", "a.txt", "z.txt"] {
            assert_eq!(fs::read_to_string(at.dst(rel)).unwrap(), *rel);
        }
        for rel in ["tree", r"tree\sub"] {
            let now = fs::metadata(at.dst(rel)).unwrap().modified().unwrap();
            assert_eq!(now, old, "{rel} keeps its time");
        }
        assert_eq!(
            undo,
            Some(Undo::Remove(vec![
                at.dst("a.txt"),
                at.dst(&format!("{REFUSED}.txt")),
                at.dst("tree"),
                at.dst("z.txt"),
            ]))
        );
    }

    /// Where Windows is refused too, every item is reported once and the engine asked once, not
    /// for each of them.
    #[test]
    fn a_real_refusal_is_reported_once() {
        let at = Place::new();
        let sources: Vec<PathBuf> = (0..TRY_FIRST + 9)
            .map(|n| at.file(&format!("{REFUSED}{n:02}.txt")))
            .chain([at.file("fine.txt")])
            .collect();
        let mut asked = Vec::new();
        let (result, undo) = at.copy(sources, &mut |part| {
            asked.push(part.items.len());
            let failed = part
                .items
                .iter()
                .map(|item| {
                    ItemFailure::new(item.source.clone(), FailReason::AccessDenied, String::new())
                })
                .collect();
            (
                Err(PlatformError::Items { failed }),
                EngineUndo::Recorded(None),
            )
        });
        assert_eq!(asked, [TRY_FIRST]);
        let Err(PlatformError::Items { failed }) = result else {
            panic!("{result:?}");
        };
        let paths: std::collections::HashSet<&PathBuf> = failed.iter().map(|f| &f.path).collect();
        assert_eq!((failed.len(), paths.len()), (TRY_FIRST + 9, TRY_FIRST + 9));
        assert!(failed.iter().all(|f| f.reason == FailReason::AccessDenied));
        assert_eq!(undo, Some(Undo::Remove(vec![at.dst("fine.txt")])));
    }

    /// A cancel while Windows tries what was refused ends the copy; what is there can be undone.
    /// A file someone else put there meanwhile is neither replaced nor taken for a copy.
    #[test]
    fn a_retry_can_be_cancelled_and_never_takes_a_name() {
        let at = Place::new();
        let refused = format!("{REFUSED}.txt");
        let sources = vec![at.file("a.txt"), at.file(&refused)];
        let mut asked = 0;
        let (result, undo) = at.copy(sources.clone(), &mut |_| {
            asked += 1;
            (Ok(OpOutcome::Cancelled), EngineUndo::Recorded(None))
        });
        assert!(matches!(result, Ok(OpOutcome::Cancelled)));
        assert_eq!(asked, 1);
        assert_eq!(undo, Some(Undo::Remove(vec![at.dst("a.txt")])));

        fs::remove_file(at.dst("a.txt")).unwrap();
        let (result, undo) = at.copy(sources, &mut |part| {
            fs::write(at.dst(&refused), "theirs").unwrap();
            windows(part)
        });
        assert!(
            matches!(&result, Err(PlatformError::Items { failed })
                if !failed.is_empty() && failed.iter().all(|f| f.reason == FailReason::NameTaken)),
            "{result:?}"
        );
        assert_eq!(fs::read_to_string(at.dst(&refused)).unwrap(), "theirs");
        assert_eq!(undo, Some(Undo::Remove(vec![at.dst("a.txt")])));
    }

    /// A finished delete leaves one summary line on its progress for the app to log, naming the
    /// path that ran it.
    #[test]
    fn a_finished_operation_leaves_its_summary_on_the_progress() {
        let at = Place::new();
        let file = at.file("a.txt");
        let progress = Arc::new(OpProgress::default());
        let op = FileOp::Delete {
            paths: vec![file.clone()],
            recycle: false,
        };
        let (result, _) = perform_tracked(&op, None, &progress);
        assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
        assert!(!file.exists());
        let line = progress.log.take_line().unwrap();
        assert!(line.starts_with("summary: 1 item"), "{line}");
        assert!(line.contains(" via purge"), "{line}");
        assert_eq!(progress.log.take_line(), None, "given once");
    }

    /// When the engine didn't take the progress sink, an operation it shared with Arke's own
    /// fast path is not offered for undo, not even the fast part; recorded parts still merge.
    #[test]
    fn unrecorded_engine_part_makes_the_operation_not_undoable() {
        let item = |name: &str| PutBack {
            now: format!(r"C:\dst\{name}"),
            parent: PathBuf::from(r"C:\src"),
            name: name.to_owned(),
        };
        assert_eq!(with_fast(EngineUndo::Unrecorded, vec![item("fast")]), None);
        assert_eq!(with_fast(EngineUndo::Unrecorded, Vec::new()), None);
        assert_eq!(EngineUndo::Unrecorded.recorded(), None);
        assert_eq!(
            with_fast(EngineUndo::Recorded(None), vec![item("fast")]),
            Some(Undo::PutBack(vec![item("fast")]))
        );
        assert_eq!(
            with_fast(
                EngineUndo::Recorded(Some(Undo::PutBack(vec![item("engine")]))),
                vec![item("fast")]
            ),
            Some(Undo::PutBack(vec![item("engine"), item("fast")]))
        );
    }
}

}

#[expect(
    clippy::ref_as_ptr,
    clippy::inline_always,
    reason = "code generated by #[implement]"
)]
mod recorder {
//! Progress sink for the copy engine. Records the actual result of each item so the
//! operation can be undone. Code generated by `#[implement]` trips two pedantic lints,
//! so they are allowed for this module.

use std::path::PathBuf;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::PropertiesSystem::{PDOPS_CANCELLED, PDOPS_RUNNING, PDOPSTATUS};
use windows::Win32::UI::Shell::{
    IFileOperationProgressSink, IFileOperationProgressSink_Impl, IOperationsProgressDialog,
    IOperationsProgressDialog_Impl, IShellItem, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING,
    SIGDN_FILESYSPATH, SPACTION,
};
use windows::core::{HRESULT, PCWSTR};

use super::WINDOWS_ASKS;

#[windows::core::implement(IFileOperationProgressSink)]
pub(super) struct Recorder {
    pub(super) done: std::cell::RefCell<Vec<Done>>,
    /// Set when Arke draws its own progress: progress goes here, cancel is read here.
    pub(super) progress: Option<std::sync::Arc<crate::types::OpProgress>>,
    /// Failed items (path when known, display name, reason), reported together when Windows
    /// shows no error UI.
    pub(super) failed: std::cell::RefCell<Vec<(Option<PathBuf>, String, HRESULT)>>,
    /// For a delete: only these items count as done (see [`super::TopItems`]).
    pub(super) top: Option<super::TopItems>,
    /// For a copy or move, an undo that puts items back, or an operation run as
    /// administrator, where the engine asks nothing and would replace whatever has the name
    /// an item gets: what may be written over. Before each item, the engine stops if its
    /// name is taken by anything else (see [`super::guard`]).
    pub(super) guard: Option<super::Guard>,
}

/// Stands in for Windows' progress window while Arke draws its own progress, for its Cancel: the
/// engine asks it for the operation's status all through an item, while the sink is only asked
/// between items, so a cancel waited for the whole of a big file (#1005). Pause holds the engine
/// in the same call. It draws nothing.
#[windows::core::implement(IOperationsProgressDialog)]
pub(super) struct CancelWindow(std::sync::Arc<crate::types::OpProgress>);

impl CancelWindow {
    /// For the operation `sink` (a [`Recorder`]) follows, when Arke draws its progress.
    ///
    /// # Safety
    /// `sink` must wrap a [`Recorder`] made in this process.
    pub(super) unsafe fn of(
        sink: &IFileOperationProgressSink,
    ) -> Option<IOperationsProgressDialog> {
        // SAFETY: guaranteed by the caller.
        let recorder = unsafe { windows::core::AsImpl::<Recorder>::as_impl(sink) };
        let progress = recorder.progress.as_ref()?;
        Some(Self(std::sync::Arc::clone(progress)).into())
    }

    /// The progress `sink` (a [`Recorder`]) reports to, when Arke draws its progress.
    ///
    /// # Safety
    /// `sink` must wrap a [`Recorder`] made in this process.
    pub(super) unsafe fn progress_of(
        sink: &IFileOperationProgressSink,
    ) -> Option<std::sync::Arc<crate::types::OpProgress>> {
        // SAFETY: guaranteed by the caller.
        let recorder = unsafe { windows::core::AsImpl::<Recorder>::as_impl(sink) };
        recorder.progress.clone()
    }
}

impl IOperationsProgressDialog_Impl for CancelWindow_Impl {
    fn StartProgressDialog(&self, _: HWND, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn StopProgressDialog(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetOperation(&self, _: SPACTION) -> windows::core::Result<()> {
        Ok(())
    }
    fn SetMode(&self, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(
        &self,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateLocations(
        &self,
        _: windows::core::Ref<IShellItem>,
        _: windows::core::Ref<IShellItem>,
        _: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn GetMilliseconds(&self, elapsed: *mut u64, remaining: *mut u64) -> windows::core::Result<()> {
        for out in [elapsed, remaining] {
            if !out.is_null() {
                // SAFETY: not null; the engine passes valid out pointers.
                unsafe { out.write(0) };
            }
        }
        Ok(())
    }
    fn GetOperationStatus(&self) -> windows::core::Result<PDOPSTATUS> {
        // Asked all through an item: paused, the engine waits here, between two of its reads or
        // writes, rather than only before the next item.
        self.0.wait_if_paused();
        let cancelled = self.0.cancel.load(std::sync::atomic::Ordering::Relaxed);
        Ok(if cancelled {
            PDOPS_CANCELLED
        } else {
            PDOPS_RUNNING
        })
    }
}

/// One completed item.
pub(super) enum Done {
    /// Moved, renamed or recycled from `from` to `now`.
    Relocated { from: PathBuf, now: String },
    /// Newly created (copied or new item).
    Created(PathBuf),
}

/// Display name of the item (`SIGDN_*`).
fn item_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    // SAFETY: item is a valid interface; the returned string is freed below.
    let p = unsafe { item.GetDisplayName(kind) }.ok()?;
    // SAFETY: GetDisplayName returned a NUL-terminated string; it is copied here.
    let name = unsafe { p.to_string() }.ok();
    // SAFETY: the shell allocated p with the COM allocator; it is not used after this.
    unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _)) };
    name
}

fn item_path(item: &IShellItem) -> Option<PathBuf> {
    item_name(item, SIGDN_FILESYSPATH).map(PathBuf::from)
}

impl Recorder {
    /// Called before each item. Paused, the engine waits here before the item starts. Returning
    /// an error after cancel makes Windows stop this item and all remaining ones.
    fn gate(&self) -> windows::core::Result<()> {
        use std::sync::atomic::Ordering;
        if let Some(p) = &self.progress {
            p.wait_if_paused();
        }
        match &self.progress {
            Some(p) if p.cancel.load(Ordering::Relaxed) => Err(windows::core::Error::from(
                windows::Win32::Foundation::ERROR_CANCELLED.to_hresult(),
            )),
            _ => Ok(()),
        }
    }

    /// [`Self::gate`], then, where the engine asks nothing, whether the item may be
    /// written at `folder` (the destination, or for a rename the item's own folder) under
    /// `name` (its own name when null). See [`super::guard`].
    fn gate_target(
        &self,
        item: Option<&IShellItem>,
        folder: Option<&IShellItem>,
        name: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.gate()?;
        let Some(guard) = &self.guard else {
            return Ok(());
        };
        let source = item.and_then(item_path);
        let folder = folder.and_then(item_path);
        // The engine passes null or an empty string when the item keeps its own name.
        let name = if name.is_null() {
            None
        } else {
            // SAFETY: the engine passes a NUL-terminated string that lives for this call.
            unsafe { name.to_string() }.ok()
        }
        .filter(|n| !n.is_empty());
        if guard.inside_made(source.as_deref(), folder.as_deref(), name.as_deref()) {
            return Ok(());
        }
        // Only the file the user chose to replace at this target, if any, matters.
        let seen = folder
            .as_deref()
            .and_then(|folder| super::Guard::target(source.as_deref(), folder, name.as_deref()))
            .and_then(|target| {
                // Taken as this target: found by its long name, it is the file here (#645).
                guard.replaced_at(&target).map(|seen| super::Seen {
                    path: target,
                    ..*seen
                })
            });
        super::guard(
            seen.as_slice(),
            source.as_deref(),
            folder.as_deref(),
            name.as_deref(),
        )
        .map(|free| guard.note_free(free))
        .map_err(|target| {
            let hr = super::NAME_TAKEN;
            let shown = target
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            self.failed.borrow_mut().push((Some(target), shown, hr));
            windows::core::Error::from(hr)
        })
    }

    /// Records a failed item. Missing items and cancellations don't count.
    fn check(&self, hr: HRESULT, item: Option<&IShellItem>) {
        if hr.is_ok() || super::is_gone(hr) || super::is_cancel(hr) {
            return;
        }
        let name = item
            .and_then(|i| item_name(i, windows::Win32::UI::Shell::SIGDN_NORMALDISPLAY))
            .unwrap_or_default();
        self.failed
            .borrow_mut()
            .push((item.and_then(item_path), name, hr));
    }

    fn tick(&self) {
        if let Some(p) = &self.progress {
            p.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Counts the item as done only when the engine finished it. A conflict the engine has
    /// deferred to its dialog (pending), or one the user skipped, is not done.
    pub(super) fn tick_for(&self, hr: HRESULT) {
        if super::finished(hr) {
            self.tick();
        }
    }

    fn relocated(&self, hr: HRESULT, item: Option<&IShellItem>, now: Option<&IShellItem>) {
        let (Some(item), Some(now)) = (item, now) else {
            return;
        };
        if hr.is_err() {
            return;
        }
        // File system path when there is one; for Recycle Bin items, the parsing name
        // used later to restore them.
        let now_name = item_path(now).map_or_else(
            || item_name(now, SIGDN_DESKTOPABSOLUTEPARSING),
            |p| Some(p.to_string_lossy().into_owned()),
        );
        if let (Some(from), Some(now)) = (item_path(item), now_name) {
            self.done.borrow_mut().push(Done::Relocated { from, now });
        }
    }

    /// Adds the file size after a copy or cross-volume move, for the speed readout.
    /// Same-volume moves are renames and don't count.
    fn add_bytes(
        &self,
        hr: HRESULT,
        item: Option<&IShellItem>,
        now: Option<&IShellItem>,
        is_move: bool,
    ) {
        if hr.is_err() {
            return;
        }
        let (Some(p), Some(path)) = (&self.progress, now.and_then(item_path)) else {
            return;
        };
        if is_move {
            let drive = |p: &std::path::Path| {
                p.components()
                    .next()
                    .map(|c| c.as_os_str().to_ascii_lowercase())
            };
            if item
                .and_then(item_path)
                .is_some_and(|from| drive(&from) == drive(&path))
            {
                return;
            }
        }
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
        {
            p.bytes
                .fetch_add(meta.len(), std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn created(&self, hr: HRESULT, now: Option<&IShellItem>) {
        if hr.is_err() {
            return;
        }
        if let Some(path) = now.and_then(item_path) {
            self.done.borrow_mut().push(Done::Created(path));
        }
    }
}

impl IFileOperationProgressSink_Impl for Recorder_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        name: &PCWSTR,
    ) -> windows::core::Result<()> {
        if self.guard.is_none() {
            return self.gate();
        }
        // The item's own folder, where the new name goes.
        let folder = item.as_ref().and_then(|item| {
            // SAFETY: item is a valid interface the engine passed for this call.
            unsafe { item.GetParent() }.ok()
        });
        self.gate_target(item.as_ref(), folder.as_ref(), name)
    }
    fn PostRenameItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        now: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        self.tick_for(hr);
        self.check(hr, item.as_ref());
        self.relocated(hr, item.as_ref(), now.as_ref());
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        folder: windows::core::Ref<IShellItem>,
        name: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.gate_target(item.as_ref(), folder.as_ref(), name)
    }
    fn PostMoveItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        _: windows::core::Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        now: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        self.tick_for(hr);
        self.check(hr, item.as_ref());
        self.add_bytes(hr, item.as_ref(), now.as_ref(), true);
        self.relocated(hr, item.as_ref(), now.as_ref());
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        folder: windows::core::Ref<IShellItem>,
        name: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.gate_target(item.as_ref(), folder.as_ref(), name)
    }
    fn PostCopyItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        _: windows::core::Ref<IShellItem>,
        _: &PCWSTR,
        hr: HRESULT,
        now: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        self.tick_for(hr);
        self.check(hr, item.as_ref());
        self.add_bytes(hr, item.as_ref(), now.as_ref(), false);
        self.created(hr, now.as_ref());
        Ok(())
    }
    fn PreDeleteItem(
        &self,
        _: u32,
        _: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        self.gate()
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        item: windows::core::Ref<IShellItem>,
        hr: HRESULT,
        now: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        match &self.top {
            Some(top) => {
                if super::finished(hr)
                    && item
                        .as_ref()
                        .and_then(item_path)
                        .is_some_and(|p| top.first_finish(&p))
                {
                    self.tick();
                    // Windows asked whether to, and the user agreed.
                    if WINDOWS_ASKS.get()
                        && now.is_none()
                        && let Some(progress) = &self.progress
                    {
                        progress
                            .deleted_for_good
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            None => self.tick(),
        }
        self.check(hr, item.as_ref());
        // When recycling, `now` is the item in the Recycle Bin; for permanent deletes it
        // is null and nothing is recorded.
        self.relocated(hr, item.as_ref(), now.as_ref());
        Ok(())
    }
    fn PreNewItem(
        &self,
        _: u32,
        folder: windows::core::Ref<IShellItem>,
        name: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.gate_target(None, folder.as_ref(), name)
    }
    fn PostNewItem(
        &self,
        _: u32,
        folder: windows::core::Ref<IShellItem>,
        name: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        hr: HRESULT,
        now: windows::core::Ref<IShellItem>,
    ) -> windows::core::Result<()> {
        self.tick_for(hr);
        self.created(hr, now.as_ref());
        if hr.is_err() && !super::is_cancel(hr) {
            // A folder or file that couldn't be made (no permission there, #586) is reported
            // like any failed item, by the path it was to have.
            // SAFETY: the engine passes a NUL-terminated string that lives for this call.
            let name = unsafe { name.to_string() }.unwrap_or_default();
            let path = folder.as_ref().and_then(item_path).map(|f| f.join(&name));
            self.failed.borrow_mut().push((path, name, hr));
        }
        Ok(())
    }
    fn UpdateProgress(&self, total: u32, so_far: u32) -> windows::core::Result<()> {
        if let Some(p) = &self.progress {
            // Windows' own units, shown as a count while nothing is done.
            p.set_work(crate::types::Work {
                done: u64::from(so_far),
                total: u64::from(total),
                in_bytes: false,
            });
            // The engine reports on the thread doing the work: paused, it waits here, in the
            // middle of an item too.
            p.wait_if_paused();
        }
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

}

mod recycle {
//! Deleting to the Recycle Bin with Arke's progress.
//!
//! The items are told apart before any of them moves ([`Limits::sort`]), and each part goes its
//! own way, in this order, so that whoever says no still has everything (#1132):
//!
//! 1. What doesn't fit its drive's bin is asked about ([`BinQuestion`]). A no ends the delete with
//!    nothing touched; otherwise what fits goes on, and whoever asked deletes the rest for good if
//!    that was the answer.
//! 2. What can't be weighed (a sync client's folder not filled in yet, a bin whose limit can't be
//!    read) is Windows', with everything else on its drive: Windows asks if it must. A no there
//!    ends the delete too.
//! 3. The rest fits. The fast Recycle Bin moves what it can (`windows/fast_recycle.rs`), and the
//!    copy engine, with nothing left to ask, what it can't.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::engine::{EngineUndo, perform_recorded};
use super::perform::{and_then, put_back, with_fast, with_too_big};
use super::{HIDE_PROGRESS, WINDOWS_ASKS};
use crate::error::PlatformError;
use crate::types::{BinAnswer, BinQuestion, FileOp, OpOutcome, OpProgress, Undo, WindowRef};
use crate::windows::fast_recycle::{Batch, Fit, Item, Limits, Outcome, Sorted};

/// How a delete ended, and what undoes what it did.
type Ended = (Result<OpOutcome, PlatformError>, Option<Undo>);

/// Recycles items through the copy engine; `true` where Windows may have to ask about them.
type Engine<'a> =
    dyn FnMut(&[PathBuf], bool) -> (Result<OpOutcome, PlatformError>, EngineUndo) + 'a;

/// Recycles `paths`, with progress reported to `progress`. Background thread.
pub(super) fn recycle_tracked(
    paths: &[PathBuf],
    owner: Option<WindowRef>,
    progress: &Arc<OpProgress>,
) -> Ended {
    let mut engine = |paths: &[PathBuf], windows_asks: bool| {
        let op = FileOp::Delete {
            paths: paths.to_vec(),
            recycle: true,
        };
        HIDE_PROGRESS.set(true);
        WINDOWS_ASKS.set(windows_asks);
        let ran = perform_recorded(&op, owner, false, Some(Arc::clone(progress)), None, false);
        WINDOWS_ASKS.set(false);
        HIDE_PROGRESS.set(false);
        ran
    };
    let batch = Batch::tracked(progress);
    recycle(paths, &mut Limits::default(), batch, progress, &mut engine)
}

/// [`recycle_tracked`], with the bins' `limits`, the fast Recycle Bin's `batch` (`None` with it
/// off) and the copy `engine` given.
fn recycle(
    paths: &[PathBuf],
    limits: &mut Limits,
    batch: Option<Batch>,
    progress: &OpProgress,
    engine: &mut Engine<'_>,
) -> Ended {
    if let [one] = paths {
        return recycle_one(one, limits, batch, progress, engine);
    }
    let started = Instant::now();
    let Some(mut sorted) = limits.sort(paths, progress) else {
        return (Ok(OpOutcome::Cancelled), None);
    };
    if !sorted.over.is_empty() || !sorted.windows.is_empty() {
        log::info!(
            "recycle: {} items weighed in {:?}: {} don't fit, {} are Windows' to ask about",
            paths.len(),
            started.elapsed(),
            sorted.over.len(),
            sorted.windows.len()
        );
    }
    let over = std::mem::take(&mut sorted.over);
    let Some(kept) = ask_over(paths.len(), over, progress) else {
        return (Ok(OpOutcome::Cancelled), None);
    };
    // Only from here on, not while the user thinks about it.
    let fits = sorted.fits.iter().map(|item| item.path.as_path());
    let going = sorted.windows.iter().map(PathBuf::as_path).chain(fits);
    let _watches = arke_core::watches::hold(going);
    let (result, undo) = recycle_sorted(sorted, batch, progress, engine);
    (with_too_big(result, kept), undo)
}

/// Recycles one item. It needs no sorting: whether it fits is known before it moves anyway.
fn recycle_one(
    path: &Path,
    limits: &mut Limits,
    mut batch: Option<Batch>,
    progress: &OpProgress,
    engine: &mut Engine<'_>,
) -> Ended {
    let stop = || progress.cancel.load(Ordering::Relaxed);
    progress.wait_if_paused();
    if stop() {
        return (Ok(OpOutcome::Cancelled), None);
    }
    let watches = arke_core::watches::hold([path]);
    let began = Instant::now();
    let outcome = batch.as_mut().map(|batch| batch.recycle(path, None));
    if let Some(batch) = batch {
        batch.finish();
    }
    let fit = match outcome {
        Some(Outcome::Recycled(now)) => {
            note_fast(progress, began);
            progress.log.ran("fast recycle");
            let back = put_back(path, &now).map(|item| Undo::PutBack(vec![item]));
            return (Ok(OpOutcome::Done), back);
        }
        Some(Outcome::TooBig) => Fit::TooBig,
        Some(Outcome::Engine { size }) => limits.take(path, size, &stop),
        None => limits.take(path, None, &stop),
    };
    // Cancelled while it was weighed, or while the bin was counted (#1163).
    if stop() {
        return (Ok(OpOutcome::Cancelled), None);
    }
    if fit == Fit::TooBig {
        drop(watches);
        return match ask_over(1, vec![path.to_path_buf()], progress) {
            Some(kept) => (with_too_big(Ok(OpOutcome::Done), kept), None),
            None => (Ok(OpOutcome::Cancelled), None),
        };
    }
    let (result, undo) = engine(&[path.to_path_buf()], fit == Fit::Unsure);
    (result, undo.recorded())
}

/// Recycles what [`Limits::sort`] left to recycle: Windows' share first, then what fits. The items
/// that don't fit aren't touched.
fn recycle_sorted(
    sorted: Sorted,
    mut batch: Option<Batch>,
    progress: &OpProgress,
    engine: &mut Engine<'_>,
) -> Ended {
    let Sorted { windows, fits, .. } = sorted;
    let mut first = Ok(OpOutcome::Done);
    let mut undo = EngineUndo::Recorded(None);
    if !windows.is_empty() {
        let (result, undone) = engine(&windows, true);
        if said_no(&windows, &result) {
            log::info!("recycle: Windows' share wasn't all deleted; nothing else is");
            return (result, undone.recorded());
        }
        first = result;
        undo = undone;
    }
    let stop = || progress.cancel.load(Ordering::Relaxed);
    let mut fast = Vec::new();
    let mut too_big = Vec::new();
    let mut left = Vec::new();
    let mut cancelled = false;
    for Item { path, bytes, read } in fits {
        // Like the engine: stop before the next item; what is in the bin stays there, and undo
        // puts it back. Paused, it waits here.
        progress.wait_if_paused();
        if stop() {
            cancelled = true;
            break;
        }
        let began = Instant::now();
        let outcome = batch
            .as_mut()
            .map(|batch| batch.recycle(&path, read.as_ref()));
        match outcome {
            Some(Outcome::Recycled(now)) => {
                note_fast(progress, began);
                fast.extend(put_back(&path, &now));
                continue;
            }
            // The bin's settings changed since: reported, so Arke asks after all.
            Some(Outcome::TooBig) => {
                too_big.push(path);
                continue;
            }
            Some(Outcome::Engine { .. }) => {
                if let Some(batch) = &mut batch {
                    batch.left_to_engine(&path, bytes);
                }
            }
            None => {}
        }
        // Cancelled while the fast path waited for the bin to be counted (#1163): this item stays
        // where it is too.
        if stop() {
            cancelled = true;
            break;
        }
        left.push(path);
    }
    if let Some(batch) = batch {
        batch.finish();
    }
    if !fast.is_empty() {
        progress.log.ran("fast recycle");
    }
    let rest = if cancelled {
        Ok(OpOutcome::Cancelled)
    } else if left.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        let (result, undone) = engine(&left, false);
        undo = undo.and(undone);
        result
    };
    (
        and_then(first, with_too_big(rest, too_big)),
        with_fast(undo, fast),
    )
}

/// Counts an item the fast Recycle Bin took, begun at `began`. Not logged: the summary reads the
/// spread when the delete ends.
fn note_fast(progress: &OpProgress, began: Instant) {
    progress.log.files.record(began.elapsed());
    progress.done.fetch_add(1, Ordering::Relaxed);
}

/// Asks about the items of a delete of `total` that don't fit the bin, if there are any. `None`
/// when nothing is to be deleted; else the items left to report: none once the user was asked, all
/// of them when there is nobody to ask ([`OpProgress::ask_bin`]).
pub(super) fn ask_over(
    total: usize,
    over: Vec<PathBuf>,
    progress: &OpProgress,
) -> Option<Vec<PathBuf>> {
    if over.is_empty() {
        return Some(over);
    }
    let ask = progress.ask_bin.lock().clone();
    let Some(ask) = ask else {
        return Some(over);
    };
    match ask(BinQuestion { total, over }) {
        BinAnswer::All | BinAnswer::Fitting => Some(Vec::new()),
        BinAnswer::Cancel => None,
    }
}

/// Whether the user turned down Windows' question about `items`, or stopped it otherwise, going by
/// how the engine ended (`result`). When some items failed, the engine's "aborted" isn't in the
/// result any more: then an item that is still there without a failure of its own was turned down.
fn said_no(items: &[PathBuf], result: &Result<OpOutcome, PlatformError>) -> bool {
    match result {
        Ok(OpOutcome::Done) => false,
        Err(PlatformError::Items { failed }) => {
            use arke_core::path::{is_within, unverbatim, verbatim};
            let explained = |item: &Path| {
                failed
                    .iter()
                    .any(|failure| is_within(&unverbatim(&failure.path), item))
            };
            items
                .iter()
                .any(|item| !explained(item) && std::fs::symlink_metadata(verbatim(item)).is_ok())
        }
        Ok(OpOutcome::Cancelled) | Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use arke_core::failure::FailReason;

    use super::*;
    use crate::types::{ItemFailure, PutBack};

    /// A temp folder of `count` files of 100 bytes, deleted with the guard.
    fn files(count: usize) -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = crate::windows::long_tempdir("arke-test-recycle-");
        let paths = (0..count)
            .map(|i| {
                let path = dir.path().join(format!("f{i:02}.bin"));
                fs::write(&path, [0u8; 100]).unwrap();
                path
            })
            .collect();
        (dir, paths)
    }

    /// What the engine was asked to recycle, in order, with whether Windows could ask.
    type Calls = RefCell<Vec<(Vec<PathBuf>, bool)>>;

    /// An engine that notes what it is given and ends every time as `ends` says, moving nothing.
    fn noting<'a>(
        calls: &'a Calls,
        ends: impl Fn() -> Result<OpOutcome, PlatformError> + 'a,
    ) -> impl FnMut(&[PathBuf], bool) -> (Result<OpOutcome, PlatformError>, EngineUndo) + 'a {
        move |paths, asks| {
            calls.borrow_mut().push((paths.to_vec(), asks));
            (ends(), EngineUndo::Recorded(None))
        }
    }

    /// Progress whose question gets `answer`, and the questions it got.
    fn answering(answer: BinAnswer) -> (OpProgress, Arc<parking_lot::Mutex<Vec<BinQuestion>>>) {
        let progress = OpProgress::default();
        let asked = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let questions = Arc::clone(&asked);
        *progress.ask_bin.lock() = Some(Arc::new(move |question: BinQuestion| {
            questions.lock().push(question);
            answer
        }));
        (progress, asked)
    }

    /// #1132: 11 of 20 files don't fit. The question comes before anything moves, and after a no
    /// nothing has.
    #[test]
    fn a_no_leaves_every_item() {
        let (dir, paths) = files(20);
        let calls = Calls::default();
        let (progress, asked) = answering(BinAnswer::Cancel);
        let (result, undo) = recycle(
            &paths,
            &mut Limits::fixed(dir.path(), Some(950)),
            None,
            &progress,
            &mut noting(&calls, || Ok(OpOutcome::Done)),
        );
        assert!(matches!(result, Ok(OpOutcome::Cancelled)), "{result:?}");
        assert_eq!(undo, None);
        assert!(calls.borrow().is_empty(), "nothing went to the engine");
        assert!(paths.iter().all(|path| path.exists()));
        let question = BinQuestion {
            total: 20,
            over: paths[9..].to_vec(),
        };
        assert_eq!(question.fitting(), 9);
        assert_eq!(*asked.lock(), [question], "asked once, about all of them");
    }

    /// Any other answer recycles the nine that fit, all of them in one go with nothing for Windows
    /// to ask, and leaves the rest to whoever asked.
    #[test]
    fn a_yes_recycles_only_what_fits() {
        let (dir, paths) = files(20);
        for answer in [BinAnswer::All, BinAnswer::Fitting] {
            let calls = Calls::default();
            let (progress, asked) = answering(answer);
            let (result, _) = recycle(
                &paths,
                &mut Limits::fixed(dir.path(), Some(950)),
                None,
                &progress,
                &mut noting(&calls, || Ok(OpOutcome::Done)),
            );
            assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
            assert_eq!(calls.into_inner(), [(paths[..9].to_vec(), false)]);
            assert_eq!(asked.lock().len(), 1);
        }
    }

    /// With nobody to ask, what fits goes and the rest is reported; when everything fits, nobody
    /// is asked.
    #[test]
    fn without_anyone_to_ask_the_rest_is_reported() {
        let (dir, paths) = files(20);
        let calls = Calls::default();
        let (result, _) = recycle(
            &paths,
            &mut Limits::fixed(dir.path(), Some(950)),
            None,
            &OpProgress::default(),
            &mut noting(&calls, || Ok(OpOutcome::Done)),
        );
        let Err(PlatformError::Items { failed }) = result else {
            panic!("{result:?}");
        };
        assert!(failed.iter().all(|f| f.reason == FailReason::TooBigForBin));
        let reported: Vec<&PathBuf> = failed.iter().map(|f| &f.path).collect();
        assert_eq!(reported, paths[9..].iter().collect::<Vec<_>>());
        assert_eq!(calls.into_inner(), [(paths[..9].to_vec(), false)]);

        let calls = Calls::default();
        let (progress, asked) = answering(BinAnswer::Cancel);
        let (result, _) = recycle(
            &paths,
            &mut Limits::fixed(dir.path(), Some(2_000)),
            None,
            &progress,
            &mut noting(&calls, || Ok(OpOutcome::Done)),
        );
        assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
        assert!(asked.lock().is_empty(), "everything fits");
        assert_eq!(calls.into_inner(), [(paths, false)]);
    }

    /// One item bigger than its bin is asked about the same, and stays after a no.
    #[test]
    fn one_item_that_doesnt_fit_is_asked_about() {
        let (dir, paths) = files(1);
        let calls = Calls::default();
        for (answer, ends) in [
            (BinAnswer::Cancel, OpOutcome::Cancelled),
            (BinAnswer::All, OpOutcome::Done),
        ] {
            let (progress, asked) = answering(answer);
            let (result, undo) = recycle(
                &paths,
                &mut Limits::fixed(dir.path(), Some(99)),
                None,
                &progress,
                &mut noting(&calls, || Ok(OpOutcome::Done)),
            );
            assert!(
                result.is_ok_and(|outcome| outcome == ends),
                "after {answer:?}"
            );
            assert_eq!(undo, None);
            let question = BinQuestion {
                total: 1,
                over: paths.clone(),
            };
            assert_eq!(*asked.lock(), [question]);
        }
        assert!(calls.borrow().is_empty());
        assert!(paths[0].exists());
    }

    /// A bin whose limit can't be read: all of it goes to Windows, which may ask.
    #[test]
    fn what_cant_be_weighed_is_windows_to_ask_about() {
        let (dir, paths) = files(3);
        let calls = Calls::default();
        let (progress, asked) = answering(BinAnswer::Cancel);
        let (result, _) = recycle(
            &paths,
            &mut Limits::fixed(dir.path(), None),
            None,
            &progress,
            &mut noting(&calls, || Ok(OpOutcome::Done)),
        );
        assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
        assert_eq!(calls.into_inner(), [(paths, true)]);
        assert!(asked.lock().is_empty());
    }

    /// Windows' share goes first, and when the user turns it down nothing else goes: not when the
    /// engine says it was stopped, nor when it only reports another item's failure.
    #[test]
    fn a_no_to_windows_leaves_the_rest() {
        let (_dir, paths) = files(4);
        // As if the last two were on another drive, whose bin has room for them.
        let sorted = || Sorted {
            over: Vec::new(),
            windows: paths[..2].to_vec(),
            fits: paths[2..]
                .iter()
                .map(|path| Item {
                    path: path.clone(),
                    bytes: 100,
                    read: None,
                })
                .collect(),
        };
        let in_use = |paths: &[PathBuf]| {
            let failed = paths
                .iter()
                .map(|path| ItemFailure::new(path.clone(), FailReason::InUse, String::new()))
                .collect();
            Err(PlatformError::Items { failed })
        };
        let run = |ends: &dyn Fn() -> Result<OpOutcome, PlatformError>| {
            let calls = Calls::default();
            let progress = OpProgress::default();
            let (result, _) = recycle_sorted(sorted(), None, &progress, &mut noting(&calls, ends));
            (result, calls.into_inner())
        };
        let windows = (paths[..2].to_vec(), true);
        let rest = (paths[2..].to_vec(), false);

        let (result, calls) = run(&|| Ok(OpOutcome::Cancelled));
        assert!(matches!(result, Ok(OpOutcome::Cancelled)), "{result:?}");
        assert_eq!(calls, std::slice::from_ref(&windows));

        let (result, calls) = run(&|| in_use(&paths[..1]));
        assert!(
            matches!(&result, Err(PlatformError::Items { failed }) if failed.len() == 1),
            "{result:?}"
        );
        assert_eq!(
            calls,
            std::slice::from_ref(&windows),
            "the second was turned down"
        );

        // Each failed for a reason of its own: nobody said no.
        let (_, calls) = run(&|| in_use(&paths[..2]));
        assert_eq!(calls, [windows.clone(), rest.clone()]);

        let (result, calls) = run(&|| Ok(OpOutcome::Done));
        assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
        assert_eq!(calls, [windows, rest]);
    }

    /// What Windows' share and the rest did is undone together.
    #[test]
    fn both_parts_are_undone_together() {
        let (_dir, paths) = files(2);
        let sorted = Sorted {
            over: Vec::new(),
            windows: paths[..1].to_vec(),
            fits: vec![Item {
                path: paths[1].clone(),
                bytes: 100,
                read: None,
            }],
        };
        let back = |path: &Path| PutBack {
            now: format!("bin of {}", path.display()),
            parent: path.parent().unwrap().to_path_buf(),
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
        };
        let (result, undo) = recycle_sorted(
            sorted,
            None,
            &OpProgress::default(),
            &mut |given: &[PathBuf], _: bool| {
                let items = given.iter().map(|path| back(path)).collect();
                (
                    Ok(OpOutcome::Done),
                    EngineUndo::Recorded(Some(Undo::PutBack(items))),
                )
            },
        );
        assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
        assert_eq!(
            undo,
            Some(Undo::PutBack(paths.iter().map(|p| back(p)).collect()))
        );
    }

    /// Cancelled before or while the items are weighed: nothing is asked and nothing moves.
    #[test]
    fn a_cancel_while_weighing_moves_nothing() {
        let (dir, paths) = files(3);
        for count in [1, 3] {
            let calls = Calls::default();
            let (progress, asked) = answering(BinAnswer::All);
            progress.request_cancel();
            let (result, undo) = recycle(
                &paths[..count],
                &mut Limits::fixed(dir.path(), Some(50)),
                None,
                &progress,
                &mut noting(&calls, || Ok(OpOutcome::Done)),
            );
            assert!(matches!(result, Ok(OpOutcome::Cancelled)), "{result:?}");
            assert_eq!(undo, None);
            assert!(asked.lock().is_empty() && calls.borrow().is_empty());
        }
    }
}

}

mod recycle_bin {
//! Recycle Bin items: telling them apart, deleting them for good, and removing what is left of
//! them in the bin once they are put back.

use std::path::{Path, PathBuf};

use crate::error::PlatformError;
use crate::types::OpOutcome;
use crate::windows::{fast_recycle, purge};

/// Whether `path` is a top-level Recycle Bin item: `X:/$Recycle.Bin/<SID>/$R...` on NTFS, or
/// `X:/$Recycle.Bin/$R...` on exFAT and FAT drives, whose bin has no folder per user (#330).
/// Neither the bin folders themselves nor anything nested inside an item matches.
pub(crate) fn in_recycle_bin(path: &Path) -> bool {
    use std::path::Component;
    let mut parts = path.components();
    let in_bin = matches!(parts.next(), Some(Component::Prefix(_)))
        && matches!(parts.next(), Some(Component::RootDir))
        && parts
            .next()
            .is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("$Recycle.Bin"));
    if !in_bin {
        return false;
    }
    let rest: Vec<&str> = parts.filter_map(|c| c.as_os_str().to_str()).collect();
    let item = |name: &str| name.starts_with("$R") && name.len() > 2;
    match rest.as_slice() {
        [name] => item(name),
        [sid, name] => sid.starts_with("S-1-") && item(name),
        _ => false,
    }
}

/// Permanently deletes Recycle Bin items (Arke has already asked) with Arke's own walk, not
/// the copy engine: no Windows dialogs, progress and cancel through `progress`, per-item
/// failures reported while the rest continues (see [`purge::purge_bin`]). If any
/// item is outside the Recycle Bin, the whole batch is rejected and nothing is deleted.
/// Afterwards Explorer and the desktop's bin icon are told the bins changed.
pub fn purge_recycled(
    items: &[crate::types::RecycledItem],
    progress: &crate::types::OpProgress,
) -> Result<OpOutcome, PlatformError> {
    if let Some(stray) = items
        .iter()
        .find(|item| !in_recycle_bin(Path::new(&item.now)))
    {
        return Err(PlatformError::Missing {
            name: stray.now.clone(),
        });
    }
    let entries: Vec<purge::BinItem> = items
        .iter()
        .map(|item| purge::BinItem {
            data: PathBuf::from(&item.now),
            shown: item.from.join(&item.name),
        })
        .collect();
    let started = std::time::Instant::now();
    let result = purge::purge_bin(&entries, progress);
    super::perform::summarize(items.len(), started, progress, &result);
    let mut bins: Vec<&Path> = entries.iter().filter_map(|e| e.data.parent()).collect();
    bins.sort_unstable();
    bins.dedup();
    fast_recycle::notify_bins(&bins);
    result
}

/// After items leave the Recycle Bin, removes the matching `$I...` metadata files (paired
/// with `$R...`) so the bin doesn't keep empty entries. Touches only those `$I` files.
pub(super) fn forget_recycled<'a>(places: impl Iterator<Item = &'a str>) {
    for now in places {
        let now = Path::new(now);
        if !in_recycle_bin(now) {
            continue;
        }
        // `\\?\`: a name with a trailing period or space only exists that way, and must not
        // look gone when it is still there.
        let now = arke_core::path::verbatim(now);
        // Keep the metadata for items still in the bin (move or delete failed).
        if std::fs::symlink_metadata(&now).is_ok() {
            continue;
        }
        let Some(name) = now.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let info = now.with_file_name(format!("$I{}", &name[2..]));
        if info.is_file() {
            let _ = std::fs::remove_file(info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_items_directly_in_the_bin_count() {
        assert!(in_recycle_bin(Path::new(
            "C:/$Recycle.Bin/S-1-5-21-1/$RABC12.txt"
        )));
        assert!(in_recycle_bin(Path::new("d:/$RECYCLE.BIN/S-1-5-21-1/$R1")));
        // Contents of a recycled folder are not items themselves.
        assert!(!in_recycle_bin(Path::new(
            "C:/$Recycle.Bin/S-1-5-21-1/$RABC12/inner.txt"
        )));
        assert!(!in_recycle_bin(Path::new("C:/$Recycle.Bin/S-1-5-21-1")));
        assert!(!in_recycle_bin(Path::new("C:/$Recycle.Bin")));
        // $I files, a bare prefix, or same-named files elsewhere don't match.
        assert!(!in_recycle_bin(Path::new(
            "C:/$Recycle.Bin/S-1-5-21-1/$IABC12.txt"
        )));
        assert!(!in_recycle_bin(Path::new("C:/$Recycle.Bin/S-1-5-21-1/$R")));
        assert!(!in_recycle_bin(Path::new("C:/Users/me/$RABC12.txt")));
        assert!(!in_recycle_bin(Path::new("$Recycle.Bin/S-1/$RABC12.txt")));
        // #330: exFAT and FAT drives keep items right in the bin, with no folder per user.
        assert!(in_recycle_bin(Path::new(r"E:\$RECYCLE.BIN\$RU1O20G.txt")));
        assert!(!in_recycle_bin(Path::new(r"E:\$RECYCLE.BIN\$IU1O20G.txt")));
        assert!(!in_recycle_bin(Path::new(r"E:\$RECYCLE.BIN\desktop.ini")));
        assert!(!in_recycle_bin(Path::new(
            r"E:\$RECYCLE.BIN\$RABC\$RDEF.txt"
        )));
        assert!(!in_recycle_bin(Path::new(
            r"E:\$RECYCLE.BIN\$RABC\inner.txt"
        )));
    }
}

}

#[cfg(test)]
mod tests {
//! File operations run for real in temp folders: copies, moves, renames, deletes, the Recycle
//! Bin, undo, settled conflicts, paths past `MAX_PATH`, and what the progress sink counts and
//! refuses.

use super::*;
use arke_core::failure::FailReason;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use windows::Win32::UI::Shell::{FOF_ALLOWUNDO, FOF_NO_UI, IFileOperationProgressSink};

use super::recorder::Recorder;
use crate::types::{FileOp, Landing, OpOutcome, Placed, PutBack, Undo};
use crate::windows::purge;

/// #1005: a cancel stops the Windows engine in the middle of a big file, not after it, and leaves
/// the original whole and nothing at the destination. `ARKE_BIG_TO` is a folder on another drive
/// for the move (a move on one drive is a rename). By hand: writes up to 8 GB for a moment.
#[test]
#[ignore = "copies a file of 8 GB until it is cancelled; run by hand"]
#[expect(
    clippy::print_stderr,
    reason = "a by-hand measurement prints what it found"
)]
fn a_cancel_stops_in_the_middle_of_a_big_file() {
    const LEN: u64 = 8 << 30;
    let sb = Sandbox::new("bigcancel");
    let big = sb.0.join("big.bin");
    fs::File::create(&big).unwrap().set_len(LEN).unwrap();
    let other = std::env::var_os("ARKE_BIG_TO").map(|dir| {
        tempfile::Builder::new()
            .prefix("arke-fileop-test-bigcancel-")
            .tempdir_in(dir.to_string_lossy().replace('/', r"\"))
            .unwrap()
    });
    let here = sb.0.join("to");
    fs::create_dir(&here).unwrap();
    let mut runs = vec![(false, here)];
    if let Some(other) = &other {
        runs.push((false, other.path().to_path_buf()));
        runs.push((true, other.path().to_path_buf()));
    }
    for (moving, dest) in runs {
        let (sources, to) = (vec![big.clone()], dest.clone());
        let op = if moving {
            FileOp::Move { sources, dest: to }
        } else {
            FileOp::Copy { sources, dest: to }
        };
        let progress = Arc::new(crate::types::OpProgress::default());
        let (stop, target) = (Arc::clone(&progress), dest.join("big.bin"));
        let cancel = std::thread::spawn(move || {
            // Not before the file is being written.
            let start = std::time::Instant::now();
            while !target.exists() && start.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(200));
            stop.cancel.store(true, Ordering::Relaxed);
            std::time::Instant::now()
        });
        // Straight to the engine: the fast paths, which check as they go, don't take it.
        let settled = crate::types::SettledOp::unchecked(op);
        let (result, _) = super::perform::engine_settled(&settled, None, &progress, false);
        let ended = std::time::Instant::now();
        let after = ended.saturating_duration_since(cancel.join().unwrap());
        let left = fs::read_dir(&dest).unwrap().count();
        eprintln!(
            "moving {moving} to {dest:?}: {result:?} {after:?} after the cancel, {left} left"
        );
        assert!(matches!(result, Ok(OpOutcome::Cancelled)), "{result:?}");
        assert!(after < Duration::from_secs(1), "{after:?}");
        assert_eq!(left, 0, "no half file");
        assert_eq!(
            fs::metadata(&big).unwrap().len(),
            LEN,
            "the original is whole"
        );
    }
}

/// Temp folder under %TEMP%, deleted afterwards. Real file operations in tests happen only
/// here, never on user files.
struct Sandbox(
    PathBuf,
    #[expect(dead_code, reason = "held for its Drop, which deletes the folder")] tempfile::TempDir,
);

impl Sandbox {
    fn new(tag: &str) -> Self {
        let guard = crate::windows::long_tempdir(&format!("arke-fileop-test-{tag}-"));
        Self(guard.path().to_path_buf(), guard)
    }

    fn file(&self, rel: &str, body: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    fn names(&self, rel: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join(rel))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Sandbox {
    /// Permanently deletes the Recycle Bin entries this sandbox put there, found by
    /// their original location (a path component named like the sandbox). Runs on drop,
    /// so it also covers a test that failed halfway. Other bin items are never touched.
    fn purge_own_recycled(&self) {
        let Some(own) = self
            .0
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
        else {
            return;
        };
        let Ok(items) = crate::windows::recycle::list() else {
            return;
        };
        let mine: Vec<crate::types::RecycledItem> = items
            .into_iter()
            .filter(|item| {
                item.from
                    .components()
                    .any(|c| c.as_os_str().to_string_lossy().to_lowercase() == own)
            })
            .collect();
        if !mine.is_empty() {
            let _ = purge_recycled(&mine, &crate::types::OpProgress::default());
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.0.starts_with(crate::windows::long_temp_dir()) {
            self.purge_own_recycled();
            // Verbatim: tests leave names and lengths only `\\?\` paths reach.
            let _ = fs::remove_dir_all(arke_core::path::verbatim(&self.0));
        }
    }
}

fn run(op: &FileOp) {
    assert_eq!(
        perform(op, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done),
        "{op:?}"
    );
}

#[test]
fn copy_move_rename_new_folder_delete_in_temp_dir() {
    let sb = Sandbox::new("ops");
    let a = sb.file(r"src\a.txt", "aaa");
    let b = sb.file(r"src\report.docx", "bbb");
    fs::create_dir_all(sb.0.join("dst")).unwrap();

    run(&FileOp::Copy {
        sources: vec![a.clone(), b.clone()],
        dest: sb.0.join("dst"),
    });
    assert_eq!(sb.names("dst"), ["a.txt", "report.docx"]);
    assert_eq!(sb.names("src"), ["a.txt", "report.docx"]);

    // Copying into the same folder auto-renames instead of overwriting.
    run(&FileOp::Copy {
        sources: vec![a.clone()],
        dest: sb.0.join("src"),
    });
    assert_eq!(sb.names("src").len(), 3);
    assert_eq!(fs::read_to_string(&a).unwrap(), "aaa");

    fs::create_dir_all(sb.0.join("moved")).unwrap();
    run(&FileOp::Move {
        sources: vec![b.clone()],
        dest: sb.0.join("moved"),
    });
    assert!(!b.exists());
    assert_eq!(sb.names("moved"), ["report.docx"]);

    run(&FileOp::Rename {
        path: sb.0.join(r"dst\a.txt"),
        new_name: "renamed.txt".into(),
    });
    assert!(sb.0.join(r"dst\renamed.txt").exists());

    run(&FileOp::NewFolder {
        parent: sb.0.join("dst"),
        name: "New folder".into(),
    });
    assert!(sb.0.join(r"dst\New folder").is_dir());

    // Permanent delete, so the test doesn't fill the real Recycle Bin.
    run(&FileOp::Delete {
        paths: vec![sb.0.join(r"dst\renamed.txt"), sb.0.join(r"dst\New folder")],
        recycle: false,
    });
    assert_eq!(sb.names("dst"), ["report.docx"]);
}

/// Creates a junction (no admin rights needed).
fn junction(link: &Path, target: &Path) {
    let ok = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "failed to create junction");
}

/// Copying and deleting a folder that holds a junction never follows it: the copy engine puts an
/// empty plain folder in its place (the target's files are neither copied nor touched), and
/// deleting removes the link only.
#[test]
fn copy_and_delete_leave_junction_targets_alone() {
    let sb = Sandbox::new("junction");
    let kept = sb.file(r"outside\keep.txt", "keep");
    let outside = kept.parent().unwrap().to_path_buf();
    sb.file(r"tree\a.txt", "a");
    junction(&sb.0.join(r"tree\linked"), &outside);
    fs::create_dir_all(sb.0.join("dst")).unwrap();

    run(&FileOp::Copy {
        sources: vec![sb.0.join("tree")],
        dest: sb.0.join("dst"),
    });
    assert_eq!(sb.names("dst/tree"), ["a.txt", "linked"]);
    assert_eq!(
        sb.names("outside"),
        ["keep.txt"],
        "copy wrote into the target"
    );
    let copied = fs::symlink_metadata(sb.0.join(r"dst\tree\linked")).unwrap();
    assert!(copied.is_dir() && !copied.file_type().is_symlink());
    assert!(
        sb.names(r"dst\tree\linked").is_empty(),
        "the copy must not pull in the target's files"
    );

    run(&FileOp::Delete {
        paths: vec![sb.0.join("tree"), sb.0.join("dst")],
        recycle: false,
    });
    assert!(!sb.0.join("tree").exists() && !sb.0.join("dst").exists());
    assert_eq!(
        fs::read_to_string(&kept).unwrap(),
        "keep",
        "delete followed the link"
    );
}

fn run_undoable(op: &FileOp) -> Undo {
    let (result, undo) = perform_undoable(op, None, true);
    assert_eq!(
        result.map_err(|e| e.to_string()),
        Ok(OpOutcome::Done),
        "{op:?}"
    );
    undo.unwrap_or_else(|| panic!("{op:?} has no undo step"))
}

#[test]
fn undo_puts_moved_renamed_and_recycled_items_back() {
    let sb = Sandbox::new("undo");
    let a = sb.file(r"src\a.txt", "aaa");
    let b = sb.file(r"src\report.docx", "bbb");
    fs::create_dir_all(sb.0.join("dst")).unwrap();

    // Move, then undo: back in place.
    let moved = run_undoable(&FileOp::Move {
        sources: vec![a.clone(), b.clone()],
        dest: sb.0.join("dst"),
    });
    assert_eq!(sb.names("src"), Vec::<String>::new());
    assert_eq!(
        undo(&moved, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(sb.names("src"), ["a.txt", "report.docx"]);
    assert_eq!(sb.names("dst"), Vec::<String>::new());

    // Rename, then undo.
    let renamed = run_undoable(&FileOp::Rename {
        path: a.clone(),
        new_name: "renamed.txt".into(),
    });
    assert_eq!(
        undo(&renamed, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(sb.names("src"), ["a.txt", "report.docx"]);

    // Copy and new item: undo removes what was created, by its actual (possibly
    // auto-renamed) name.
    let copied = run_undoable(&FileOp::Copy {
        sources: vec![a.clone()],
        dest: sb.0.join("src"),
    });
    let Undo::Remove(paths) = &copied else {
        panic!("{copied:?}");
    };
    assert_eq!(paths.len(), 1);
    assert!(paths[0].exists() && paths[0] != a, "{paths:?}");
    let created = run_undoable(&FileOp::NewFolder {
        parent: sb.0.join("dst"),
        name: "New folder".into(),
    });
    assert_eq!(created, Undo::Remove(vec![sb.0.join(r"dst\New folder")]));

    // Recycle, then undo: restored with no leftover bin entry. The temp test file sits in
    // the real Recycle Bin only briefly.
    let recycled = run_undoable(&FileOp::Delete {
        paths: vec![b.clone()],
        recycle: true,
    });
    assert!(!b.exists());
    let Undo::PutBack(items) = &recycled else {
        panic!("{recycled:?}");
    };
    let in_bin = PathBuf::from(&items[0].now);
    assert_eq!(
        undo(&recycled, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(fs::read_to_string(&b).unwrap(), "bbb");
    if let Some(name) = in_bin.file_name().and_then(|n| n.to_str())
        && let Some(rest) = name.strip_prefix("$R")
    {
        {
            assert!(
                !in_bin.with_file_name(format!("$I{rest}")).exists(),
                "the $I record is left in the bin"
            );
        }
    }

    // Permanent delete has no undo.
    let (result, none) = perform_undoable(
        &FileOp::Delete {
            paths: vec![paths[0].clone()],
            recycle: false,
        },
        None,
        true,
    );
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(none, None);
}

/// Recycle Bin: lists freshly recycled temp files with name, origin, size and deletion
/// time; purge removes only the given item; restore puts the other back. Only this test's
/// own temp files are touched; everything else in the bin is read only.
#[test]
fn recycle_bin_lists_purges_and_restores_temp_files() {
    // Clear leftovers from earlier failed runs (only this test's temp folders).
    let leftovers: Vec<crate::types::RecycledItem> = crate::windows::recycle::list()
        .unwrap()
        .into_iter()
        .filter(|item| {
            item.from.starts_with(crate::windows::long_temp_dir())
                && item.from.components().any(|c| {
                    c.as_os_str()
                        .to_string_lossy()
                        .starts_with("arke-fileop-test-bin-")
                })
        })
        .collect();
    let purge = |items: &[crate::types::RecycledItem]| {
        purge_recycled(items, &crate::types::OpProgress::default()).map_err(|e| e.to_string())
    };
    assert_eq!(purge(&leftovers), Ok(OpOutcome::Done));

    let sb = Sandbox::new("bin");
    let keep = sb.file(r"gone\keep.txt", "keep me");
    let drop = sb.file(r"gone\drop.txt", "drop");
    let dir = sb.0.join("gone").join("dir");
    sb.file(r"gone\dir\a.bin", "12345");
    run(&FileOp::Delete {
        paths: vec![keep.clone(), drop.clone(), dir.clone()],
        recycle: true,
    });
    assert!(!keep.exists() && !drop.exists() && !dir.exists());

    // The temp path may use 8.3 short names; compare canonical folders.
    let from = fs::canonicalize(sb.0.join("gone")).unwrap();
    let mine = || -> Vec<crate::types::RecycledItem> {
        let mut items: Vec<_> = crate::windows::recycle::list()
            .unwrap()
            .into_iter()
            .filter(|item| fs::canonicalize(&item.from).ok().as_ref() == Some(&from))
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        items
    };
    let listed = mine();
    let names: Vec<&str> = listed.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, ["dir", "drop.txt", "keep.txt"]);
    let (dir_item, drop_item, keep_item) = (&listed[0], &listed[1], &listed[2]);
    assert!(dir_item.is_dir && !drop_item.is_dir && !keep_item.is_dir);
    assert_eq!(keep_item.size, 7);
    assert_eq!(
        dir_item.size, 5,
        "a folder's size is the sum of its contents"
    );
    let age = std::time::SystemTime::now()
        .duration_since(keep_item.deleted.expect("has a deletion time"))
        .expect("deletion time is not in the future");
    assert!(age < Duration::from_secs(600), "deleted just now: {age:?}");
    for item in &listed {
        assert!(in_recycle_bin(Path::new(&item.now)), "{}", item.now);
    }

    // A place outside the bin rejects the whole batch.
    let bystander = sb.file(r"gone\bystander.txt", "stay");
    let stray = crate::types::RecycledItem {
        now: bystander.to_str().unwrap().to_owned(),
        ..drop_item.clone()
    };
    assert!(purge(&[drop_item.clone(), stray]).is_err());
    assert!(bystander.exists());
    assert_eq!(mine().len(), 3);

    // Purge one file and one folder, `$R` data and `$I` record; the other item stays.
    let progress = crate::types::OpProgress::default();
    assert_eq!(
        purge_recycled(&[drop_item.clone(), dir_item.clone()], &progress)
            .map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    // The two items and the file inside `dir`.
    assert_eq!(progress.work().done, 3);
    assert_eq!(progress.work().total, 3);
    let left = mine();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].name, "keep.txt");
    for gone in [drop_item, dir_item] {
        let data = Path::new(&gone.now);
        let name = data.file_name().unwrap().to_str().unwrap();
        let info = data.with_file_name(format!("$I{}", &name[2..]));
        assert!(!data.exists() && !info.exists(), "{}", gone.now);
    }

    // Restore: back in the original folder, no leftover bin entry.
    let back = Undo::PutBack(vec![PutBack {
        now: keep_item.now.clone(),
        parent: keep_item.from.clone(),
        name: keep_item.name.clone(),
    }]);
    assert_eq!(
        undo(&back, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(fs::read_to_string(&keep).unwrap(), "keep me");
    assert!(mine().is_empty());
    assert!(!drop.exists() && !dir.exists());
}

/// Windows must not ask again for permanent deletes. Runs non-silent like real use; if
/// Windows still shows a confirmation, the operation hangs and the test times out.
#[test]
fn permanent_delete_does_not_wait_for_a_windows_prompt() {
    let sb = Sandbox::new("noask");
    sb.file(r"gone\a.txt", "a");
    sb.file(r"gone\inner\b.txt", "b");
    let gone = sb.0.join("gone");
    let op = FileOp::Delete {
        paths: vec![gone.clone()],
        recycle: false,
    };
    let progress = std::sync::Arc::new(crate::types::OpProgress::default());
    let (tx, rx) = std::sync::mpsc::channel();
    let seen = Arc::clone(&progress);
    std::thread::spawn(move || {
        let _ = tx.send(perform_tracked(&op, None, &seen).0);
    });
    let result = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("permanent delete did not finish: Windows may be prompting");
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert!(!gone.exists());
    assert!(progress.done.load(std::sync::atomic::Ordering::Relaxed) >= 1);
}

/// Runs an operation the way the app does (Arke's progress, no Windows error UI), failing the
/// test instead of hanging if Windows shows a dialog.
fn tracked(op: FileOp) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    tracked_with(op, &Arc::new(crate::types::OpProgress::default()))
}

fn tracked_with(
    op: FileOp,
    progress: &Arc<crate::types::OpProgress>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let progress = Arc::clone(progress);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(perform_tracked(&op, None, &progress));
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("the operation did not finish: Windows may be showing a dialog")
}

/// Runs a settled operation the way the app does, failing the test instead of hanging if
/// Windows shows a dialog.
fn settled(op: SettledOp) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let progress = Arc::new(crate::types::OpProgress::default());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(perform_settled(&op, None, &progress));
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("the operation did not finish: Windows may be showing a dialog")
}

fn placed(source: &Path, folder: &Path, landing: Landing) -> Placed {
    Placed {
        source: source.to_path_buf(),
        folder: folder.to_path_buf(),
        landing,
    }
}

/// What the conflict dialog settles reaches the engine as it was decided, and Windows asks
/// nothing: a folder merges into the folder of its name, item by item; inside it, a file the
/// user chose to replace is replaced, one kept as both lands under its new name, and a
/// skipped one stays as it is. A name taken after Arke looked is refused, not written over.
/// A merging move removes the folder it emptied, and its undo brings it back.
#[test]
fn settled_operations_merge_replace_keep_both_and_refuse_late_names() {
    let sb = Sandbox::new("settled");
    let a = sb.file(r"src\Docs\a.txt", "new a");
    let b = sb.file(r"src\Docs\b.txt", "new b");
    sb.file(r"src\Docs\skip.txt", "new skip");
    sb.file(r"src\Docs\sub\c.txt", "new c");
    let old_a = sb.file(r"dest\Docs\a.txt", "old a");
    sb.file(r"dest\Docs\b.txt", "old b");
    let old_skip = sb.file(r"dest\Docs\skip.txt", "old skip");
    let (docs, into) = (sb.0.join(r"src\Docs"), sb.0.join(r"dest\Docs"));
    let meta = fs::metadata(&old_a).unwrap();
    let copy = FileOp::Copy {
        sources: vec![docs.clone()],
        dest: sb.0.join("dest"),
    };
    let op = SettledOp {
        items: vec![
            placed(&a, &into, Landing::Replaces),
            placed(&b, &into, Landing::Renamed("b (2).txt".into())),
            placed(&docs.join("sub"), &into, Landing::Free),
        ],
        replaced: vec![Seen {
            path: old_a.clone(),
            size: meta.len(),
            modified: meta.modified().ok(),
        }],
        ..SettledOp::plain(copy)
    };
    let (result, undo_step) = settled(op);
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(
        sb.names(r"dest\Docs"),
        ["a.txt", "b (2).txt", "b.txt", "skip.txt", "sub"]
    );
    assert_eq!(fs::read_to_string(&old_a).unwrap(), "new a");
    assert_eq!(fs::read_to_string(into.join("b.txt")).unwrap(), "old b");
    assert_eq!(fs::read_to_string(into.join("b (2).txt")).unwrap(), "new b");
    assert_eq!(fs::read_to_string(&old_skip).unwrap(), "old skip");
    assert_eq!(
        fs::read_to_string(into.join(r"sub\c.txt")).unwrap(),
        "new c"
    );
    let Some(Undo::Remove(made)) = undo_step else {
        panic!("a copy's undo removes what it made");
    };
    assert!(
        !made
            .iter()
            .any(|p| arke_core::path::key(p) == arke_core::path::key(&into)),
        "the folder merged into is not the copy's to remove: {made:?}"
    );

    // Taken after Arke looked: refused and reported, and what is there stays.
    let late = sb.file(r"src\late.txt", "new late");
    let there = sb.file(r"dest\late.txt", "old late");
    let (result, _) = settled(SettledOp::unchecked(FileOp::Copy {
        sources: vec![late],
        dest: sb.0.join("dest"),
    }));
    let refused = failures_of(&result);
    assert!(
        !refused.is_empty()
            && refused
                .iter()
                .all(|(name, reason)| name == "late.txt" && *reason == FailReason::NameTaken),
        "{refused:?}"
    );
    assert_eq!(fs::read_to_string(&there).unwrap(), "old late");

    // A move that merges: the emptied folder goes, and undo brings it back with its item.
    let x = sb.file(r"moving\Docs\x.txt", "x");
    let moving = sb.0.join(r"moving\Docs");
    let (result, undo_step) = settled(SettledOp {
        items: vec![placed(&x, &into, Landing::Free)],
        emptied: vec![moving.clone()],
        ..SettledOp::plain(FileOp::Move {
            sources: vec![moving.clone()],
            dest: sb.0.join("dest"),
        })
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert!(!moving.exists(), "the emptied folder is removed");
    assert!(into.join("x.txt").exists());
    let step = undo_step.expect("a move has an undo step");
    assert_eq!(
        undo_tracked(&step, None, &Arc::new(crate::types::OpProgress::default()))
            .map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(fs::read_to_string(&x).unwrap(), "x");
    assert!(!into.join("x.txt").exists());
}

/// A paste of a folder onto a copy of itself with hundreds of names taken (#642), settled as
/// the dialog's "for all" buttons settle it, runs through the engine without a question and
/// within the test's time: every file the user chose to replace is replaced, every one kept
/// as both lands under its new name, every free one lands, and each counts as done.
#[test]
fn a_large_settled_paste_never_waits_on_a_question() {
    const FILES: usize = 400;
    const TAKEN: usize = 200;
    const KEPT: usize = 50;
    let sb = Sandbox::new("many-conflicts");
    let (pics, into) = (sb.0.join(r"src\Pics"), sb.0.join(r"dest\Pics"));
    let mut items = Vec::new();
    let mut replaced = Vec::new();
    for i in 0..FILES {
        let name = format!("pic{i:03}.txt");
        let source = sb.file(&format!(r"src\Pics\{name}"), "new");
        let landing = if i < TAKEN {
            let old = sb.file(&format!(r"dest\Pics\{name}"), "old");
            if i < TAKEN - KEPT {
                let meta = fs::metadata(&old).unwrap();
                replaced.push(Seen {
                    path: old,
                    size: meta.len(),
                    modified: meta.modified().ok(),
                });
                Landing::Replaces
            } else {
                Landing::Renamed(format!("pic{i:03} (2).txt"))
            }
        } else {
            Landing::Free
        };
        items.push(placed(&source, &into, landing));
    }
    let op = SettledOp {
        items,
        replaced,
        ..SettledOp::plain(FileOp::Copy {
            sources: vec![pics],
            dest: sb.0.join("dest"),
        })
    };
    let progress = Arc::new(crate::types::OpProgress::default());
    let (tx, rx) = std::sync::mpsc::channel();
    let running = Arc::clone(&progress);
    std::thread::spawn(move || {
        let _ = tx.send(perform_settled(&op, None, &running));
    });
    let (result, _) = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the paste did not finish: Windows may be waiting on a question");
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(sb.names(r"dest\Pics").len(), FILES + KEPT);
    for i in 0..FILES {
        let at = into.join(format!("pic{i:03}.txt"));
        let expected = if (TAKEN - KEPT..TAKEN).contains(&i) {
            "old"
        } else {
            "new"
        };
        assert_eq!(fs::read_to_string(&at).unwrap(), expected, "{i}");
    }
    assert_eq!(
        fs::read_to_string(into.join("pic199 (2).txt")).unwrap(),
        "new"
    );
    assert_eq!(progress.done.load(Ordering::Relaxed), FILES as u64);
}

/// A folder whose path is past `MAX_PATH` (#645): `deep` under the sandbox, made by `\\?\`
/// path, with `abcdefg.zip` in it.
fn deep_folder(sb: &Sandbox) -> (PathBuf, PathBuf) {
    let deep =
        sb.0.join("a".repeat(arke_core::path::NAME_MAX))
            .join("b".repeat(100));
    fs::create_dir_all(arke_core::path::verbatim(&deep)).unwrap();
    let file = deep.join("abcdefg.zip");
    fs::write(arke_core::path::verbatim(&file), "zip").unwrap();
    assert!(arke_core::path::over_max_path(&file));
    (deep, file)
}

/// The names in `folder`, read by its `\\?\` path.
fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(arke_core::path::verbatim(folder))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Past `MAX_PATH` (#645): a rename and its undo bring back the real name, not an 8.3 one; a
/// folder of the longest name a folder can hold is made, and one a unit longer is refused
/// with the reason and nothing made; a file is copied out and into such a folder.
#[test]
fn long_paths_rename_undo_create_and_copy() {
    let sb = Sandbox::new("long");
    let (deep, file) = deep_folder(&sb);
    let (result, undo_step) = tracked(FileOp::Rename {
        path: file.clone(),
        new_name: "a.zip".into(),
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(names_in(&deep), ["a.zip"]);
    let Some(Undo::PutBack(back)) = &undo_step else {
        panic!("a rename is put back: {undo_step:?}");
    };
    assert_eq!(back[0].name, "abcdefg.zip");
    let progress = Arc::new(crate::types::OpProgress::default());
    assert_eq!(
        undo_tracked(undo_step.as_ref().unwrap(), None, &progress).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(
        names_in(&deep),
        ["abcdefg.zip"],
        "the real name, not an 8.3 one"
    );

    let longest = "c".repeat(arke_core::path::NAME_MAX);
    let (result, _) = tracked(FileOp::NewFolder {
        parent: deep.clone(),
        name: longest.clone(),
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert!(names_in(&deep).contains(&longest));
    let (result, _) = tracked(FileOp::NewFolder {
        parent: deep.clone(),
        name: "d".repeat(arke_core::path::NAME_MAX + 1),
    });
    assert!(
        matches!(&result, Err(PlatformError::Items { failed }) if failed.len() == 1),
        "{result:?}"
    );
    assert_eq!(names_in(&deep).len(), 2, "nothing more was made");

    // The engine is handed the long folder by its 8.3 form, so only where the volume keeps
    // 8.3 names: copied out under its own name, and a file copied into the long folder.
    if long_path::short_form(&deep).is_none() {
        return;
    }
    fs::create_dir_all(sb.0.join("out")).unwrap();
    let (result, _) = settled(SettledOp::unchecked(FileOp::Copy {
        sources: vec![file],
        dest: sb.0.join("out"),
    }));
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(sb.names("out"), ["abcdefg.zip"]);
    let short = sb.file(r"in\note.txt", "note");
    let (result, _) = settled(SettledOp::unchecked(FileOp::Copy {
        sources: vec![short],
        dest: deep.clone(),
    }));
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert!(names_in(&deep).contains(&"note.txt".to_owned()));
}

/// The same folder reached through a share (`\\localhost\C$`, #645), where the shell can't
/// parse a path past `MAX_PATH` at all: its items are still handed to the engine, and a
/// rename and its undo work. Skipped where the administrative share can't be reached or the
/// volume keeps no 8.3 names.
#[test]
fn long_paths_on_a_share_rename_and_reach_the_shell() {
    let sb = Sandbox::new("long-share");
    let (deep, file) = deep_folder(&sb);
    let local = sb.0.to_string_lossy().into_owned();
    let Some((drive, rest)) = local.split_once(":\\") else {
        return;
    };
    let share = |p: &Path| {
        let tail = p.strip_prefix(&sb.0).unwrap();
        PathBuf::from(format!(r"\\localhost\{drive}$\{rest}")).join(tail)
    };
    let (deep_unc, file_unc) = (share(&deep), share(&file));
    if fs::metadata(arke_core::path::verbatim(&file_unc)).is_err() {
        return;
    }
    let _com = Com::init().unwrap();
    if long_path::short_form(&deep_unc).is_some() {
        assert!(shell_item(&file_unc).is_ok(), "{}", file_unc.display());
    }
    let (result, undo_step) = tracked(FileOp::Rename {
        path: file_unc,
        new_name: "a.zip".into(),
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(names_in(&deep_unc), ["a.zip"]);
    assert_eq!(
        undo(&undo_step.unwrap(), None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(names_in(&deep), ["abcdefg.zip"]);
}

/// The sink finds a file the user chose to replace among thousands by its path, and the
/// engine's 8.3 form of its folder still finds it (#642, #645).
#[test]
fn the_guard_finds_files_to_replace_by_path() {
    let sb = Sandbox::new("guard-index");
    let seen = |path: PathBuf| Seen {
        path,
        size: 1,
        modified: None,
    };
    let guard = Guard::new(
        (0..5_000)
            .map(|i| seen(sb.0.join(format!("f{i}.txt"))))
            .collect(),
    );
    assert!(guard.replaced_at(&sb.0.join("F4999.TXT")).is_some());
    assert!(guard.replaced_at(&sb.0.join("other.txt")).is_none());
    let (deep, file) = deep_folder(&sb);
    let guard = Guard::new(vec![seen(file.clone())]);
    if let Some(short) = long_path::short_form(&deep) {
        assert_eq!(
            guard
                .replaced_at(&short.join("abcdefg.zip"))
                .map(|s| &s.path),
            Some(&file)
        );
    }
}

/// A same-volume move done by `perform_tracked` renames directly and records the same undo the
/// engine does: put back, in the order of the sources, and the undo restores everything.
#[test]
fn tracked_move_renames_and_undoes() {
    use std::sync::atomic::Ordering;
    let sb = Sandbox::new("fast-move");
    let a = sb.file(r"src\a.txt", "aaa");
    let b = sb.file(r"src\folder\b.txt", "bbb");
    fs::create_dir_all(sb.0.join("dst")).unwrap();
    let progress = Arc::new(crate::types::OpProgress::default());
    let (result, undo_step) = tracked_with(
        FileOp::Move {
            sources: vec![a, b.parent().unwrap().to_path_buf()],
            dest: sb.0.join("dst"),
        },
        &progress,
    );
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(sb.names("src"), Vec::<String>::new());
    assert_eq!(sb.names("dst"), ["a.txt", "folder"]);
    assert_eq!(progress.done.load(Ordering::Relaxed), 2);
    assert_eq!(progress.bytes.load(Ordering::Relaxed), 0);
    let step = undo_step.expect("a move has an undo step");
    assert_eq!(step.len(), 2);
    assert_eq!(
        undo(&step, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(sb.names("src"), ["a.txt", "folder"]);
    assert_eq!(sb.names("dst"), Vec::<String>::new());
}

/// #1131: a folder whose subfolder Arke watches (a tab still showing it) moves, renames and is
/// put back, though the watch's handle keeps Windows from moving it otherwise. A folder still
/// shown in its place is watched again once it is back.
#[test]
fn folders_arke_watches_inside_move_and_come_back() {
    use arke_core::fs::{ChangeEvent, Fs as _, RealFs};
    let sb = Sandbox::new("watched");
    sb.file(r"src\FolderA\dev\a.txt", "aaa");
    fs::create_dir_all(sb.0.join("Done")).unwrap();
    let rescans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&rescans);
    let dev = sb.0.join(r"src\FolderA\dev");
    let watch = RealFs
        .watch_changes(
            &dev,
            Box::new(move |event: ChangeEvent| {
                if matches!(event, ChangeEvent::Rescan) {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            }),
        )
        .unwrap();

    let (result, undo_step) = tracked(FileOp::Move {
        sources: vec![sb.0.join(r"src\FolderA")],
        dest: sb.0.join("Done"),
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(sb.names("Done"), ["FolderA"]);
    assert_eq!(rescans.load(Ordering::SeqCst), 0, "gone: not watched there");

    let step = undo_step.expect("a move has an undo step");
    assert_eq!(
        undo(&step, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert!(dev.join("a.txt").is_file());
    assert_eq!(rescans.load(Ordering::SeqCst), 1, "back: watched again");

    run(&FileOp::Rename {
        path: sb.0.join(r"src\FolderA"),
        new_name: "FolderB".into(),
    });
    assert_eq!(sb.names("src"), ["FolderB"]);
    drop(watch);
}

/// Items the fast path leaves alone (a junction) still go through the engine, and the undo of
/// both kinds is one list.
#[test]
fn tracked_move_sends_what_it_cannot_rename_to_the_engine() {
    let sb = Sandbox::new("fast-move-mixed");
    let a = sb.file(r"src\a.txt", "aaa");
    let target = sb.file(r"target\t.txt", "t");
    let link = sb.0.join(r"src\link");
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(target.parent().unwrap())
        .output();
    if !made.is_ok_and(|o| o.status.success()) {
        return;
    }
    fs::create_dir_all(sb.0.join("dst")).unwrap();
    let (result, undo_step) = tracked(FileOp::Move {
        sources: vec![link.clone(), a],
        dest: sb.0.join("dst"),
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    assert_eq!(sb.names("dst"), ["a.txt", "link"]);
    assert!(target.exists(), "the junction moved, not what it points to");
    let step = undo_step.expect("a move has an undo step");
    assert_eq!(step.len(), 2);
    assert_eq!(
        undo(&step, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert_eq!(sb.names("src"), ["a.txt", "link"]);
    let _ = fs::remove_dir(&link);
}

/// Recycling two folders where one holds a file in use: the engine reports both, the failed one
/// too, but only the folder that went to the bin counts as done.
#[test]
fn recycle_progress_counts_only_the_selected_items() {
    use std::sync::atomic::Ordering;
    let sb = Sandbox::new("recycle-count");
    sb.file(r"free\a.txt", "a");
    sb.file(r"free\deep\b.txt", "b");
    sb.file(r"busy\c.txt", "c");
    let locked = sb.file(r"busy\deep\locked.txt", "l");
    let (free, busy) = (sb.0.join("free"), sb.0.join("busy"));
    let holder = crate::windows::inuse::test_support::lock_in_other_process(&locked);
    let progress = Arc::new(crate::types::OpProgress::default());
    let (result, undo) = tracked_with(
        FileOp::Delete {
            paths: vec![free.clone(), busy.clone()],
            recycle: true,
        },
        &progress,
    );
    drop(holder);
    let error = result
        .as_ref()
        .map_or_else(ToString::to_string, |_| String::new());
    assert!(!free.exists(), "{error}");
    assert!(busy.exists(), "{error}");
    assert_eq!(progress.done.load(Ordering::Relaxed), 1, "{error}");
    if let Some(undo) = undo {
        let _ = super::undo(&undo, None, true);
    }
}

/// What the engine reports when a folder can't be recycled and goes for good after "Delete
/// permanently?": items inside it, a failure, the folder again. Each given item counts once.
#[test]
fn delete_progress_counts_each_given_item_once() {
    use windows::Win32::UI::Shell::{
        COPYENGINE_S_DONT_PROCESS_CHILDREN, COPYENGINE_S_USER_IGNORED,
    };
    let sb = Sandbox::new("top-items");
    let (a, b) = (sb.0.join("a"), sb.0.join("b"));
    let top = TopItems::new(&[a.clone(), b.clone()], &[]);
    assert!(!top.first_finish(&a.join("node_modules")));
    assert!(top.first_finish(&arke_core::path::verbatim(&a)));
    assert!(!top.first_finish(&a));
    assert!(top.first_finish(&PathBuf::from(b.to_string_lossy().to_uppercase())));
    assert!(!top.first_finish(&sb.0.join("c")));

    assert!(finished(windows::Win32::Foundation::S_OK));
    assert!(finished(COPYENGINE_S_DONT_PROCESS_CHILDREN));
    assert!(finished(
        windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult()
    ));
    assert!(!finished(COPYENGINE_S_USER_IGNORED));
    assert!(!finished(
        windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult()
    ));
}

/// While the engine's conflict dialog is open its items are pending, and a skipped one is
/// ignored: neither is "done" in the toast or the operation center.
#[test]
fn conflicting_items_count_only_once_settled() {
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, S_OK};
    use windows::Win32::UI::Shell::{COPYENGINE_S_PENDING, COPYENGINE_S_USER_IGNORED};
    let progress = Arc::new(crate::types::OpProgress::default());
    let recorder = Recorder {
        done: std::cell::RefCell::new(Vec::new()),
        progress: Some(Arc::clone(&progress)),
        failed: std::cell::RefCell::new(Vec::new()),
        top: None,
        guard: None,
    };
    let done = || progress.done.load(Ordering::Relaxed);
    // Three items wait for the user's choice: nothing is done yet.
    for _ in 0..3 {
        recorder.tick_for(COPYENGINE_S_PENDING);
    }
    assert_eq!(done(), 0);
    // Replace one, skip one, the last one is cancelled or fails.
    recorder.tick_for(S_OK);
    recorder.tick_for(COPYENGINE_S_USER_IGNORED);
    recorder.tick_for(ERROR_ACCESS_DENIED.to_hresult());
    assert_eq!(done(), 1);
    // "Replace all": the three settle as done.
    let all = Recorder {
        done: std::cell::RefCell::new(Vec::new()),
        progress: Some(Arc::clone(&progress)),
        failed: std::cell::RefCell::new(Vec::new()),
        top: None,
        guard: None,
    };
    for _ in 0..3 {
        all.tick_for(S_OK);
    }
    assert_eq!(done(), 4);
}

/// The engine asks nothing about a copy or move (nor run as administrator) and replaces
/// whatever has an item's name, so before each item the progress sink stops the operation when
/// the name was taken after Arke settled the conflicts, and lets through only free names, the
/// item itself and a file the user chose to replace while it is still the one they saw. A
/// cancel stops it before the next item the same way. The sink is called as the engine calls
/// it.
#[test]
fn the_sink_stops_before_overwriting_and_on_cancel() {
    let _com = Com::init().unwrap();
    let sb = Sandbox::new("guard");
    let a = sb.file(r"src\a.txt", "new");
    let b = sb.file(r"src\b.txt", "new");
    sb.file(r"dest\a.txt", "old");
    let dest = sb.0.join("dest");
    let progress = Arc::new(crate::types::OpProgress::default());
    let sink = |replaced: Vec<Seen>| -> IFileOperationProgressSink {
        Recorder {
            done: std::cell::RefCell::new(Vec::new()),
            progress: Some(Arc::clone(&progress)),
            failed: std::cell::RefCell::new(Vec::new()),
            top: None,
            guard: Some(Guard::new(replaced)),
        }
        .into()
    };
    let (a_item, b_item) = (shell_item(&a).unwrap(), shell_item(&b).unwrap());
    let dest_item = shell_item(&dest).unwrap();
    let code = |result: windows::core::Result<()>| result.map_err(|e| e.code());

    let nobody = sink(Vec::new());
    // SAFETY: valid interfaces; no new name.
    let taken = unsafe { nobody.PreCopyItem(0, &a_item, &dest_item, PCWSTR::null()) };
    assert_eq!(code(taken), Err(NAME_TAKEN), "a.txt is in dest already");
    // SAFETY: valid interfaces; no new name.
    let free = unsafe { nobody.PreCopyItem(0, &b_item, &dest_item, PCWSTR::null()) };
    assert_eq!(code(free), Ok(()), "b.txt is free there");
    let both = wide("a (2).txt");
    // SAFETY: valid interfaces and a live wide string.
    let kept = unsafe { nobody.PreMoveItem(0, &a_item, &dest_item, PCWSTR(both.as_ptr())) };
    assert_eq!(code(kept), Ok(()), "kept both, under a free name");
    let onto_a = wide("a.txt");
    // SAFETY: a valid interface and a live wide string.
    let renamed = unsafe { nobody.PreRenameItem(0, &b_item, PCWSTR(onto_a.as_ptr())) };
    assert_eq!(code(renamed), Err(NAME_TAKEN), "a rename onto src\\a.txt");
    let case = wide("B.txt");
    // SAFETY: a valid interface and a live wide string.
    let recased = unsafe { nobody.PreRenameItem(0, &b_item, PCWSTR(case.as_ptr())) };
    assert_eq!(code(recased), Ok(()), "only the case changes");
    // SAFETY: nobody wraps the Recorder made above on this thread; as_impl returns it.
    let recorded = unsafe { windows::core::AsImpl::<Recorder>::as_impl(&nobody) };
    let key = |p: &Path| arke_core::path::key(p);
    let refused: Vec<String> = failures(recorded.failed.take())
        .iter()
        .map(|f| key(&f.path))
        .collect();
    assert_eq!(refused, [key(&dest.join("a.txt")), key(&a)]);

    let old = fs::metadata(dest.join("a.txt")).unwrap();
    let seen = |size: u64| Seen {
        path: dest.join("a.txt"),
        size,
        modified: old.modified().ok(),
    };
    let changed = sink(vec![seen(old.len() + 1)]);
    // SAFETY: valid interfaces; no new name.
    let other = unsafe { changed.PreCopyItem(0, &a_item, &dest_item, PCWSTR::null()) };
    assert_eq!(
        code(other),
        Err(NAME_TAKEN),
        "not the file the user chose to replace"
    );
    let replacing = sink(vec![seen(old.len())]);
    // SAFETY: valid interfaces; no new name.
    let chosen = unsafe { replacing.PreCopyItem(0, &a_item, &dest_item, PCWSTR::null()) };
    assert_eq!(code(chosen), Ok(()), "the user chose to replace it");
    progress.cancel.store(true, Ordering::Relaxed);
    // SAFETY: valid interfaces; no new name.
    let stopped = unsafe { replacing.PreCopyItem(0, &b_item, &dest_item, PCWSTR::null()) };
    assert_eq!(
        code(stopped),
        Err(ERROR_CANCELLED.to_hresult()),
        "cancelled"
    );
}

fn failures_of(result: &Result<OpOutcome, PlatformError>) -> Vec<(String, FailReason)> {
    match result {
        Err(PlatformError::Items { failed }) => {
            failed.iter().map(|f| (f.name(), f.reason)).collect()
        }
        other => panic!("expected item failures, got {other:?}"),
    }
}

/// Recycling a batch where one item is held open by another program, one has a name the
/// shell can't parse and one is already gone: the rest are recycled, the failures are named
/// with their reasons (and the program), and only what was recycled can be undone.
#[test]
fn recycle_keeps_going_and_names_what_failed() {
    let sb = Sandbox::new("recycle-mixed");
    let a = sb.file(r"m\a.txt", "a");
    let locked = sb.file(r"m\locked.txt", "l");
    let c = sb.file(r"m\c.txt", "c");
    let dotted = sb.0.join(r"m\dotted.");
    fs::write(arke_core::path::verbatim(&dotted), "d").unwrap();
    let gone = sb.0.join(r"m\gone.txt");
    let holder = crate::windows::inuse::test_support::lock_in_other_process(&locked);
    let pid = holder.0.id();

    let (result, undo) = tracked(FileOp::Delete {
        paths: vec![a.clone(), locked.clone(), dotted, gone, c.clone()],
        recycle: true,
    });
    let error = result
        .as_ref()
        .map_or_else(ToString::to_string, |_| String::new());
    let failures = failures_of(&result);
    drop(holder);
    assert_eq!(
        failures,
        [
            ("dotted.".to_owned(), FailReason::BadName),
            ("locked.txt".to_owned(), FailReason::InUse),
        ],
        "{error}"
    );
    if let Err(PlatformError::Items { failed }) = &result {
        let held = &failed[1].holders;
        assert!(held.iter().any(|h| h.pid == pid), "{held:?}");
    }
    assert!(error.contains(&format!("PID {pid}")), "{error}");
    assert!(!a.exists() && !c.exists());
    assert!(locked.exists());

    // Undo puts back exactly the two recycled files (and nothing stays in the bin).
    let undo = undo.expect("the recycled files can be undone");
    let Undo::PutBack(items) = &undo else {
        panic!("{undo:?}");
    };
    let mut names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["a.txt", "c.txt"]);
    assert_eq!(
        super::undo(&undo, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert!(a.exists() && c.exists());
}

/// The copy engine gives up silently on a folder holding names like `x.` or `con`. That is
/// reported as a failure saying why, not as "cancelled".
#[test]
fn recycling_a_folder_with_unrecyclable_names_says_why() {
    let sb = Sandbox::new("recycle-names");
    let top = sb.0.join("weird");
    fs::create_dir_all(&top).unwrap();
    for name in ["con", "x."] {
        fs::write(arke_core::path::verbatim(&top.join(name)), "x").unwrap();
    }
    let (result, undo) = tracked(FileOp::Delete {
        paths: vec![top.clone()],
        recycle: true,
    });
    assert_eq!(
        failures_of(&result),
        [("weird".to_owned(), FailReason::BadNameInside)]
    );
    assert!(undo.is_none());
    assert!(top.exists());
    // Permanently deleting it works.
    assert_eq!(
        tracked(FileOp::Delete {
            paths: vec![top.clone()],
            recycle: false,
        })
        .0
        .map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert!(!top.exists());
}

/// A file deep enough that its path is over 260 characters is recycled and put back under its
/// real name, not its 8.3 short name.
#[test]
fn long_paths_recycle_and_undo_by_their_real_names() {
    let sb = Sandbox::new("recycle-long");
    let mut deep = sb.0.join("long");
    while deep.as_os_str().len() < 280 {
        deep = deep.join("a_fairly_long_folder_name_0123456789");
    }
    fs::create_dir_all(arke_core::path::verbatim(&deep)).unwrap();
    let file = deep.join("deep_file_with_a_long_name.txt");
    fs::write(arke_core::path::verbatim(&file), "x").unwrap();
    let (result, undo) = tracked(FileOp::Delete {
        paths: vec![file.clone()],
        recycle: true,
    });
    assert_eq!(result.map_err(|e| e.to_string()), Ok(OpOutcome::Done));
    let undo = undo.expect("recycled");
    let Undo::PutBack(items) = &undo else {
        panic!("{undo:?}");
    };
    assert_eq!(items[0].name, "deep_file_with_a_long_name.txt");
    assert_eq!(
        super::undo(&undo, None, true).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    assert!(fs::metadata(arke_core::path::verbatim(&file)).is_ok());
}

#[test]
fn missing_source_is_an_error_not_a_panic() {
    let sb = Sandbox::new("missing");
    let result = perform(
        &FileOp::Copy {
            sources: vec![sb.0.join("nope.txt")],
            dest: sb.0.clone(),
        },
        None,
        true,
    );
    assert!(result.is_err(), "{result:?}");
}

/// Timing for #9, not a check. Run with
/// `cargo nextest run -p arke-app --run-ignored only bulk_delete_timing --no-capture`.
/// Uses this test's own temp folders; what it puts in the Recycle Bin is purged at the end.
#[test]
#[ignore = "benchmark: writes 3 x 20,000 files to %TEMP% and uses the Recycle Bin"]
#[expect(
    clippy::print_stderr,
    reason = "a benchmark run by hand prints its timings"
)]
fn bulk_delete_timing() {
    use std::time::Instant;
    const N: usize = 20_000;
    let make = |sb: &Sandbox, name: &str| -> PathBuf {
        let dir = sb.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..N {
            fs::write(dir.join(format!("f{i:05}.txt")), b"x").unwrap();
        }
        dir
    };
    let sb = Sandbox::new("bench");

    let dir = make(&sb, "engine");
    let progress = std::sync::Arc::new(crate::types::OpProgress::default());
    let started = Instant::now();
    let (result, _) = perform_tracked(
        &FileOp::Delete {
            paths: vec![dir],
            recycle: true,
        },
        None,
        &progress,
    );
    eprintln!(
        "recycle, IFileOperation as Arke runs it: {:?} ({:?})",
        started.elapsed(),
        result.map_err(|e| e.to_string())
    );

    let dir = make(&sb, "legacy");
    // A list of one path: the list ends with a second NUL.
    let mut from = wide(&dir);
    from.push(0);
    let mut op = windows::Win32::UI::Shell::SHFILEOPSTRUCTW {
        wFunc: windows::Win32::UI::Shell::FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NO_UI.0) as u16,
        ..Default::default()
    };
    let started = Instant::now();
    // SAFETY: `from` is double-NUL terminated and outlives the call.
    let code = unsafe { windows::Win32::UI::Shell::SHFileOperationW(&raw mut op) };
    eprintln!(
        "recycle, SHFileOperation: {:?} (code {code})",
        started.elapsed()
    );

    let dir = make(&sb, "purge");
    let started = Instant::now();
    let result = purge::purge(&[dir], &crate::types::OpProgress::default());
    eprintln!(
        "permanent delete, win_purge: {:?} ({:?})",
        started.elapsed(),
        result.map_err(|e| e.to_string())
    );

    // Only what this benchmark recycled, now or in an earlier interrupted run: items whose
    // origin is one of its sandboxes.
    let mine: Vec<crate::types::RecycledItem> = crate::windows::recycle::list()
        .unwrap()
        .into_iter()
        .filter(|item| {
            item.from.starts_with(crate::windows::long_temp_dir())
                && item.from.components().any(|c| {
                    c.as_os_str()
                        .to_string_lossy()
                        .starts_with("arke-fileop-test-bench-")
                })
        })
        .collect();
    eprintln!("purging {} recycled benchmark folders", mine.len());
    assert_eq!(
        purge_recycled(&mine, &crate::types::OpProgress::default()).map_err(|e| e.to_string()),
        Ok(OpOutcome::Done)
    );
    // Sandboxes of earlier interrupted runs.
    for leftover in fs::read_dir(crate::windows::long_temp_dir())
        .unwrap()
        .flatten()
    {
        if leftover
            .file_name()
            .to_string_lossy()
            .starts_with("arke-fileop-test-bench-")
        {
            let _ = fs::remove_dir_all(leftover.path());
        }
    }
}

}

mod undo {
//! Undoing an operation: moving items back where they were, or recycling the items it created.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::wide;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Shell::{
    FILEOPERATION_FLAGS, FOF_NOCONFIRMMKDIR, FOF_RENAMEONCOLLISION, FileOperation, IFileOperation,
    IFileOperationProgressSink, IShellItem, SHCreateItemFromParsingName,
};
use windows::core::PCWSTR;

use super::engine::{finish, run};
use super::perform::with_failures;
use super::recorder::Recorder;
use super::recycle_bin::forget_recycled;
use super::{Com, Guard, HIDE_PROGRESS, TopItems, WINDOWS_ASKS, failures, message, shell_item};
use crate::error::PlatformError;
use crate::types::WindowRef;
use crate::types::{FileOp, ItemFailure, OpOutcome, PutBack, Undo};
use crate::windows::fast_recycle::{self, Fit};
use crate::windows::{long_path, shell_notify};

/// Undoes an operation: moves items back, or recycles newly created ones.
pub fn undo(
    undo: &Undo,
    owner: Option<WindowRef>,
    silent: bool,
) -> Result<OpOutcome, PlatformError> {
    undo_with(undo, owner, silent, None)
}

/// Undo with progress shown in Arke instead of Windows' progress window.
pub fn undo_tracked(
    undo: &Undo,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> Result<OpOutcome, PlatformError> {
    let recorder: IFileOperationProgressSink = Recorder {
        done: std::cell::RefCell::new(Vec::new()),
        progress: Some(Arc::clone(progress)),
        failed: std::cell::RefCell::new(Vec::new()),
        // Undoing a copy recycles the copies: count those like any recycle.
        top: match undo {
            Undo::Remove(paths) => Some(TopItems::new(paths, &[])),
            Undo::PutBack(_) => None,
        },
        // Putting items back asks nothing (`undo_with`): one whose old name is taken now stays
        // where it is, reported, and nothing there is replaced.
        guard: match undo {
            Undo::PutBack(_) => Some(Guard::new(Vec::new())),
            Undo::Remove(_) => None,
        },
    }
    .into();
    HIDE_PROGRESS.set(true);
    let result = undo_with(undo, owner, false, Some(&recorder));
    HIDE_PROGRESS.set(false);
    // SAFETY: recorder wraps the Recorder created above on this thread; as_impl returns it.
    let sink = unsafe { windows::core::AsImpl::<Recorder>::as_impl(&recorder) };
    let refused: Vec<ItemFailure> = failures(sink.failed.take())
        .into_iter()
        .filter(|f| f.reason == arke_core::failure::FailReason::NameTaken)
        .collect();
    if refused.is_empty() {
        result
    } else {
        Err(PlatformError::Items { failed: refused })
    }
}

fn undo_with(
    undo: &Undo,
    owner: Option<WindowRef>,
    silent: bool,
    sink: Option<&IFileOperationProgressSink>,
) -> Result<OpOutcome, PlatformError> {
    // Arke's own folder watches inside the items would keep them where they are (#1131).
    let touched = undo.touched();
    let _watches = arke_core::watches::hold(touched.iter().map(PathBuf::as_path));
    match undo {
        // Created items already gone count as undone.
        Undo::Remove(paths) => {
            // More than the Recycle Bin holds: Windows asks about it, as for its own undo.
            let mut limits = fast_recycle::Limits::default();
            let fits = paths
                .iter()
                .all(|path| matches!(limits.take(path, None, &|| false), Fit::Bin(_)));
            WINDOWS_ASKS.set(!fits);
            let result = run(
                &FileOp::Delete {
                    paths: paths.clone(),
                    recycle: true,
                },
                owner,
                silent,
                sink,
                &mut Vec::new(),
                // An undo isn't offered for undo itself: without the sink only its progress is
                // lost.
                &mut false,
                None,
                false,
            );
            WINDOWS_ASKS.set(false);
            result
        }
        Undo::PutBack(items) => {
            let _com = Com::init()?;
            // SAFETY: COM is initialized on this thread.
            let fo: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }?;
            let mut queued = 0usize;
            let mut refused = Vec::new();
            // Told to the shell after the loop, or if it stops early on an error.
            let mut direct = shell_notify::Pending::default();
            for item in items {
                if put_back_directly(item, &mut refused, &mut direct) {
                    continue;
                }
                queued += 1;
                let w = wide(long_path::shell_form(Path::new(&item.now)).as_os_str());
                // SAFETY: w is a NUL-terminated wide string that outlives the call.
                let now = unsafe {
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None)
                }
                .map_err(|e| {
                    log::warn!("undo: {} can't be found: {e}", item.now);
                    PlatformError::Missing {
                        name: item.name.clone(),
                    }
                })?;
                // A move that merged a folder into one of the same name moved its items one by
                // one and removed the folder they were in: it comes back for them.
                if let Err(error) = shell_notify::make_folders(&item.parent) {
                    log::warn!("undo: {} can't be made: {error}", item.parent.display());
                }
                let name = wide(&item.name);
                // SAFETY: valid interfaces and a live wide string; no per-item sink.
                unsafe {
                    fo.MoveItem(
                        &now,
                        &shell_item(&item.parent)?,
                        PCWSTR(name.as_ptr()),
                        None,
                    )
                }?;
            }
            // What went back here is done: the engine tells the shell about the rest itself.
            drop(direct);
            if queued == 0 {
                forget_recycled(items.iter().map(|item| item.now.as_str()));
                return with_failures(Ok(OpOutcome::Done), refused);
            }
            let cookie = sink.and_then(|sink| {
                // SAFETY: valid interfaces; the sink stays registered until Unadvise below.
                unsafe { fo.Advise(sink) }
                    .inspect_err(|e| log::warn!("copy engine didn't take the progress sink: {e}"))
                    .ok()
            });
            // With Arke's sink, which refuses any old name that is taken now, a name taken in the
            // moment after its look gets a new one instead of a question. Without it Windows asks
            // as it always did, but only where its window is shown: with Arke's progress
            // (`FOF_SILENT`) the engine would wait on a question nobody sees (#642), so the name
            // is renamed then too.
            let flags = if cookie.is_some() || HIDE_PROGRESS.get() {
                FOF_RENAMEONCOLLISION | FOF_NOCONFIRMMKDIR
            } else {
                FILEOPERATION_FLAGS(0)
            };
            // SAFETY: COM is initialized on this thread and fo was created on it.
            let result = unsafe { finish(&fo, flags, owner, silent, false) };
            if let Some(cookie) = cookie {
                // The operation is over and fo is released right after, sink and all: nothing to
                // do if this fails.
                // SAFETY: the cookie came from Advise on this operation.
                let _ = unsafe { fo.Unadvise(cookie) };
            }
            forget_recycled(items.iter().map(|item| item.now.as_str()));
            with_failures(result, refused)
        }
    }
}

/// Puts `item` back by renaming it with `\\?\` paths when where it is, or where it goes back to, is
/// past `MAX_PATH` (#645): the shell can't take such a path on a share, and on a drive the engine
/// would work by 8.3 names. Returns whether it was handled here; one that goes back to another
/// volume is left to the engine, which copies. A name taken now is refused, never replaced, as the
/// sink refuses it for the engine ([`guard`](super::guard)); that and any other failure go to
/// `failed`, and what was put back to `moved`, for the shell.
fn put_back_directly(
    item: &PutBack,
    failed: &mut Vec<ItemFailure>,
    moved: &mut shell_notify::Pending,
) -> bool {
    use arke_core::failure::{FailReason, from_hresult};
    use arke_core::path::over_max_path;
    let now = Path::new(&item.now);
    let target = item.parent.join(&item.name);
    if !over_max_path(now) && !over_max_path(&target) {
        return false;
    }
    // A move that merged a folder into one of the same name removed the folder its items were
    // in: it comes back for them.
    if let Err(error) = shell_notify::make_folders(&item.parent) {
        log::warn!("undo: {} can't be made: {error}", item.parent.display());
    }
    match long_path::rename(now, &target) {
        Ok(change) => {
            moved.push(change);
            true
        }
        Err(error)
            if error.code() == windows::Win32::Foundation::ERROR_NOT_SAME_DEVICE.to_hresult() =>
        {
            false
        }
        Err(error) => {
            let reason = from_hresult(error.code().0);
            let at = if reason == FailReason::NameTaken {
                target
            } else {
                now.to_path_buf()
            };
            failed.push(ItemFailure::new(at, reason, message(&error)));
            true
        }
    }
}

}


pub use clipboard::{
    Global, clear_clipboard_if, clipboard_data, clipboard_files, clipboard_has_data,
    clipboard_has_files, clipboard_seq, hdrop_bytes, render_clipboard_in_background,
    render_clipboard_on_quit, set_clipboard_files, set_clipboard_text,
};
pub use drag::{
    DragOutcome, DragWatch, Over, drag_object_out, drag_object_out_watched, drag_out,
    drag_out_recycled, escape_pressed, other_window_at_cursor, recycle_ids, window_at_cursor,
};
pub(crate) use engine::long_form;
use engine::recycled_key;
pub use perform::{
    perform, perform_clipboard_paste, perform_elevated, perform_settled, perform_tracked,
    perform_undoable,
};
pub(crate) use recycle_bin::in_recycle_bin;
pub use recycle_bin::purge_recycled;
pub use undo::{undo, undo_tracked};

/// Cancel pressed in a copy engine dialog.
const COPYENGINE_E_USER_CANCELLED: HRESULT = HRESULT(0x8027_0000_u32.cast_signed());
/// `HRESULT_FROM_WIN32(ERROR_FILE_EXISTS)`: what an item of a copy or move (or of an operation
/// run as administrator) is stopped with when its name is taken by something nobody decided to
/// replace ([`guard`]).
const NAME_TAKEN: HRESULT = HRESULT(0x8007_0050_u32.cast_signed());
/// `DROPEFFECT_COPY`, as the drop effect format holds it.
pub const DROPEFFECT_COPY: u32 = 1;
/// `DROPEFFECT_MOVE`, as the drop effect format holds it.
pub const DROPEFFECT_MOVE: u32 = 2;
const DROPEFFECT_LINK: u32 = 4;

pub(crate) fn message(err: &windows::core::Error) -> String {
    let msg = err.message();
    let msg = msg.trim();
    if msg.is_empty() {
        format!("{:#010x}", err.code().0)
    } else {
        msg.to_owned()
    }
}

/// COM (STA) on the current thread, uninitialized on drop.
pub struct Com {
    /// Whether this guard owns an initialization: false when the thread already had COM in
    /// another mode (`RPC_E_CHANGED_MODE`), which stays as it is.
    owned: bool,
}

impl Com {
    /// Initializes COM as a single-threaded apartment on this thread, until the guard drops.
    pub fn init() -> Result<Self, PlatformError> {
        // SAFETY: initializes an STA on the caller's thread; on success (including S_FALSE)
        // Drop pairs it with CoUninitialize.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr == RPC_E_CHANGED_MODE {
            // A thread that is already multithreaded (#461): COM is usable, so go on, and
            // leave it initialized.
            return Ok(Self { owned: false });
        }
        hr.ok()?;
        Ok(Self { owned: true })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: pairs with the successful CoInitializeEx in init.
            unsafe { CoUninitialize() };
        }
    }
}

/// Runs `f` on a thread of its own, which COM sets up as a single-threaded apartment on first
/// use ([`Com::init`]), and waits for it. For work that needs an STA (the copy engine) called
/// from a worker that is multithreaded for other reasons, which can't change its mode (#461).
/// Fails only when the thread can't be started.
pub fn run_on_sta<T: Send>(f: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("file op".into())
            .spawn_scoped(scope, f)?;
        match handle.join() {
            Ok(value) => Ok(value),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// The shell item for `path`. One past `MAX_PATH` is parsed in its short enough form
/// ([`long_path::shell_form`]): on a share the shell can't parse it otherwise (#645).
fn shell_item(path: &Path) -> Result<IShellItem, PlatformError> {
    let w = wide(long_path::shell_form(path).as_os_str());
    // SAFETY: w is a NUL-terminated wide string that outlives the call.
    unsafe { SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None) }.map_err(|source| {
        PlatformError::Path {
            path: path.to_path_buf(),
            source: source.into(),
        }
    })
}

/// The items a delete was given. The engine also reports items inside them and reports failed
/// items, and after "Delete permanently?" the same item again, so counting every report showed more
/// items done than were selected. Only these count, each once.
struct TopItems {
    /// [`recycled_key`] of each item, plus its short (8.3) form, which the engine may report.
    keys: std::collections::HashSet<(String, String)>,
    counted: std::cell::RefCell<std::collections::HashSet<(String, String)>>,
}

impl TopItems {
    fn new(paths: &[PathBuf], shorts: &[((String, String), PathBuf)]) -> Self {
        let keys = paths
            .iter()
            .filter_map(|path| {
                let plain = arke_core::path::unverbatim(path);
                Some(recycled_key(plain.parent()?, plain.file_name()?))
            })
            .chain(shorts.iter().map(|(short, _)| short.clone()))
            .collect();
        Self {
            keys,
            counted: std::cell::RefCell::default(),
        }
    }

    /// Whether `path` is one of the items, seen finished for the first time.
    fn first_finish(&self, path: &Path) -> bool {
        let plain = arke_core::path::unverbatim(path);
        let (Some(folder), Some(name)) = (plain.parent(), plain.file_name()) else {
            return false;
        };
        let name = name.to_string_lossy().to_lowercase();
        // Cheap name check first: inside a folder deleted for good there can be many thousands.
        if !self.keys.iter().any(|(_, n)| *n == name) {
            return false;
        }
        let key = recycled_key(folder, std::ffi::OsStr::new(&name));
        self.keys.contains(&key) && self.counted.borrow_mut().insert(key)
    }
}

/// The engine finished the item. Success codes include a recycled folder's "don't process
/// children"; skipped and retried items are not done.
fn finished(hr: HRESULT) -> bool {
    use windows::Win32::UI::Shell::{
        COPYENGINE_S_NOT_HANDLED, COPYENGINE_S_PENDING, COPYENGINE_S_USER_IGNORED,
        COPYENGINE_S_USER_RETRY,
    };
    (hr.is_ok()
        && ![
            COPYENGINE_S_USER_IGNORED,
            COPYENGINE_S_USER_RETRY,
            COPYENGINE_S_NOT_HANDLED,
            COPYENGINE_S_PENDING,
        ]
        .contains(&hr))
        || is_gone(hr)
}

/// Item already gone (e.g. a link target deleted earlier in the batch); treated as done.
fn is_gone(hr: HRESULT) -> bool {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    hr == ERROR_FILE_NOT_FOUND.to_hresult() || hr == ERROR_PATH_NOT_FOUND.to_hresult()
}

fn is_cancel(hr: HRESULT) -> bool {
    hr == ERROR_CANCELLED.to_hresult() || hr == COPYENGINE_E_USER_CANCELLED
}

/// Turns the copy engine's per-item failures into reports, by path when it gave one.
fn failures(failed: Vec<(Option<PathBuf>, String, HRESULT)>) -> Vec<ItemFailure> {
    failed
        .into_iter()
        .map(|(path, name, hr)| {
            ItemFailure::new(
                path.unwrap_or_else(|| PathBuf::from(name)),
                arke_core::failure::from_hresult(hr.0),
                message(&windows::core::Error::from(hr)),
            )
            .with_code(hr.0.cast_unsigned())
        })
        .collect()
}

/// Items looked up at most for programs holding them, so a big failed batch reports quickly.
const EXPLAIN_MAX: usize = 3;

#[cfg(test)]
thread_local! {
    /// Times [`explain`] ran on this thread.
    static EXPLAINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn explain_calls() -> usize {
    EXPLAINED.with(std::cell::Cell::get)
}

/// Adds which programs hold the first few items that failed because they were in use, so the
/// report can say "in use by Word (PID 1234)". An "access denied" item that turns out to be held
/// by a program (a running .exe, a file mapped into memory) is reported as in use: closing that
/// program is what fixes it. Background thread.
pub(crate) fn explain(failed: &mut [ItemFailure]) {
    use arke_core::failure::FailReason;
    #[cfg(test)]
    EXPLAINED.with(|calls| calls.set(calls.get() + 1));
    for failure in failed
        .iter_mut()
        .filter(|f| matches!(f.reason, FailReason::InUse | FailReason::AccessDenied))
        .take(EXPLAIN_MAX)
    {
        failure.holders = crate::windows::inuse::holders(&failure.path);
        if !failure.holders.is_empty() {
            failure.reason = FailReason::InUse;
        }
    }
}

thread_local! {
    /// Hide Windows' progress window for the operation on this thread; Arke draws its own.
    static HIDE_PROGRESS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Windows may have to ask whether to delete items for good that don't fit the Recycle Bin
    /// ([`fast_recycle::Limits::take`] couldn't tell). It can only ask in its own progress window:
    /// without one (`FOF_SILENT`) the question reads "An unknown error has occurred", and its
    /// "Try Again" deletes everything for good (#1132). So the engine keeps its window then.
    static WINDOWS_ASKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What the progress sink checks before each item it is about to write ([`guard`]).
struct Guard {
    /// The files the user chose to replace, as they saw them, by
    /// [`arke_core::path::key`]: looked up once per item, so thousands of them cost no
    /// more per item than one (#642).
    replaced: std::collections::HashMap<String, Seen>,
    /// Targets found free so far ([`arke_core::path::key`]). The operation makes them,
    /// so nothing but what it puts there can be inside one yet: items going into one need no
    /// look (one per file in a folder tree copied whole, a network round trip on a share).
    made: std::cell::RefCell<std::collections::HashSet<String>>,
}

impl Guard {
    fn new(replaced: Vec<Seen>) -> Self {
        Self {
            replaced: replaced
                .into_iter()
                .map(|seen| (arke_core::path::key(&seen.path), seen))
                .collect(),
            made: std::cell::RefCell::default(),
        }
    }

    /// The file the user chose to replace at `target`, if any. Past `MAX_PATH` the engine
    /// reports folders by their 8.3 names (#645), which are read back to the long ones.
    fn replaced_at(&self, target: &Path) -> Option<&Seen> {
        use arke_core::path::key as path_key;
        if self.replaced.is_empty() {
            return None;
        }
        self.replaced.get(&path_key(target)).or_else(|| {
            target
                .to_string_lossy()
                .contains('~')
                .then(|| long_form(target))
                .and_then(|long| self.replaced.get(&path_key(&long)))
        })
    }

    /// The target `name` (or the source's own name) in `folder`.
    fn target(source: Option<&Path>, folder: &Path, name: Option<&str>) -> Option<PathBuf> {
        let name = name
            .map(std::ffi::OsStr::new)
            .or_else(|| source.and_then(Path::file_name))?;
        Some(folder.join(name))
    }

    /// Whether the item goes into a folder this operation made: then it is free too, and noted.
    fn inside_made(
        &self,
        source: Option<&Path>,
        folder: Option<&Path>,
        name: Option<&str>,
    ) -> bool {
        use arke_core::path::key as path_key;
        let Some(folder) = folder else {
            return false;
        };
        if !self.made.borrow().contains(&path_key(folder)) {
            return false;
        }
        if let Some(target) = Self::target(source, folder, name) {
            self.made.borrow_mut().insert(path_key(&target));
        }
        true
    }

    /// Notes a target found free (`free` from [`guard`]).
    fn note_free(&self, free: Option<PathBuf>) {
        if let Some(target) = free {
            self.made.borrow_mut().insert(arke_core::path::key(&target));
        }
    }
}

/// Whether an item of a copy or move (or of an operation run as administrator) may be written as
/// `name` (its own when `None`) in `folder`: `Err` with where it would go when something the
/// user didn't choose to replace (`replaced`) has that name now, or when where it goes can't be
/// worked out. The engine asks nothing and would replace it, so the item is refused instead.
/// `Ok` with the target when nothing is there, `Ok(None)` when what is there may be written over.
/// Called by the [`Recorder`](recorder::Recorder) before each item.
fn guard(
    replaced: &[Seen],
    source: Option<&Path>,
    folder: Option<&Path>,
    name: Option<&str>,
) -> Result<Option<PathBuf>, PathBuf> {
    let name = name
        .map(std::ffi::OsStr::new)
        .or_else(|| source.and_then(Path::file_name));
    let (Some(folder), Some(name)) = (folder, name) else {
        return Err(source.map_or_default(Path::to_path_buf));
    };
    let target = folder.join(name);
    // Arke itself may not be allowed to look (a folder only administrators can read): then it
    // can't be told free either.
    let found = match std::fs::symlink_metadata(arke_core::path::verbatim(&target)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(Found::UNKNOWN),
        Ok(meta) => Some(Found {
            is_dir: meta.is_dir(),
            size: meta.len(),
            modified: meta.modified().ok(),
        }),
    };
    if found.is_none() {
        Ok(Some(target))
    } else if SettledOp::may_write(replaced, source, &target, found.as_ref()) {
        Ok(None)
    } else {
        Err(target)
    }
}

#[cfg(test)]
mod mta_worker_tests {
    use super::*;
    use crate::types::{FileOp, OpOutcome};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

    /// A worker that is multithreaded for another reason (a virtual drop reading the other
    /// program's data) can't set up an STA itself (#461).
    #[test]
    fn com_on_a_multithreaded_thread_goes_on_without_owning_it() {
        std::thread::spawn(|| {
            // SAFETY: initializes COM on this test thread, paired below.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.unwrap();
            let com = Com::init().expect("RPC_E_CHANGED_MODE is not a failure");
            assert!(!com.owned);
            drop(com);
            // The thread's own COM is still up: a second guard is still refused the STA mode.
            assert!(!Com::init().unwrap().owned);
            // SAFETY: pairs with the CoInitializeEx above.
            unsafe { CoUninitialize() };
        })
        .join()
        .unwrap();
    }

    /// The copy engine runs on its own STA thread when the caller is multithreaded, and the
    /// moved file arrives.
    #[test]
    fn a_move_from_a_multithreaded_thread_runs_on_its_own_sta_thread() {
        let tmp = crate::windows::long_tempdir("arke-mta-");
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let file = from.join("link.url");
        std::fs::write(&file, "[InternetShortcut]\r\nURL=https://example.com/\r\n").unwrap();
        let dest = to.clone();
        std::thread::spawn(move || {
            // SAFETY: initializes COM on this test thread, paired below.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.unwrap();
            let op = FileOp::Move {
                sources: vec![file],
                dest,
            };
            let result = run_on_sta(|| perform(&op, None, true)).unwrap();
            assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
            // SAFETY: pairs with the CoInitializeEx above.
            unsafe { CoUninitialize() };
        })
        .join()
        .unwrap();
        assert!(to.join("link.url").is_file());
        assert!(!from.join("link.url").exists());
    }
}
