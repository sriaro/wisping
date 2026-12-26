mod acrylic;
mod backups;
mod clean;
mod clean_details;
mod dialog;
mod disk;
#[cfg(test)]
#[expect(clippy::disallowed_methods)]
mod idle_tests;
mod menu;
mod model;
mod motion;
mod overview;
mod paint;
mod programs;
mod registry;
mod rows;
mod scroll;
mod segments;
mod shell;
mod skin;
mod startup;
mod textmotion;
mod toast;
mod tools;

use std::cell::{Cell, RefCell};
use std::ffi::{OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_UNEXPECTED, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_EVENT, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, ClientToScreen, EndPaint, GetClipBox, GetMonitorInfoW, GetStockObject, HBRUSH, HDC, HOLLOW_BRUSH, InvalidateRect,
    IntersectClipRect, RestoreDC, SaveDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow, MONITORINFO, OffsetViewportOrgEx, MonitorFromPoint, NULLREGION, PAINTSTRUCT, RDW_ALLCHILDREN,
    RDW_INVALIDATE, RedrawWindow, ScreenToClient, SetBkMode, SetTextColor, TRANSPARENT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_SETLIMITTEXT, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_ERROR_ICON, TD_WARNING_ICON, TDCBF_NO_BUTTON,
    TDCBF_OK_BUTTON, TDCBF_YES_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_POSITION_RELATIVE_TO_WINDOW, TDF_SIZE_TO_CONTENT,
    TaskDialogIndirect, WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
    GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetCapture, IsWindowEnabled, SetCapture, SetFocus,
    GetKeyState, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F5, VK_F6, VK_HOME, VK_L, VK_LEFT, VK_MENU, VK_NEXT, VK_O, VK_PRIOR, VK_RETURN, VK_RIGHT,
    VK_SPACE, VK_TAB, VK_UP};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, PCWSTR, Result, w};

use crate::engine::cleaner::{CleanTarget, ScanScope};
use crate::engine::{self, diskmap::{self, Analysis, AnalysisResult, Progress, Snapshot}};
use crate::{action_error, backup_actions, clean_run, i18n, maintenance, program_catalog};
use self::backups::{BackupPage, BackupView, DataItem, Item as BackupItem, Tab};
use self::clean::{Cleaner, DetailFrame};
use self::model::{Entry, Model, ROW_LIMIT, View};
use self::motion::{Frame, FrameClock, ThemeFade, Transition};
use self::overview::{CLEAN_CARD, CLEAN_NOW, DISMISS_WARNING, DRIVES, OPEN_DRIVE, Overview, REFRESH_DRIVES,
    REGISTRY_CARD, SCAN_ALL, STARTUP_CARD, TOP_ITEMS};
use self::paint::{ControlBrushes, Fonts, Layout, PaintCtx, Palette, PlacedTile, Surface, rect, scale, size};
use self::programs::ProgramPage;
use self::registry::{Registry, RegistryPage};
use self::rows::{RowAnimation, RowBuffer, RowEntrance, RowGate, RowsIntro};
use self::segments::Segments;
use self::shell::Navigation;
use self::skin::Theme;
use self::startup::{Startup, StartupPage};
use self::tools::{ToolOperation, ToolRow, ToolsPage};

const PATH: u16 = 100;
const BROWSE: u16 = 101;
const SCAN: u16 = 102;
const UP: u16 = 103;
const DISK_ACTIONS: u16 = 104;
const DISK_LOCATIONS: u16 = 105;
const DISK_CACHE: usize = 4;
const DISK_FOLDERS: u16 = 106;
const TABS: u16 = 110;
const ROWS: u16 = 120;
const TIMER: usize = 1;
const OVERVIEW_STATUS_TIMER: usize = 2;
const REST_TIMER: usize = 3;
const REST_AFTER: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
const _: () = {
    let timers = [TIMER, OVERVIEW_STATUS_TIMER, REST_TIMER, shell::BUSY_TIMER, shell::NAV_SETTLE_TIMER];
    let mut pair = 0;
    while pair < timers.len() * timers.len() {
        let (first, second) = (pair / timers.len(), pair % timers.len());
        assert!(first == second || timers[first] != timers[second]);
        pair += 1;
    }
};
const TEXT_SETTINGS: [usize; 5] = [SPI_SETFONTSMOOTHING.0 as usize, SPI_SETFONTSMOOTHINGTYPE.0 as usize,
    SPI_SETFONTSMOOTHINGCONTRAST.0 as usize, SPI_SETFONTSMOOTHINGORIENTATION.0 as usize, SPI_SETCLEARTYPE.0 as usize];
const STYLE: WINDOW_STYLE = WINDOW_STYLE((WS_OVERLAPPEDWINDOW.0 & !WS_SYSMENU.0) | WS_CLIPCHILDREN.0);
const EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(WS_EX_CONTROLPARENT.0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static WINDOW_ERROR: Cell<Option<Error>> = const { Cell::new(None) };
    static LAST_INPUT: Cell<Option<Instant>> = const { Cell::new(None) };
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
    static ACTIVE_SURFACE: Cell<Option<ActiveSurface>> = const { Cell::new(None) };
}

#[derive(Clone, Copy)]
struct ActiveSurface {
    dc: HDC,
    bits: *mut u32,
    width: i32,
    height: i32,
    clip: RECT,
    offset: POINT,
    flushed: bool,
}

struct ActiveSurfaceGuard(Option<ActiveSurface>);

impl ActiveSurfaceGuard {
    fn enter(surface: &mut Surface, offset: POINT, damage: RECT, flushed: bool) -> Self {
        let (dc, bits, width, height) = surface.raw_target();
        let (w, h) = size(damage);
        let clip = RECT {
            left: (damage.left + offset.x).max(0),
            top: (damage.top + offset.y).max(0),
            right: (damage.left + offset.x + w).min(width),
            bottom: (damage.top + offset.y + h).min(height),
        };
        Self(ACTIVE_SURFACE.replace(Some(ActiveSurface { dc, bits, width, height, clip, offset, flushed })))
    }
}

impl Drop for ActiveSurfaceGuard {
    fn drop(&mut self) { ACTIVE_SURFACE.set(self.0); }
}

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn set_text(hwnd: HWND, value: &str) {
    if window_wide(hwnd).into_iter().eq(value.encode_utf16()) { return; }
    unsafe { let _ = SetWindowTextW(hwnd, PCWSTR(wide(value).as_ptr())); }
    invalidate(hwnd);
}
#[expect(clippy::disallowed_methods)]
fn arm_timer(hwnd: HWND, id: usize, wait: Duration) -> bool {
    let wait = if cfg!(test) { wait.min(REST_AFTER) } else { wait };
    unsafe { SetTimer(Some(hwnd), id, wait.as_millis() as u32, None) != 0 }
}

#[expect(clippy::disallowed_methods)]
fn wait_for_input(handles: &[HANDLE], wait: u32) -> WAIT_EVENT {
    let wait = if cfg!(test) && wait != INFINITE { wait.min(REST_AFTER.as_millis() as u32) } else { wait };
    unsafe { MsgWaitForMultipleObjectsEx(Some(handles), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
}

fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize { unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))).0 } }
fn invalidate(hwnd: HWND) { unsafe { let _ = InvalidateRect(Some(hwnd), None, false); } }
fn invalidate_area(hwnd: HWND, area: RECT) { unsafe { let _ = InvalidateRect(Some(hwnd), Some(&area), false); } }
fn window_wide(hwnd: HWND) -> Vec<u16> {
    let mut text = vec![0u16; unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1];
    let n = unsafe { GetWindowTextW(hwnd, &mut text) }.max(0) as usize;
    text.truncate(n);
    text
}

fn move_control(hwnd: HWND, bounds: RECT) {
    let bounds = motion::place_control(hwnd, bounds);
    if let Ok(parent) = unsafe { GetParent(hwnd) } {
        let mut current = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut current) }.is_ok() {
            let mut tl = POINT { x: current.left, y: current.top };
            let mut br = POINT { x: current.right, y: current.bottom };
            if unsafe { ScreenToClient(parent, &mut tl).as_bool() && ScreenToClient(parent, &mut br).as_bool() }
                && (RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y }) == bounds
            {
                return;
            }
        }
    }
    let (w, h) = size(bounds);
    unsafe { let _ = MoveWindow(hwnd, bounds.left, bounds.top, w, h, true); }
}

fn child(parent: HWND, id: u16, class: PCWSTR, caption: PCWSTR, style: u32, edge: bool) -> Result<HWND> {
    let hwnd = unsafe {
        CreateWindowExW(
            if edge { WS_EX_CLIENTEDGE } else { Default::default() },
            class, caption, WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
            0, 0, 0, 0, Some(parent), Some(HMENU(usize::from(id) as *mut c_void)), None, None,
        )
    }?;
    motion::track_control(hwnd, id);
    Ok(hwnd)
}

struct DiskExtras {
    locations: Segments,
    views: Segments,
    details: [HWND; 4],
    ancestors: [HWND; 4],
    crumbs: Vec<(u32, String)>,
    back: HWND,
    places: Vec<(String, PathBuf)>,
    arranged: Cell<Option<disk::Bounds>>,
    detail_metrics: Cell<disk::DetailMetrics>,
    path_before_edit: Option<PathBuf>,
    narrow_details: bool,
}

struct Controls {
    path: HWND,
    browse: HWND,
    scan: HWND,
    up: HWND,
    actions: HWND,
    locations: HWND,
    folders: HWND,
    tabs: [HWND; 4],
    rows: HWND,
    extras: DiskExtras,
}

impl Controls {
    fn new(hwnd: HWND) -> Result<Self> {
        let button = |id| shell::owner_button(hwnd, id);
        let path = child(hwnd, PATH, w!("EDIT"), w!(""), WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, false)?;
        let (locations, browse, scan, up, actions, folders) = (
            button(DISK_LOCATIONS)?, button(BROWSE)?, button(SCAN)?, button(UP)?, button(DISK_ACTIONS)?, button(DISK_FOLDERS)?,
        );
        let tabs = shell::owner_buttons(hwnd, TABS)?;
        let rows = child(hwnd, ROWS, w!("LISTBOX"), w!(""),
            WS_GROUP.0 | WS_TABSTOP.0 | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32, false)?;
        shell::track_row_hover(rows)?;
        let quick = shell::owner_buttons::<4>(hwnd, disk::QUICK_LOCATION)?;
        let details = shell::owner_buttons(hwnd, disk::OPEN)?;
        let ancestors = shell::owner_buttons(hwnd, disk::CRUMB_FIRST)?;
        let extras = DiskExtras {
            locations: Segments::new(hwnd, quick, None), views: Segments::new(hwnd, tabs, Some(0)),
            details, ancestors, crumbs: Vec::new(), back: button(disk::BACK)?, places: Vec::new(),
            arranged: Cell::new(None), detail_metrics: Cell::default(), path_before_edit: None, narrow_details: false,
        };
        send(path, EM_SETLIMITTEXT, 32760, 0);
        let controls = Self { path, browse, scan, up, actions, locations, folders, tabs, rows, extras };
        controls.translate();
        Ok(controls)
    }

    fn translate(&self) {
        for (control, key) in [(self.browse, "native.disk.browse"), (self.up, "native.disk.up"),
            (self.actions, "native.disk.actions"), (self.locations, "native.disk.locations"), (self.folders, "native.disk.folders")] {
            set_text(control, i18n::get_ref(key));
        }
        for (control, view) in self.tabs.into_iter().zip(View::ALL) { set_text(control, i18n::get_ref(view.label())); }
        for (control, key) in self.extras.details.into_iter().zip(["disk.open", "disk.reveal", "native.disk.show.owner", "native.disk.show.copies"]) {
            set_text(control, i18n::get_ref(key));
        }
    }

    fn refresh_locations(&mut self) {
        self.extras.places = maintenance::disk_locations();
        for (control, (name, _)) in self.extras.locations.controls().zip(&self.extras.places) { set_text(control, name); }
        let path = self.path();
        if path.as_os_str().is_empty() && let Some((_, default)) = self.extras.places.first() { self.set_path(default); }
        else { self.mark_location(&path); }
    }

    fn mark_location(&self, path: &std::path::Path) {
        self.extras.locations.synchronize(self.extras.places.iter().position(|(_, entry)| entry == path));
    }

    fn bounds(&self, layout: &Layout, model: &Model) -> disk::Bounds {
        disk::Bounds::new(layout, model, self.extras.crumbs.len(), self.extras.path_before_edit.is_some(),
            self.extras.narrow_details, self.extras.detail_metrics.get())
    }

    fn font(&self, fonts: &Fonts) {
        shell::set_list_font([self.path, self.browse, self.scan, self.up, self.rows, self.actions, self.locations, self.folders].into_iter().chain(self.tabs), self.rows, fonts, 52);
    }

    fn layout(&self, layout: &Layout, model: &Model, fonts: &Fonts, busy: bool) {
        let width = disk::Bounds::details_width(layout, self.extras.narrow_details);
        self.extras.detail_metrics.set(disk::DetailMetrics::measure(width, model, &self.extras.crumbs, fonts, busy));
        let b = self.bounds(layout, model);
        self.extras.locations.layout(b.quick_band, layout.dpi, self.extras.places.len());
        self.extras.views.layout(b.tab_band, layout.dpi, View::ALL.len());
        self.extras.views.synchronize(Some(model.view as usize));
        if self.extras.arranged.replace(Some(b)) == Some(b) { return; }
        for (control, area) in [(self.path, b.path), (self.browse, b.browse), (self.scan, b.scan),
            (self.up, b.up), (self.folders, b.folder), (self.rows, b.rows), (self.actions, b.actions),
            (self.locations, b.location), (self.extras.back, b.back)]
            .into_iter().chain(self.extras.ancestors.into_iter().zip(b.ancestors)).chain(self.extras.details.into_iter().zip([b.open, b.reveal, b.owner, b.copies]))
        {
            move_control(control, area);
        }
        disk::clip_rows(self.rows, b.rows, layout.dpi);
    }

    fn detail_labels(&self) -> Option<[RECT; 2]> {
        self.extras.arranged.get().and_then(|b| (size(b.details).0 > 0 && size(b.details).1 > 0).then_some(b.detail_labels))
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(OsString::from_wide(&window_wide(self.path)))
    }

    fn set_path(&self, path: &std::path::Path) {
        set_text(self.path, &path.to_string_lossy());
        self.mark_location(path);
    }

    fn show(&self, visible: bool, model: &Model) {
        for control in [self.scan, self.locations] { show_control(control, visible); }
        let editing = self.extras.path_before_edit.is_some();
        for control in [self.path, self.browse] { show_control(control, visible && editing); }
        let arranged = self.extras.arranged.get();
        let show_list = arranged.is_some_and(|bounds| size(bounds.tab_band).0 > 0);
        let rows_fit = arranged.is_some_and(|bounds| size(bounds.rows).1 > 0);
        let has_tree = visible && model.tree().is_some();
        for (control, on) in [(self.up, has_tree), (self.actions, has_tree), (self.folders, has_tree),
            (self.rows, visible && show_list && rows_fit && !model.rows.is_empty()),
            (self.extras.back, visible && show_list && model.list_back().is_some())]
        {
            show_control(control, on);
        }
        if let Some(back) = model.list_back() { set_text(self.extras.back, back); }
        self.extras.locations.show(visible);
        self.extras.views.show(visible && show_list);
        for (index, button) in self.extras.ancestors.into_iter().enumerate() { show_control(button, visible && index < self.extras.crumbs.len()); }
        let selected = (visible && show_list).then_some(model.selection_info.as_ref()).flatten();
        for (button, shown) in self.extras.details.into_iter().zip([selected.is_some_and(|s| s.directory), selected.is_some(),
            selected.is_some_and(|s| !s.owner.is_empty()), selected.is_some_and(|s| !s.copies.is_empty())])
        {
            show_control(button, shown);
        }
    }

    fn owns_item(&self, item: &DRAWITEMSTRUCT) -> bool {
        matches!(item.CtlID as u16, BROWSE..=DISK_FOLDERS | TABS..=113 | ROWS..=disk::CRUMB_LAST)
    }

    fn button(&self, target: HWND) -> bool {
        [self.browse, self.scan, self.up, self.actions, self.locations, self.folders, self.extras.back]
            .into_iter().chain(self.tabs).chain(self.extras.locations.controls()).chain(self.extras.details).chain(self.extras.ancestors).any(|button| button == target)
    }
}

fn show_control(control: HWND, visible: bool) {
    motion::show_control(control, visible);
    unsafe { let _ = ShowWindow(control, if visible { SW_SHOWNA } else { SW_HIDE }); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page { Overview, Clean, Disk, Startup, Registry, Programs, Tools, Backups }

#[derive(Clone, Copy)]
enum ItemPaint {
    Control,
    ScrolledList,
    BufferedList,
    EnteringRow(rows::RowPose),
}

impl Page {
    const ALL: [Self; 8] = [Self::Overview, Self::Clean, Self::Disk, Self::Programs, Self::Startup, Self::Registry, Self::Tools, Self::Backups];
    fn from_saved(index: Option<i32>) -> Self {
        index.and_then(|i| Self::SAVED_ORDER.get(i as usize)).copied().unwrap_or(Self::Overview)
    }

    const SAVED_ORDER: [Self; 8] = [Self::Overview, Self::Clean, Self::Registry, Self::Startup, Self::Programs, Self::Disk, Self::Tools, Self::Backups];

    fn label(self) -> &'static str {
        ["nav.home", "nav.clean", "nav.disk", "nav.startup", "nav.registry", "nav.uninstall", "nav.tools", "nav.backups"][self as usize]
    }
}

enum JobKind {
    Scan(Arc<Progress>),
    Analysis(View, Arc<AtomicBool>, Option<u32>),
    Drives(Arc<AtomicBool>),
    CleanScan,
    CleanApply,
    CleanDetails(usize, Arc<AtomicBool>),
    ManagedRead,
    ManagedWrite,
    ToolWrite(&'static str),
}

impl JobKind {
    fn cancel_flag(&self) -> Option<&AtomicBool> {
        match self {
            Self::Scan(progress) => Some(&progress.cancel),
            Self::Analysis(_, cancel, _) | Self::Drives(cancel) | Self::CleanDetails(_, cancel) => Some(cancel),
            Self::CleanScan | Self::CleanApply | Self::ManagedRead | Self::ManagedWrite | Self::ToolWrite(_) => None,
        }
    }
}

enum Completed {
    Scan(io::Result<Option<Snapshot>>),
    Analysis(Option<AnalysisResult>),
    Drives(Vec<engine::drives::Drive>),
    CleanScan(CleanScan),
    CleanApply(Vec<engine::cleaner::CleanTarget>, clean_run::Outcome, Vec<engine::drives::Drive>),
    CleanDetails(engine::cleaner::DetailResult),
    StartupScan(engine::startup::StartupList),
    StartupToggle(engine::startup::StartupEntry, io::Result<()>),
    StartupRemove(io::Result<maintenance::StartupRemoval>),
    RegistryScan(Vec<engine::registry::RegIssue>),
    RegistryApply(io::Result<maintenance::Repair>),
    ProgramScan(Vec<program_catalog::Row>),
    ProgramLaunch(String, io::Result<()>),
    Tools(Vec<ToolRow>, Option<Notice>, bool),
    BackupScan(BackupPage, Option<Notice>, bool),
    LogStarted(usize, bool, Notice),
    BackupPrepared(Tab, io::Result<backup_actions::Prepared>),
}

type Notice = std::result::Result<String, String>;

enum Followup {
    Backup(Tab, backup_actions::Prepared),
    Clean(Page, clean_run::Confirmation),
    Manage(ManagedAction),
    ExitUnsaved(String),
    Restart(String),
}

enum ManagedAction {
    Remove(Box<engine::startup::StartupEntry>),
    Repair { old: Vec<engine::registry::RegIssue>, chosen: Vec<engine::registry::RegIssue> },
    Uninstall(engine::programs::Program),
    Reset(&'static str),
}

impl Followup {
    fn prompt(&self) -> Option<dialog::Prompt> {
        let (title, text, accept, danger) = match self {
            Self::Backup(_, prepared) => {
                let (title, text, accept) = prepared.prompt()?;
                (title, text, accept, !prepared.restores_startup())
            }
            Self::Clean(_, confirmation) => (i18n::get("confirm.clean.title"), confirmation.prompt.clone(), "confirm.clean.ok", false),
            Self::Manage(ManagedAction::Remove(entry)) => (i18n::fmt("confirm.delete.title", &[&clean_run::ltr(&entry.name)]), maintenance::backup_prompt(i18n::get(&format!("confirm.delete.text.{}", entry.kind.group()))), "confirm.delete.ok", true),
            Self::Manage(ManagedAction::Repair { chosen, .. }) => {
                let (title, text, risky) = maintenance::repair_prompt(chosen);
                (title, text, "confirm.fix.ok", risky)
            }
            Self::Manage(ManagedAction::Uninstall(program)) => (i18n::fmt("uninst.confirm.title", &[&clean_run::ltr(&program.name)]),
                i18n::fmt("uninst.confirm.text", &[&clean_run::ltr(&program.command)]), "uninst.btn", true),
            Self::Manage(ManagedAction::Reset(id)) => (i18n::get(&format!("tools.{id}.confirm.title")),
                maintenance::backup_prompt(i18n::get(&format!("tools.{id}.confirm.text"))), "tools.btn", true),
            Self::ExitUnsaved(reason) => (i18n::get("settings.exit.title"), i18n::fmt("settings.exit.text", &[reason]), "settings.exit.accept", true),
            Self::Restart(status) => (i18n::get("tools.restart.title"), i18n::fmt("tools.restart.text", &[status]), "tools.restart.btn", true),
        };
        Some(dialog::Prompt::confirmation(title, text, accept, danger))
    }
}

struct CleanScan {
    confirm: bool,
    targets: Option<Vec<engine::cleaner::CleanTarget>>,
    startup: Option<engine::startup::StartupList>,
    registry: Option<Vec<engine::registry::RegIssue>>,
    drives: Option<Vec<engine::drives::Drive>>,
    failed: bool,
}

struct Job {
    kind: JobKind,
    rx: Receiver<Completed>,
}

#[derive(Clone)]
struct WorkerEvent(Arc<OwnedHandle>);

impl WorkerEvent {
    fn new() -> Result<Self> {
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null())? };
        Ok(Self(Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) })))
    }

    fn signal(&self) {
        unsafe { let _ = SetEvent(HANDLE(self.0.as_raw_handle())); }
    }

    fn spawn<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> io::Result<Receiver<T>> {
        let (tx, rx) = mpsc::channel();
        let event = self.clone();
        std::thread::Builder::new().name("wisping-work".into()).spawn(move || {
            #[cfg(test)]
            drop(engine::lock::LockExt::locked(&idle_tests::WORK));
            if let Ok(result) = catch_unwind(AssertUnwindSafe(work)) { let _ = tx.send(result); }
            drop(tx);
            event.signal();
        })?;
        Ok(rx)
    }
}

struct MainWindow(HWND);

impl Drop for MainWindow {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            unsafe { let _ = DestroyWindow(self.0); }
        }
    }
}

struct App {
    hwnd: HWND,
    controls: Controls,
    navigation: Navigation,
    overview: Overview,
    cleaner: Cleaner,
    backup_view: BackupView,
    startup_page: StartupPage,
    startup: Startup,
    startup_preload: Option<Receiver<engine::startup::StartupList>>,
    delivery_scan: Option<Receiver<CleanTarget>>,
    registry_page: RegistryPage,
    registry: Registry,
    program_page: ProgramPage,
    programs: program_catalog::Catalog,
    program_status: String,
    tools_page: ToolsPage,
    tools: Vec<ToolRow>,
    backups: BackupPage,
    toast: toast::Toast,
    dialog: dialog::Dialog<Followup>,
    pending_error: Option<String>,
    pending_notice: Option<(String, String)>,
    followup: Option<Followup>,
    page: Page,
    model: Model,
    disk_cache: Vec<Model>,
    layout: Layout,
    fonts: Fonts,
    palette: Palette,
    brushes: ControlBrushes,
    dark: bool,
    caption_dark: bool,
    theme_night: f32,
    theme_fade: Option<ThemeFade>,
    animation_enabled: bool,
    animation_epoch: Instant,
    transition: Option<Transition>,
    page_alpha: u8,
    visible_rows: Option<HWND>,
    page_rows: RowEntrance,
    row_intro: Option<RowsIntro>,
    list_entrance: Option<RowAnimation>,
    list_group_dirty: bool,
    painted_list_group: Option<(Page, RECT)>,
    row_buffer: RowBuffer,
    tiles: Vec<PlacedTile>,
    tracking_mouse: bool,
    disk_detail_motion: RefCell<rows::RowMarquees>,
    surface: Option<Surface>,
    acrylic_enabled: Cell<bool>,
    acrylic_failed: Cell<bool>,
    acrylic_edits: bool,
    rested: Cell<bool>,
    acrylic_frame: acrylic::PaintBuffer,
    acrylic_control: acrylic::PaintBuffer,
    backdrop_acrylic: bool,
    backdrop_dirty: bool,
    backdrop: Option<Surface>,
    disk_map: disk::MapCache,
    tile_feedback: disk::TileFeedback,
    tile_press: disk::TilePress,
    map_intro: Option<motion::Spring>,
    map_intro_scratch: paint::Scratch,
    list_layer: Option<skin::BackdropLayer>,
    base_dirty: bool,
    painted_loading: bool,
    worker_event: WorkerEvent,
    job: Option<Job>,
    disk_job: Option<Job>,
}

impl App {
    fn new(hwnd: HWND) -> Result<Self> {
        textmotion::attach(hwnd);
        let dpi = window_dpi(hwnd);
        let navigation = Navigation::new(hwnd, dpi)?;
        let overview = Overview::new(hwnd)?;
        let cleaner = Cleaner::new(hwnd)?;
        let backup_view = BackupView::new(hwnd)?;
        let program_page = ProgramPage::new(hwnd)?;
        let startup_page = StartupPage::new(hwnd)?;
        let registry_page = RegistryPage::new(hwnd)?;
        let tools_page = ToolsPage::new(hwnd)?;
        let controls = Controls::new(hwnd)?;
        let acrylic_edits = acrylic::attach_edit(controls.path) && acrylic::attach_edit(program_page.search);
        let fonts = Fonts::new(dpi);
        let dark = engine::settings::dark();
        let palette = Palette::current(dark);
        let brushes = ControlBrushes::new(&palette);
        let mut app = Self {
            hwnd, controls, navigation, overview, cleaner, backup_view, startup_page, startup: Startup::default(), startup_preload: None, delivery_scan: None,
            registry_page, registry: Registry::default(),
            program_page, programs: program_catalog::Catalog::default(), program_status: String::new(),
            tools_page, tools: Vec::new(), backups: BackupPage::default(), toast: toast::Toast::default(), dialog: dialog::Dialog::default(), pending_error: None, pending_notice: None, followup: None,
            page: Page::Overview, model: Model::default(), disk_cache: Vec::new(), layout: Layout::new(0, 0, dpi),
            fonts, palette, brushes, dark, caption_dark: dark, theme_night: f32::from(dark), theme_fade: None, animation_enabled: motion::enabled(), animation_epoch: Instant::now(), transition: None, page_alpha: 255, visible_rows: None, page_rows: RowEntrance::settled(), row_intro: None, list_entrance: None, list_group_dirty: false, painted_list_group: None, row_buffer: RowBuffer::default(), tiles: Vec::new(), tracking_mouse: false, disk_detail_motion: RefCell::default(), surface: None, backdrop: None, disk_map: disk::MapCache::default(), tile_feedback: disk::TileFeedback::default(),
            tile_press: disk::TilePress::default(), map_intro: None, map_intro_scratch: paint::Scratch::default(), list_layer: None, acrylic_enabled: Cell::new(false),
            acrylic_failed: Cell::new(false), acrylic_edits,
            acrylic_frame: acrylic::PaintBuffer::default(), acrylic_control: acrylic::PaintBuffer::default(), rested: Cell::new(true),
            backdrop_acrylic: false, backdrop_dirty: false,
            base_dirty: true,
            painted_loading: false,
            worker_event: WorkerEvent::new()?, job: None, disk_job: None,
        };
        app.update_fonts(dpi);
        app.resize(dpi);
        app.show_controls();
        app.sync_controls();
        Ok(app)
    }

    fn animates(&self) -> bool { self.animation_enabled && !self.palette.high_contrast }
    fn disk_idle(&self) -> bool { self.page == Page::Disk && self.disk_job.is_none() }
    fn page_idle(&self, page: Page) -> bool { self.page == page && self.job.is_none() && self.followup.is_none() }
    fn set_error(&mut self, error: &io::Error) { self.pending_error = Some(action_error::error_text(error)); }
    fn report_notice(&mut self, notice: Option<Notice>) {
        match notice {
            Some(Ok(text)) => self.report_result(text),
            Some(Err(error)) => self.pending_error = Some(error),
            None => {}
        }
    }
    fn mark_dirty(&mut self) { self.base_dirty = true; self.redraw(); }

    fn resize(&mut self, dpi: u32) {
        let mut client = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut client) }.is_err() { return; }
        let (w, h) = size(client);
        if w <= 0 || h <= 0 { return; }
        if (w, h, dpi) != (self.layout.width, self.layout.height, self.layout.dpi) {
            self.finish_page_animation(true);
            self.settle_page_rows();
            if !DRAGGING.get() { paint::release_scratch(); }
        }
        if dpi != self.fonts.dpi {
            self.update_fonts(dpi);
            self.backdrop = None;
        }
        self.layout = Layout::new(w, h, dpi);
        self.measure_page_header();
        self.controls.layout(&self.layout, &self.model, &self.fonts, self.disk_job.is_some());
        self.controls.show(self.page == Page::Disk, &self.model);
        self.overview.layout(&self.layout, &self.fonts);
        self.overview.show(self.page == Page::Overview);
        self.navigation.layout(&self.layout, self.cleaner.admin);
        self.cleaner.layout(&self.layout, &self.fonts);
        self.backup_view.layout(&self.layout);
        self.program_page.layout(&self.layout);
        self.startup_page.layout(&self.layout);
        self.registry_page.layout(&self.layout);
        self.tools_page.layout(&self.layout);
        self.reflow_map();
        self.redraw();
    }

    fn measure_page_header(&mut self) {
        let owned;
        let subtitle = match self.page {
            Page::Overview => i18n::get_ref("home.sub"),
            Page::Clean => i18n::get_ref("clean.sub"),
            Page::Disk => "",
            Page::Programs => i18n::get_ref("uninst.sub"),
            Page::Startup => { owned = self.startup.subtitle(); &owned }
            Page::Registry => i18n::get_ref("reg.sub"),
            Page::Tools => i18n::get_ref("tools.sub"),
            Page::Backups => { owned = self.backups.subtitle(); &owned }
        };
        self.layout.measure_header(&self.fonts, subtitle);
    }

    fn update_fonts(&mut self, dpi: u32) {
        if dpi != self.fonts.dpi { self.fonts = Fonts::new(dpi); }
        let f = &self.fonts;
        self.controls.font(f);
        self.overview.font(f);
        self.cleaner.font(f);
        self.backup_view.font(f);
        self.program_page.font(f);
        self.startup_page.font(f);
        self.registry_page.font(f);
        self.tools_page.font(f);
        self.navigation.font(dpi);
        self.disk_map.invalidate_layout();
    }

    fn remember_window(&self) {
        use engine::settings::{self, WindowState};
        if !settings::remember_on() { return; }
        let dpi = window_dpi(self.hwnd);
        let mut normal = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if unsafe { GetWindowPlacement(self.hwnd, &mut normal) }.is_err() { return; }
        let (outer_w, outer_h) = size(normal.rcNormalPosition);
        let to_logical = |pixels| ((i64::from(pixels) * 96 + i64::from(dpi / 2)) / i64::from(dpi)) as i32;
        let width = to_logical(outer_w).clamp(paint::APP_MIN_WIDTH, 16000);
        let height = to_logical(outer_h).clamp(paint::APP_MIN_HEIGHT, 16000);
        let page = Page::SAVED_ORDER.iter().position(|&p| p == self.page).unwrap() as i32;
        settings::save_state(WindowState { page, width, height });
    }

    fn scanning_overview(&self) -> bool {
        self.page == Page::Overview && self.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::CleanScan))
    }

    fn loading(&self) -> bool {
        match self.page {
            Page::Overview => self.scanning_overview(),
            Page::Programs => self.program_page.is_empty() && !self.programs.loaded && self.job.is_some(),
            Page::Startup => self.startup_page.is_empty() && !self.startup.loaded && (self.startup_preload.is_some() || self.job.is_some()),
            Page::Registry => self.registry_page.is_empty() && self.job.is_some(),
            Page::Clean | Page::Disk | Page::Tools | Page::Backups => false,
        }
    }

    fn cleaning_page(&self) -> bool {
        self.page == Page::Clean && self.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::CleanApply | JobKind::CleanScan))
    }

    fn animate_progress(&self) {
        if self.scanning_overview() {
            if let Some(area) = self.overview.motion_bounds() { self.invalidate_page_area(area); }
        } else if self.cleaning_page() {
            self.invalidate_page_area(self.cleaner.progress_area(&self.layout));
        } else if self.page == Page::Disk && self.disk_job.is_some() {
            self.invalidate_page_area(self.controls.bounds(&self.layout, &self.model).progress);
        } else if self.page == Page::Backups && self.job.is_some() {
            self.invalidate_backup_progress();
        } else if self.job.is_some() {
            let area = match self.page {
                Page::Programs => programs::Bounds::new(&self.layout).progress,
                Page::Startup => startup::Bounds::new(&self.layout).progress,
                Page::Registry => registry::Bounds::new(&self.layout).progress,
                _ => return,
            };
            self.invalidate_page_area(area);
        }
    }

    fn motion_active(&self) -> bool {
        if unsafe { IsIconic(self.hwnd) }.as_bool() { return false; }
        if motion::tweening() { return true; }
        if !self.animates() { return false; }
        self.theme_fade.is_some() || self.transition.is_some() || self.row_intro.is_some() || self.list_entrance.is_some() || self.scanning_overview() || self.cleaning_page()
            || self.page == Page::Clean && (self.cleaner.details_moving() || self.cleaner.status_animating())
            || self.status_marquee().is_some_and(|(motion, _)| motion.borrow().active())
            || self.visible_rows.is_some_and(shell::row_motion_active)
            || self.page == Page::Overview && (self.overview.top_animating() || self.overview.status_animating())
            || self.page == Page::Disk && (self.disk_job.is_some() || self.disk_detail_motion.borrow().active() || self.tile_feedback.active() || self.map_intro.is_some())
            || matches!(self.page, Page::Startup | Page::Registry | Page::Programs | Page::Backups) && self.job.is_some()
    }

    fn requested_page(&self) -> Page { self.transition.as_ref().map_or(self.page, Transition::target) }

    fn sync_navigation(&self) {
        self.navigation.sync(self.requested_page(), self.job.is_none());
        shell::restore_focus(self.hwnd);
    }
    fn request_page(&mut self, page: Page) {
        if self.job.is_some() || self.clean_modal() { return; }
        if page == self.requested_page() { return; }
        if !self.animates() || self.backdrop.is_none() || self.surface.is_none() {
            self.finish_page_animation(false);
            self.change_page(page);
            return;
        }
        let now = Instant::now();
        if let Some(transition) = &mut self.transition { transition.request(page, self.page, now); }
        else if page != self.page { self.transition = Some(Transition::new(page, now)); }
        self.update_row_gate(now);
        self.sync_navigation();
    }

    fn finish_page_animation(&mut self, commit: bool) {
        let Some(transition) = self.transition.take() else { return; };
        self.update_page_alpha(255);
        self.set_page_offset(0);
        if commit { self.change_page(transition.target()); }
        self.update_row_gate(Instant::now());
        self.sync_navigation();
    }

    fn set_page_offset(&self, offset: i32) -> bool {
        if offset == motion::offset() { return true; }
        let moved = motion::set_offset(self.hwnd, offset);
        invalidate_area(self.hwnd, motion::page_area(&self.layout));
        motion::invalidate_page_controls();
        moved
    }

    fn invalidate_page_area(&self, area: RECT) {
        invalidate_area(self.hwnd, motion::translated(area, motion::offset()));
    }

    fn row_list(&self) -> Option<HWND> {
        let id = match self.page {
            Page::Overview => DRIVES,
            Page::Clean if self.clean_modal() => clean::DETAIL_LIST,
            Page::Clean => clean::LIST,
            Page::Disk => ROWS,
            Page::Programs => programs::LIST,
            Page::Startup => startup::LIST,
            Page::Registry => registry::LIST,
            Page::Tools => tools::LIST,
            Page::Backups => backups::LIST,
        };
        let list = unsafe { GetDlgItem(Some(self.hwnd), i32::from(id)) }.ok()?;
        (unsafe { IsWindowVisible(list) }.as_bool() && send(list, LB_GETCOUNT, 0, 0) > 0).then_some(list)
    }

    fn row_gate(&self) -> RowGate {
        RowGate::new(self.transition.as_ref().is_none_or(Transition::revealing), self.quiet())
    }

    fn update_row_gate(&mut self, now: Instant) {
        let gate = self.row_gate();
        self.page_rows.update(now, gate);
        self.advance_list_entrance(now, gate);
        if self.quiet() { self.cleaner.clear_status_motion(); }
        if let Some(rows) = &mut self.row_intro { rows.update(now, gate); }
        if self.page == Page::Overview { self.overview.update_top_gate(now, gate); }
    }

    fn observe_rows(&mut self) {
        let list = self.row_list();
        if self.visible_rows != list {
            self.settle_rows();
            self.visible_rows = list;
            if self.animates() {
                self.begin_list_rows(RowAnimation::appeared(Instant::now(), self.row_gate()));
            }
        }
    }

    fn animate_list_change(&mut self) {
        self.settle_rows();
        self.visible_rows = self.row_list();
        if self.animates() && self.visible_rows.is_some() {
            self.begin_list_rows(RowAnimation::appeared(Instant::now(), self.row_gate()));
        }
    }

    fn begin_list_rows(&mut self, animation: Option<RowAnimation>) {
        self.row_buffer.clear_sprites();
        let previous = self.list_opacity();
        self.list_entrance = animation.as_ref()
            .filter(|_| self.visible_rows.is_some() && self.list_group_area().is_some()).cloned();
        if previous != self.list_opacity() { self.repaint_list_group(); }
        self.row_intro = self.visible_rows.zip(animation)
            .and_then(|(list, animation)| RowsIntro::new(list, animation));
        if let Some(rows) = &self.row_intro { invalidate(rows.list()); }
    }

    fn list_opacity(&self) -> u8 {
        self.list_entrance.as_ref().map_or(255, RowAnimation::first_opacity)
    }

    fn advance_list_entrance(&mut self, now: Instant, gate: RowGate) {
        let Some(intro) = &mut self.list_entrance else { return; };
        let previous = intro.first_opacity();
        intro.advance(now, gate);
        let opacity = intro.first_opacity();
        if opacity == 255 { self.list_entrance = None; }
        if opacity != previous { self.repaint_list_group(); }
    }

    fn repaint_list_group(&mut self) {
        self.list_group_dirty = true;
        if let Some(panel) = self.list_group_area() {
            let pad = scale(23, self.layout.dpi);
            let (width, height) = size(panel);
            self.invalidate_page_area(rect(panel.left - pad, panel.top - pad, width + pad * 2, height + pad * 2));
        }
        if let Some(list) = self.visible_rows { invalidate(list); }
    }

    fn settle_rows(&mut self) {
        self.row_buffer.clear_sprites();
        if let Some(rows) = self.row_intro.take() { invalidate(rows.list()); }
    }

    fn top_pointer(&mut self, pointer: Option<POINT>) {
        if self.page == Page::Overview {
            let animate = self.animates();
            self.overview.hover_top(pointer, &self.fonts, Instant::now(), animate);
        }
    }

    fn status_marquee(&self) -> Option<(&RefCell<rows::RowMarquees>, RECT)> {
        let busy = self.job.is_some();
        match self.page {
            Page::Startup => {
                let b = startup::Bounds::new(&self.layout);
                Some((&self.startup_page.status_motion, shell::footer_status(b.footer, b.status, busy)))
            }
            Page::Registry => {
                let b = registry::Bounds::new(&self.layout);
                Some((&self.registry_page.status_motion, shell::footer_status(b.footer, b.status, busy)))
            }
            _ => None,
        }
    }

    fn clear_row_marquees(&mut self) {
        *self.disk_detail_motion.get_mut() = rows::RowMarquees::default();
        self.cleaner.clear_status_motion();
        self.startup_page.clear_status_motion();
        self.registry_page.clear_motion();
        if let Some(list) = self.visible_rows { shell::clear_row_motion(list); }
    }

    fn settle_page_rows(&mut self) {
        self.settle_rows();
        if self.list_entrance.take().is_some() { self.repaint_list_group(); }
        self.clear_row_marquees();
        self.overview.settle_top();
    }

    fn settle_row_input(&mut self, target: HWND) {
        if self.row_intro.as_ref().is_some_and(|rows| rows.list() == target) { self.settle_rows(); }
    }

    fn row_input_y(&self, list: HWND, index: usize, y: i32, dpi: u32) -> Option<i32> {
        self.row_intro.as_ref().map_or(Some(y), |rows| rows.input_y(list, index, y, dpi))
    }

    fn animate_frame(&mut self, now: Instant) {
        let mut quiet_ended = false;
        if let Some(fade) = self.theme_fade {
            self.set_night(fade.sample(now));
            if !fade.quiet(now) {
                self.theme_fade = None;
                quiet_ended = true;
            }
        }
        if quiet_ended { self.sync_navigation(); }
        motion::advance_tweens(now);
        if !self.animates() { return; }
        self.advance_clean_details(now, true);
        if let Some(frame) = self.transition.as_mut().map(|transition| transition.next(now)) {
            match frame {
                Frame::Done => self.finish_page_animation(false),
                Frame::Fade(pose) | Frame::Change(_, pose) => {
                    let ok = self.set_page_offset(pose.offset(self.layout.dpi))
                        && { self.update_page_alpha(255 - pose.alpha()); self.backdrop.is_some() };
                    if !ok {
                        self.finish_page_animation(true);
                    } else if let Frame::Change(target, _) = frame {
                        if self.page == target {
                            self.settle_page_rows();
                            self.redraw();
                        } else {
                            self.change_page(target);
                        }
                        if self.page == target {
                            self.page_rows.reset(now, self.row_gate());
                            if self.animates() {
                                if self.page == Page::Disk { motion::seed_rows(self.controls.rows, 6, self.model.rows.len(), 0.0); }
                                self.begin_list_rows(Some(RowAnimation::new(self.page_rows)));
                                if self.page == Page::Overview {
                                    self.overview.begin_top(Some(RowAnimation::new(self.page_rows)), self.layout.dpi);
                                    self.overview.grow_drives();
                                }
                            }
                        } else {
                            self.finish_page_animation(false);
                        }
                    }
                }
            }
        }
        let row_gate = self.row_gate();
        self.page_rows.update(now, row_gate);
        self.advance_list_entrance(now, row_gate);
        if self.row_intro.as_mut().is_some_and(|rows| !rows.advance(now, self.layout.dpi, row_gate)) { self.settle_rows(); }
        if self.page == Page::Overview {
            self.overview.advance_top(now, &self.fonts, row_gate);
            if self.overview.status_animating() && self.overview.advance_status(now)
                && let Some(area) = self.overview.status_bounds()
            {
                self.invalidate_page_area(area);
            }
        }
        if self.page == Page::Clean && self.cleaner.status_animating() && self.cleaner.advance_status(now) {
            self.invalidate_page_area(self.cleaner.status_area(&self.layout));
        }
        if let Some((motion, area)) = self.status_marquee() {
            if self.quiet() {
                motion.replace(rows::RowMarquees::default());
            } else if motion.borrow().active() {
                motion.borrow_mut().advance(now, |_| self.invalidate_page_area(area));
            }
        }
        if let Some(list) = self.visible_rows { shell::animate_row_motion(list, now); }
        if self.page == Page::Disk {
            if self.disk_detail_motion.get_mut().active()
                && let Some(labels) = self.controls.detail_labels()
            {
                let mut dirty = [false; 2];
                self.disk_detail_motion.get_mut().advance(now, |index| dirty[index] = true);
                for (dirty, area) in dirty.into_iter().zip(labels) {
                    if dirty { self.invalidate_page_area(area); }
                }
            }
            let hwnd = self.hwnd;
            let offset = motion::offset();
            self.tile_feedback.advance(now, &self.tiles, self.layout.dpi, |area| {
                invalidate_area(hwnd, motion::translated(area, offset));
            });
            if let Some(intro) = self.map_intro {
                if let Some(bounds) = self.controls.extras.arranged.get() {
                    self.invalidate_page_area(bounds.map_panel);
                }
                if intro.active(now).is_none() {
                    self.map_intro = None;
                    *self.map_intro_scratch.borrow_mut() = None;
                }
            }
        }
        self.animate_progress();
    }

    fn redraw(&self) {
        unsafe { let _ = RedrawWindow(Some(self.hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN); }
    }

    fn quiet(&self) -> bool { self.theme_fade.is_some() }

    fn theme(&self) -> Theme {
        if self.quiet() { Theme::at(&self.palette, self.dark, self.theme_night, true) }
        else { Theme::new(&self.palette, self.dark) }
    }

    fn update_acrylic(&self) {
        if self.acrylic_edits && !self.acrylic_failed.get() && !self.palette.high_contrast && acrylic::text_ready() && acrylic::enable(self.hwnd) {
            if !self.acrylic_enabled.replace(true) { self.redraw(); }
        } else if self.acrylic_enabled.replace(false) {
            acrylic::disable(self.hwnd);
            self.redraw();
        }
    }

    fn fail_acrylic(&self) {
        self.acrylic_failed.set(true);
        if self.acrylic_enabled.replace(false) {
            acrylic::disable(self.hwnd);
            self.redraw();
        }
    }

    fn apply_palette(&mut self, palette: Palette) {
        self.palette = palette;
        self.brushes = ControlBrushes::new(&self.palette);
        self.backdrop_dirty = true;
        self.mark_dirty();
    }

    fn set_night(&mut self, night: f32) {
        if self.theme_night != night {
            self.theme_night = night;
            let want_dark = night >= 0.5;
            if self.caption_dark != want_dark {
                self.caption_dark = want_dark;
                engine::sys::set_caption_dark(self.hwnd, want_dark);
            }
            self.apply_palette(Palette::at_night(night, self.palette.high_contrast));
        }
    }

    fn update_colors(&mut self) {
        self.theme_fade = None;
        self.theme_night = f32::from(self.dark);
        self.caption_dark = self.dark;
        self.tools_page.clear_row_images();
        engine::sys::set_caption_dark(self.hwnd, self.dark);
        self.apply_palette(Palette::current(self.dark));
    }

    fn appearance_changed(&self) -> bool {
        let dark = engine::settings::dark();
        self.quiet() || self.dark != dark || self.animation_enabled != motion::enabled() || self.palette != Palette::current(dark)
    }

    fn update_appearance(&mut self) {
        self.animation_enabled = motion::enabled();
        self.dark = engine::settings::dark();
        self.update_colors();
        self.update_acrylic();
        self.sync_navigation();
        if !self.animates() {
            self.finish_page_animation(true);
            self.settle_page_rows();
            self.tile_feedback.settle();
            if self.overview.status_animating() { self.set_overview_status(overview::OverviewStatus::None); }
            self.map_intro = None;
            *self.map_intro_scratch.borrow_mut() = None;
            self.advance_clean_details(Instant::now(), false);
        }
    }

    fn change_theme(&mut self) {
        self.dark = !self.dark;
        engine::settings::save_theme(self.dark);
        if !self.animates() {
            self.update_colors();
            return;
        }
        let now = Instant::now();
        let state = self.theme_fade.map_or((f64::from(self.theme_night), 0.0), |fade| fade.state(now));
        self.theme_fade = Some(ThemeFade::new(state, self.dark, now));
        self.update_row_gate(now);
        self.set_night(state.0 as f32);
        self.sync_navigation();
        self.redraw();
    }

    fn refresh_list_page(&mut self, keep: bool, selected: Option<usize>) {
        self.row_buffer.clear_sprites();
        match self.page {
            Page::Programs => self.refresh_program_view(selected),
            Page::Startup => {
                if self.job.is_none() { self.startup.update_summary(); }
                self.startup_page.populate(&self.startup, keep, selected);
                self.startup_page.layout(&self.layout);
                self.startup_page.show(true);
                self.mark_dirty();
            }
            Page::Registry => {
                self.registry.update_summary(self.cleaner.admin);
                self.registry_page.populate(&self.registry, selected);
                self.registry_page.layout_rows(&self.layout);
                self.registry_page.show(true);
                self.mark_dirty();
            }
            Page::Tools => {
                let group = self.tools_page.group_area(&self.layout);
                self.tools_page.populate(&self.tools);
                self.tools_page.layout(&self.layout);
                self.tools_page.show(true);
                if group != self.tools_page.group_area(&self.layout) { self.mark_dirty(); }
            }
            Page::Backups => {
                let group = self.backup_view.group_area(&self.layout);
                self.backup_view.populate(&self.backups, &self.fonts, keep);
                self.backup_view.layout(&self.layout);
                self.backup_view.show(true);
                if !keep || group != self.backup_view.group_area(&self.layout) { self.mark_dirty(); }
            }
            _ => {}
        }
        self.observe_rows();
    }

    fn reflow_map(&mut self) {
        self.cancel_tile_press();
        self.model.hover(None);
        *self.disk_detail_motion.get_mut() = rows::RowMarquees::default();
        let mut crumbs = self.model.breadcrumbs();
        if crumbs.len() > 4 { crumbs.drain(..crumbs.len() - 4); }
        if self.controls.extras.crumbs != crumbs {
            for (control, (_, caption)) in self.controls.extras.ancestors.into_iter().zip(&crumbs) { set_text(control, caption); }
            self.controls.extras.crumbs = crumbs;
        }
        let width = disk::Bounds::details_width(&self.layout, self.controls.extras.narrow_details);
        self.controls.extras.detail_metrics.set(disk::DetailMetrics::measure(width, &self.model, &self.controls.extras.crumbs, &self.fonts, self.disk_job.is_some()));
        let bounds = self.controls.bounds(&self.layout, &self.model);
        self.tile_press = disk::TilePress::default();
        self.tile_feedback = disk::TileFeedback::default();
        let fresh = self.disk_map.reflow(&self.model, bounds.map, bounds.map_panel, self.layout.dpi, &mut self.tiles);
        if self.tiles.is_empty() || !self.animates() {
            self.map_intro = None;
            *self.map_intro_scratch.borrow_mut() = None;
        } else if fresh && self.page == Page::Disk {
            self.map_intro = Some(motion::Spring::new(Instant::now(), (0.0, 0.0), 1.0, std::time::Duration::from_millis(340)).with_epsilon(0.004));
        }
        self.refresh_tile_selection();
        self.base_dirty = true;
    }

    fn sync_controls(&mut self) {
        let idle = self.job.is_none();
        let disk_idle = self.disk_job.is_none();
        let has_tree = self.model.tree().is_some();
        let c = &self.controls;
        let extra = &c.extras;
        shell::set_enabled([c.up], disk_idle && self.model.can_go_up());
        shell::set_enabled([c.folders], disk_idle && self.model.has_folders_menu());
        shell::set_enabled([c.actions].into_iter().chain(c.tabs), disk_idle && has_tree);
        shell::set_enabled([c.path, c.browse, c.locations, c.rows, extra.back].into_iter()
            .chain(extra.locations.controls()).chain(extra.details).chain(extra.ancestors), disk_idle);
        set_text(self.controls.scan, i18n::get_ref(if !disk_idle { "native.cancel" }
            else if has_tree { "disk.rescan" } else { "disk.scan" }));
        let gate = self.row_gate();
        if self.page == Page::Overview {
            let summary = overview::Summary::new(&self.cleaner.targets, self.cleaner.admin,
                self.registry.loaded.then_some(self.registry.issues.len()),
                self.startup.loaded.then_some(self.startup.entries.as_slice()));
            let (changed, top_changed) = self.overview.update_summary(summary);
            let repositioned = self.overview.layout(&self.layout, &self.fonts);
            if top_changed && self.animates() {
                self.overview.begin_top(RowAnimation::appeared(Instant::now(), gate), self.layout.dpi);
            }
            let can_cancel = self.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::Drives(_)));
            self.overview.sync_controls(idle, can_cancel, disk_idle);
            if changed || repositioned {
                self.overview.show(true);
                self.mark_dirty();
            }
        }
        self.sync_navigation();
        self.cleaner.sync_controls(idle);
        self.program_page.sync(idle, self.program_filtering());
        self.startup_page.sync(idle, !self.startup.loaded && self.startup_preload.is_some(), self.page == Page::Startup);
        self.registry_page.sync(&self.registry, self.cleaner.admin, idle);
        if self.page == Page::Backups {
            self.backup_view.sync();
            self.invalidate_backup_progress();
        }
        if self.loading() != self.painted_loading { self.mark_dirty(); }
        shell::restore_focus(self.hwnd);
        self.observe_rows();
    }

    fn show_controls(&self) {
        self.controls.show(self.page == Page::Disk, &self.model);
        self.overview.show(self.page == Page::Overview);
        self.navigation.show(!self.clean_modal(), self.admin());
        self.cleaner.show(self.page == Page::Clean);
        self.backup_view.show(self.page == Page::Backups);
        self.program_page.show(self.page == Page::Programs);
        self.startup_page.show(self.page == Page::Startup);
        self.registry_page.show(self.page == Page::Registry);
        self.tools_page.show(self.page == Page::Tools);
    }

    fn change_page(&mut self, page: Page) {
        if self.job.is_some() || page == self.page || self.clean_modal() { return; }
        self.row_buffer.clear_sprites();
        self.settle_page_rows();
        if self.page == Page::Disk {
            self.cancel_tile_press();
            self.hover_tile(None);
        }
        self.visible_rows = None;
        self.page = page;
        self.measure_page_header();
        if page == Page::Clean { self.cleaner.layout(&self.layout, &self.fonts); }
        if page == Page::Programs { self.program_page.layout(&self.layout); }
        self.model.hover(None);
        self.show_controls();
        match page {
            Page::Tools | Page::Backups | Page::Startup | Page::Registry => self.refresh_list_page(false, None),
            Page::Disk => { self.controls.refresh_locations(); self.reflow_map(); self.sync_page(); }
            _ => {}
        }
        if page != Page::Disk { self.sync_controls(); }
        self.mark_dirty();
        match page {
            Page::Overview => self.enter_overview(),
            Page::Clean if !self.cleaner.has_scan() => self.analyze_clean(ScanScope::Cleaner),
            Page::Startup if !self.startup.loaded && self.startup_preload.is_none() => self.startup_command(startup::REFRESH),
            Page::Registry if !self.registry.loaded => self.registry_command(registry::SCAN),
            Page::Programs if !self.programs.loaded => self.program_command(programs::REFRESH),
            Page::Tools if self.followup.is_none() => self.tools_work(None),
            Page::Backups if self.followup.is_none() => {
                self.launch(JobKind::ManagedRead, &i18n::get("status.scanning"), || Completed::BackupScan(BackupPage::load(), None, false));
            }
            _ => {}
        }
    }

    fn enter_overview(&mut self) {
        if self.job.is_none() && (!self.cleaner.has_scan() || !self.registry.loaded) { self.analyze_clean(ScanScope::Overview); } else { self.refresh_drives(); }
    }

    fn refresh_drives(&mut self) {
        if self.page != Page::Overview { return; }
        if self.job.is_some() {
            if self.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::Drives(_))) { self.cancel(); }
            return;
        }
        self.launch(JobKind::Drives(Arc::new(AtomicBool::new(false))), i18n::get_ref("native.overview.reading"), || {
            Completed::Drives(engine::drives::fixed())
        });
    }

    fn open_drive(&mut self) {
        self.finish_page_animation(false);
        if self.job.is_some() || self.disk_job.is_some() || self.page != Page::Overview {
            return;
        }
        let Some(path) = self.overview.selected_root() else { return };
        self.change_page(Page::Disk);
        let loaded = self.model.tree().is_some_and(|tree| tree.root == path);
        let scanned = self.swap_disk_model(&path);
        self.controls.set_path(&path);
        self.close_disk_path(false);
        if !loaded {
            self.reflow_map();
            self.sync_page();
        }
        unsafe { let _ = SetFocus(Some(self.controls.scan)); }
        if !scanned { self.start(); }
    }

    fn sync_page(&mut self) {
        self.row_buffer.clear_sprites();
        send(self.controls.rows, WM_SETREDRAW, 0, 0);
        send(self.controls.rows, LB_RESETCONTENT, 0, 0);
        for row in &self.model.rows {
            send(self.controls.rows, LB_ADDSTRING, 0, wide(&row.caption()).as_ptr() as isize);
        }
        self.sync_selection();
        send(self.controls.rows, WM_SETREDRAW, 1, 0);
        self.update_disk_chrome();
        self.sync_controls();
        if self.page == Page::Disk && self.disk_job.is_none() && self.transition.is_none() && self.animates() {
            motion::seed_rows(self.controls.rows, 6, self.model.rows.len(), 0.0);
            self.animate_list_change();
        }
    }

    fn update_disk_chrome(&mut self) {
        if self.page != Page::Disk { return; }
        self.controls.layout(&self.layout, &self.model, &self.fonts, self.disk_job.is_some());
        self.base_dirty = true;
        self.controls.show(true, &self.model);
        self.observe_rows();
        self.redraw();
    }

    fn sync_selection(&self) {
        let row = self.model.selected.and_then(|selected| self.model.rows.iter().position(|row| {
            matches!(row.entry, Entry::Node(node) if node == selected)
        }));
        send(self.controls.rows, LB_SETCURSEL, row.unwrap_or(usize::MAX), 0);
    }

    fn edit_disk_path(&mut self) -> bool {
        if !self.disk_idle() { return false; }
        let current = self.controls.path();
        if self.controls.extras.path_before_edit.is_none() {
            self.controls.extras.path_before_edit = Some(current);
            self.reflow_map();
            self.update_disk_chrome();
        }
        unsafe { let _ = SetFocus(Some(self.controls.path)); }
        true
    }

    fn close_disk_path(&mut self, restore: bool) -> bool {
        let Some(previous) = self.controls.extras.path_before_edit.take() else { return false; };
        if restore { self.controls.set_path(&previous); }
        self.reflow_map();
        self.update_disk_chrome();
        unsafe { let _ = SetFocus(Some(self.controls.scan)); }
        true
    }

    fn toggle_disk_details(&mut self) -> bool {
        if !self.disk_idle() || size(self.layout.title).0 >= scale(720, self.layout.dpi) { return false; }
        self.controls.extras.narrow_details = !self.controls.extras.narrow_details;
        self.reflow_map();
        self.update_disk_chrome();
        true
    }

    fn start(&mut self) {
        if self.page != Page::Disk || self.cancel() {
            return;
        }
        let path = self.controls.path();
        if !path.is_absolute() || !engine::fsx::local_drive_path(&path.to_string_lossy()) {
            self.model.hover(None);
            self.model.status = i18n::get("native.disk.path");
            self.invalidate_disk_status();
            return;
        }
        self.close_disk_path(false);
        if self.model.tree().is_some_and(|tree| tree.root != path) {
            self.disk_cache.retain(|model| model.tree().is_none_or(|tree| tree.root != path));
            self.swap_disk_model(&path);
            self.reflow_map();
            self.sync_page();
        }
        let progress = Arc::new(Progress::default());
        let worker_progress = progress.clone();
        self.launch(JobKind::Scan(progress), i18n::get_ref("native.disk.reading"), move || {
            Completed::Scan(diskmap::scan_snapshot(&path, &worker_progress, ROW_LIMIT))
        });
    }

    fn notify(&mut self, text: String) {
        self.toast.push(text, false, Instant::now());
    }

    fn report_result(&mut self, text: String) {
        self.set_status(text.clone());
        self.notify(text);
    }

    fn set_overview_status(&mut self, status: overview::OverviewStatus) {
        let changed = self.overview.set_status(status);
        if !self.hwnd.is_invalid() {
            if self.overview.status_auto_dismisses() {
                arm_timer(self.hwnd, OVERVIEW_STATUS_TIMER, Duration::from_secs(5));
            } else {
                unsafe { let _ = KillTimer(Some(self.hwnd), OVERVIEW_STATUS_TIMER); }
            }
        }
        let moved = self.overview.layout(&self.layout, &self.fonts);
        if self.page == Page::Overview && (changed || moved) {
            if moved { self.overview.show(true); }
            if let Some(area) = self.overview.status_bounds().filter(|_| !moved) {
                self.invalidate_page_area(area);
            } else {
                self.base_dirty = true;
                invalidate(self.hwnd);
            }
        }
    }

    fn set_status(&mut self, message: String) {
        let status = match self.page {
            Page::Overview => {
                self.set_overview_status(if message.is_empty() {
                    overview::OverviewStatus::None
                } else {
                    overview::OverviewStatus::Custom(message)
                });
                return;
            }
            Page::Clean => {
                let changed = self.cleaner.set_status(message);
                let area = self.cleaner.status_area(&self.layout);
                if changed && self.clean_modal() {
                    self.base_dirty = true;
                }
                self.invalidate_page_area(area);
                return;
            }
            Page::Disk => &mut self.model.status,
            Page::Startup => &mut self.startup.status,
            Page::Registry => &mut self.registry.status,
            Page::Programs => &mut self.program_status,
            Page::Tools | Page::Backups => return,
        };
        *status = message;
        match self.page {
            Page::Disk => self.invalidate_disk_status(),
            Page::Programs => self.invalidate_program_status(),
            Page::Startup => {
                self.startup_page.clear_status_motion();
                self.invalidate_page_area(startup::Bounds::new(&self.layout).footer);
            }
            Page::Registry => {
                self.registry_page.clear_motion();
                self.invalidate_page_area(registry::Bounds::new(&self.layout).footer);
            }
            _ => {}
        }
    }

    fn invalidate_disk_status(&self) {
        let b = self.controls.bounds(&self.layout, &self.model);
        self.invalidate_page_area(RECT { bottom: b.progress.bottom, ..b.status });
        if self.tiles.is_empty() { self.invalidate_page_area(b.empty); }
    }

    fn cancel(&mut self) -> bool {
        let job = if self.page == Page::Disk { &self.disk_job } else { &self.job };
        let Some(cancel) = job.as_ref().and_then(|job| job.kind.cancel_flag()) else { return false };
        cancel.store(true, Ordering::Relaxed);
        if self.page == Page::Overview {
            self.set_overview_status(overview::OverviewStatus::Key("native.cancelling"));
        } else {
            self.set_status(i18n::get("native.cancelling"));
        }
        true
    }

    fn analyze_clean(&mut self, scope: ScanScope) {
        if self.job.is_some() { return; }
        let full = scope == ScanScope::Overview;
        let mut targets = self.cleaner.targets.clone();
        if scope != ScanScope::Recent && self.delivery_scan.is_none()
            && let Some(mut target) = targets.iter().find(|t| t.is_delivery()).cloned()
        {
            self.delivery_scan = self.worker_event.spawn(move || {
                engine::cleaner::scan(&mut target);
                target
            }).ok();
        }
        let preload = if full { self.startup_preload.take() } else { None };
        let message = if self.page == Page::Overview { "hero.busy.text" } else { "status.analyzing" };
        self.launch(JobKind::CleanScan, i18n::get_ref(message), move || {
            let registry = full.then(|| engine::pool::run(engine::registry::run));
            let startup = (full && preload.is_none()).then(|| engine::pool::run(engine::startup::list_cached));
            let targets = catch_unwind(AssertUnwindSafe(|| {
                engine::cleaner::analyze(&mut targets, scope);
                targets
            })).ok();
            let startup = match preload {
                Some(task) => task.recv().ok().or_else(|| catch_unwind(engine::startup::list_cached).ok()),
                None => startup.and_then(|job| job.join().ok()),
            };
            let registry = registry.and_then(|job| job.join().ok());
            let failed = targets.is_none() || (full && (startup.is_none() || registry.is_none()));
            let drives = full.then(engine::drives::fixed);
            Completed::CleanScan(CleanScan { confirm: false, targets, startup, registry, drives, failed })
        });
    }

    fn collect_delivery(pending: &mut Option<Receiver<CleanTarget>>, targets: &mut [CleanTarget]) -> bool {
        if !targets.iter().any(|t| t.delivery_pending) {
            *pending = None;
            return false;
        }
        let result = pending.as_ref().map_or(Err(TryRecvError::Disconnected), Receiver::try_recv);
        if matches!(result, Err(TryRecvError::Empty)) { return false; }
        *pending = None;
        engine::cleaner::receive_delivery(targets, result.ok());
        true
    }

    fn finish_clean_scan(&mut self, outcome: std::result::Result<Completed, TryRecvError>) {
        let Ok(Completed::CleanScan(mut result)) = outcome else {
            if self.page == Page::Overview {
                self.set_overview_status(overview::OverviewStatus::Key("msg.failed"));
            } else {
                self.set_status(i18n::get("msg.failed"));
            }
            self.sync_controls();
            return;
        };
        if let Some(targets) = &mut result.targets { Self::collect_delivery(&mut self.delivery_scan, targets); }
        let skipped = result.targets.as_ref().map_or(0, |targets| targets.iter().fold(0u64, |total, target| total.saturating_add(target.scan_skipped)));
        if let Some(targets) = result.targets { self.cleaner.finish_scan(targets); }
        if let Some(entries) = result.startup { self.startup.update(entries); }
        if let Some(issues) = result.registry { self.registry.update(issues, self.cleaner.admin); }
        if let Some(drives) = result.drives { self.overview.update(drives); }
        self.show_controls();
        self.sync_controls();
        if result.failed {
            self.pending_error = Some(i18n::get("msg.failed"));
            self.set_overview_status(overview::OverviewStatus::Key("native.scan.partial"));
            if self.page != Page::Overview {
                self.set_status(i18n::get("native.scan.partial"));
            }
        } else if skipped > 0 {
            self.set_overview_status(overview::OverviewStatus::Skipped(skipped));
        } else {
            self.set_overview_status(overview::OverviewStatus::None);
        }
        if self.page == Page::Clean {
            self.refresh_clean_view(false);
        }
        if result.confirm && !result.failed { self.confirm_clean(); }
    }

    fn prepare_clean(&mut self) {
        if self.clean_modal() { return; }
        let targets = &self.cleaner.targets;
        let refresh = clean_run::estimates_to_refresh(targets, self.cleaner.admin);
        if refresh.is_empty() {
            self.confirm_clean();
            return;
        }
        let mut targets = targets.clone();
        self.launch(JobKind::CleanScan, i18n::get_ref("status.windows.estimate"), move || {
            for index in refresh { engine::cleaner::scan(&mut targets[index]); }
            Completed::CleanScan(CleanScan {
                confirm: true, targets: Some(targets), startup: None, registry: None, drives: None, failed: false,
            })
        });
    }

    fn confirm_clean(&mut self) {
        match clean_run::Confirmation::prepare(&self.cleaner.targets, self.cleaner.admin) {
            Ok(c) => self.followup = Some(Followup::Clean(self.page, c)),
            Err(message) => self.report_result(message),
        }
    }

    fn apply_clean(&mut self, source: Page, confirmation: &clean_run::Confirmation) {
        if self.page != source || self.job.is_some() { return; }
        let Some(selected) = confirmation.validate(&self.cleaner.targets, self.cleaner.admin) else {
            self.report_result(i18n::get("clean.selection.changed"));
            return;
        };
        let admin = self.cleaner.admin;
        let mut targets = self.cleaner.targets.clone();
        if source == Page::Overview {
            self.change_page(Page::Clean);
            if self.job.is_some() { return; }
        }
        let delivery = if selected.iter().any(|&i| targets[i].is_delivery()) { self.delivery_scan.take() } else { None };
        self.launch(JobKind::CleanApply, &i18n::get("status.cleaning"), move || {
            if let Some(task) = delivery {
                engine::cleaner::receive_delivery(&mut targets, task.recv().ok());
            }
            let unmeasured: Vec<_> = selected.iter().copied()
                .filter(|&i| !targets[i].scanned && !targets[i].recycle && targets[i].sources.is_empty()).collect();
            if !unmeasured.is_empty() {
                engine::cleaner::run_parallel(&mut targets, Some(&unmeasured), engine::cleaner::scan);
            }
            if admin && engine::settings::restore_point_on() {
                engine::restorepoint::create(&i18n::get("restore.desc.clean"));
            }
            engine::settings::save_clean_list(&selected.iter().map(|&i| clean_run::selection_id(&targets[i], admin)).collect::<Vec<_>>());
            let result = clean_run::run(&mut targets, &selected);
            engine::data::flush();
            Completed::CleanApply(targets, result, engine::drives::fixed())
        });
        if self.job.is_none() && self.delivery_scan.is_none() && self.cleaner.targets.iter().any(|t| t.delivery_pending) {
            engine::cleaner::receive_delivery(&mut self.cleaner.targets, None);
            self.cleaner.rebuild();
            self.row_buffer.clear_sprites();
        }
    }

    fn clean_modal(&self) -> bool {
        self.page == Page::Clean && self.cleaner.in_details()
    }

    fn refresh_clean_view(&mut self, detail_only: bool) {
        self.cleaner.layout(&self.layout, &self.fonts);
        self.refresh_clean_display(detail_only);
    }

    fn refresh_clean_display(&mut self, detail_only: bool) {
        if !detail_only { self.row_buffer.clear_sprites(); }
        self.show_controls();
        self.sync_controls();
        self.base_dirty = true;
        self.redraw();
    }

    fn close_clean_details(&mut self) -> bool {
        if !self.clean_modal() { return false; }
        let animate = self.animates();
        if !self.cleaner.dismiss_details(animate, Instant::now()) { return true; }
        if let Some(Job { kind: JobKind::CleanDetails(_, cancel), .. }) = &self.job {
            cancel.store(true, Ordering::Relaxed);
        }
        shell::release_capture(self.hwnd);
        self.refresh_clean_display(true);
        if !animate { self.focus_clean_details(DetailFrame::Closed); }
        true
    }

    fn focus_clean_details(&self, state: DetailFrame) {
        if unsafe { GetActiveWindow() } != self.hwnd || self.dialog.active() { return; }
        let id = match state {
            DetailFrame::Opened => clean::DETAILS,
            DetailFrame::Closed if self.job.is_none() => clean::LIST,
            _ => return,
        };
        unsafe { let _ = SetFocus(Some(self.cleaner.control(id))); }
    }

    fn advance_clean_details(&mut self, now: Instant, animate: bool) {
        if self.page != Page::Clean { return; }
        match self.cleaner.advance_details(now, animate) {
            Some(DetailFrame::Moving) => invalidate(self.hwnd),
            Some(state @ (DetailFrame::Opened | DetailFrame::Closed)) => {
                self.refresh_clean_display(true);
                self.settle_rows();
                self.focus_clean_details(state);
            }
            None => {}
        }
    }

    fn clean_row_click(&mut self, control: u16, row: usize, action: bool) {
        if self.page != Page::Clean { return; }
        if control == clean::DETAIL_LIST && self.cleaner.in_details() && action {
            self.cleaner.open_detail(Some(row));
        } else if control == clean::LIST && self.job.is_none() && !self.cleaner.in_details() {
            if self.cleaner.category_click(row, action) {
                self.clean_command(clean::LIST);
            } else {
                self.row_buffer.clear_sprites();
                let status = self.cleaner.status_area(&self.layout);
                self.cleaner.sync_controls(true);
                self.invalidate_page_area(status);
            }
        }
    }

    fn clean_command(&mut self, id: u16) {
        if self.page != Page::Clean { return; }
        if self.clean_modal() {
            match id {
                clean::DETAILS => { self.close_clean_details(); }
                clean::DETAIL_LIST => self.cleaner.open_detail(None),
                _ => {}
            }
            return;
        }
        if self.job.is_some() { return; }
        match id {
            clean::ANALYZE => self.analyze_clean(ScanScope::Cleaner),
            clean::SAFE => {
                self.row_buffer.clear_sprites();
                self.cleaner.select_safe();
            }
            clean::TOGGLE => {
                self.row_buffer.clear_sprites();
                self.cleaner.toggle();
            }
            clean::AGE => {
                if self.cleaner.age() { self.analyze_clean(ScanScope::Recent); }
                self.mark_dirty();
            }
            clean::LIST => {
                let animate = self.animates();
                let Some((index, target)) = self.cleaner.detail_source(animate, Instant::now()) else { return; };
                self.finish_page_animation(false);
                self.refresh_clean_view(true);
                if animate {
                    if unsafe { GetActiveWindow() } == self.hwnd { unsafe { let _ = SetFocus(Some(self.hwnd)); } }
                } else {
                    self.focus_clean_details(DetailFrame::Opened);
                }
                let cancel = Arc::new(AtomicBool::new(false));
                let worker_cancel = cancel.clone();
                self.launch(JobKind::CleanDetails(index, cancel), i18n::get_ref("status.analyzing"), move || {
                    Completed::CleanDetails(engine::cleaner::details_until(&target, &worker_cancel))
                });
                if self.job.is_none() {
                    self.cleaner.fail_details(index);
                    self.refresh_clean_view(true);
                }
                return;
            }
            clean::REPORT => self.cleaner.open_report(),
            _ => {}
        }
        self.cleaner.sync_controls(self.job.is_none());
        self.invalidate_page_area(self.cleaner.status_area(&self.layout));
    }

    fn admin(&self) -> bool { self.cleaner.admin }

    fn invalidate_backup_progress(&self) {
        self.invalidate_page_area(backups::Bounds::new(&self.layout).progress);
        let phase = (self.animates() && self.job.is_some()).then(|| self.animation_epoch.elapsed().as_millis() as u64);
        self.backup_view.invalidate_progress(&self.layout, phase);
    }

    fn tool_action(&mut self, index: usize) {
        if !self.page_idle(Page::Tools) { return; }
        let Some(action) = self.tools.get(index).and_then(ToolRow::operation) else { return; };
        match action {
            ToolOperation::Switch(..) => self.tools_work(Some(action)),
            ToolOperation::Reset(id) => {
                self.followup = Some(Followup::Manage(ManagedAction::Reset(id)));
                self.worker_event.signal();
            }
        }
    }

    fn finish_registry_selection(&mut self, index: Option<usize>) {
        self.row_buffer.clear_sprites();
        self.registry_page.repaint_selection(index);
        self.sync_controls();
        self.registry_page.clear_motion();
        self.invalidate_page_area(registry::Bounds::new(&self.layout).footer);
    }

    fn registry_action(&mut self, index: usize) {
        if !self.page_idle(Page::Registry) { return; }
        if self.registry.toggle(index, self.admin()) {
            self.finish_registry_selection(Some(index));
        } else if self.registry.issues.get(index).is_some() {
            self.notify(i18n::get("msg.needAdmin"));
        }
    }

    fn registry_command(&mut self, id: u16) {
        if self.page != Page::Registry || id != registry::BACKUPS && (self.job.is_some() || self.followup.is_some()) { return; }
        match id {
            registry::BACKUPS => {
                match engine::data::open_root() {
                    Ok(root) => match root.child("backup".as_ref(), false) {
                        Ok(dir) => engine::sys::reveal(dir.path(), true),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => engine::sys::reveal(root.path(), true),
                        Err(error) => self.set_error(&error),
                    },
                    Err(error) => self.set_error(&error),
                }
            }
            registry::STANDARD => {
                self.registry.select_standard(self.admin());
                self.finish_registry_selection(None);
            }
            registry::SCAN => self.launch(JobKind::ManagedRead, i18n::get_ref("status.scanning"), || {
                Completed::RegistryScan(engine::registry::run())
            }),
            registry::FIX => {
                let chosen = maintenance::selected_issues(&self.registry.issues, self.admin());
                if chosen.is_empty() {
                    self.notify(i18n::get("msg.nothing"));
                } else {
                    self.followup = Some(Followup::Manage(ManagedAction::Repair { old: self.registry.issues.clone(), chosen }));
                    self.worker_event.signal();
                }
            }
            _ => {}
        }
    }

    fn startup_command(&mut self, id: u16) {
        if self.page != Page::Startup || self.followup.is_some() { return; }
        match id {
            startup::TAB_FIRST..=startup::TAB_LAST => {
                let group = usize::from(id - startup::TAB_FIRST);
                if self.startup.group == group { return; }
                self.startup_page.tabs.select(Some(group));
                self.startup.group = group;
                self.measure_page_header();
            }
            startup::REFRESH if self.job.is_none() => {
                if !self.startup.loaded && self.startup_preload.is_some() { return; }
                self.startup_preload = None;
                self.launch(JobKind::ManagedRead, i18n::get_ref("status.scanning"), || {
                    engine::startup::invalidate_cache();
                    Completed::StartupScan(engine::startup::list_cached())
                });
                return;
            }
            _ => return,
        }
        if self.job.is_none() { self.startup.update_summary(); }
        self.refresh_list_page(false, None);
        self.animate_list_change();
        self.sync_controls();
    }

    fn startup_pointer_action(&self, row: usize, action: u8) -> u8 {
        if !self.page_idle(Page::Startup) { return 0; }
        let Some(index) = self.startup_page.row_at(row) else { return 0; };
        if self.startup.entry_for_action(index, action, self.admin()).is_some() { action } else { 0 }
    }

    fn startup_action(&mut self, index: usize, action: u8) {
        if !self.page_idle(Page::Startup) { return; }
        let Some(entry) = self.startup.entry_for_action(index, action, self.admin()) else { return; };
        match action {
            startup::TOGGLE => {
                let Some(enabled) = entry.enabled else { return };
                let mut entry = entry.clone();
                self.launch(JobKind::ManagedWrite, i18n::get_ref("status.applying"), move || {
                    let enable = !enabled;
                    let result = engine::startup::set_enabled(&mut entry, enable);
                    Completed::StartupToggle(entry, result)
                });
            }
            startup::REMOVE => {
                self.followup = Some(Followup::Manage(ManagedAction::Remove(Box::new(entry.clone()))));
                self.worker_event.signal();
            }
            _ => {}
        }
    }

    fn list_details(&self, target: HWND, point: Option<POINT>) -> Option<(String, String)> {
        if self.job.is_some() || self.followup.is_some() { return None; }
        let row = |list| if let Some(point) = point { shell::row_from_screen(list, point) } else { None };
        match self.page {
            Page::Startup if self.startup_page.list == target => match row(target) {
                Some(r) => self.startup_page.details_at(r, &self.startup),
                None => self.startup_page.selected_details(&self.startup),
            },
            Page::Registry if self.registry_page.list == target => {
                let r = row(target).or_else(|| self.registry_page.selected())?;
                self.registry_page.details_at(r, &self.registry, self.admin())
            }
            Page::Backups if self.backup_view.list == target => {
                let r = row(target).or_else(|| self.backup_view.selected())?;
                self.backup_view.details(r)
            }
            _ => None,
        }
    }

    fn refresh_program_view(&mut self, selected: Option<usize>) {
        self.row_buffer.clear_sprites();
        let empty = self.program_page.is_empty();
        let panel = self.program_page.group_area(&self.layout);
        let status = self.program_page.populate(&self.programs, selected);
        if self.job.is_none() { self.program_status = status; }
        self.program_page.layout_rows(&self.layout);
        self.program_page.show(self.page == Page::Programs);
        if empty != self.program_page.is_empty() || panel != self.program_page.group_area(&self.layout) {
            self.mark_dirty();
        } else {
            self.invalidate_program_status();
        }
        self.observe_rows();
    }

    fn invalidate_program_status(&self) {
        if self.page == Page::Programs { self.invalidate_page_area(programs::Bounds::new(&self.layout).footer); }
    }

    fn program_filtering(&self) -> bool {
        self.job.is_none() || self.page == Page::Programs
            && self.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::ManagedRead))
    }

    fn program_command(&mut self, id: u16) {
        if self.page != Page::Programs || !self.program_filtering() { return; }
        let selected = self.program_page.selected();
        match id {
            programs::REFRESH if self.job.is_none() && self.followup.is_none() => self.launch(JobKind::ManagedRead, i18n::get_ref("status.scanning"), || {
                Completed::ProgramScan(program_catalog::rows(engine::programs::list()))
            }),
            programs::SORT_FIRST..=programs::SORT_LAST => {
                let sort = i32::from(id - programs::SORT_FIRST);
                if self.programs.sort() != sort {
                    self.programs.set_sort(sort);
                    self.program_page.sort.select(Some(sort as usize));
                    self.refresh_program_view(selected);
                    self.animate_list_change();
                }
            }
            programs::SEARCH | programs::CLEAR_SEARCH => {
                let clear = id == programs::CLEAR_SEARCH;
                if clear && !self.program_page.clear_query() { return; }
                let search = self.program_page.search;
                let query = self.program_page.query();
                if self.programs.filter != query {
                    self.programs.filter = query;
                    self.refresh_program_view(selected);
                }
                if clear {
                    unsafe { let _ = SetFocus(Some(search)); }
                    self.repaint_search_frame();
                }
            }
            _ => {}
        }
    }

    fn repaint_search_frame(&mut self) {
        self.base_dirty = true;
        self.invalidate_page_area(programs::Bounds::new(&self.layout).search_frame);
    }

    fn program_action(&mut self, index: usize, action: u8) {
        if !self.page_idle(Page::Programs) { return; }
        match action {
            programs::OPEN_FOLDER => {
                if let Some(row) = self.programs.row(index).filter(|row| row.can_open) { program_catalog::open(&row.program); }
            }
            programs::UNINSTALL => {
                let Some(request) = programs::program_uninstall(&self.programs, index, self.admin()) else { return; };
                match request {
                    Ok(program) => self.followup = Some(Followup::Manage(ManagedAction::Uninstall(program))),
                    Err(message) => self.pending_error = Some(message),
                }
                self.worker_event.signal();
            }
            _ => {}
        }
    }

    fn apply_management(&mut self, action: ManagedAction) {
        let admin = self.admin();
        match (self.page, action) {
            (Page::Startup, ManagedAction::Remove(entry)) => {
                self.launch(JobKind::ManagedWrite, &i18n::get("status.applying"), move || {
                    Completed::StartupRemove(maintenance::remove_startup(&entry))
                });
            }
            (Page::Registry, ManagedAction::Repair { old, chosen }) => {
                self.launch(JobKind::ManagedWrite, &i18n::get("status.fixing"), move || {
                    Completed::RegistryApply(maintenance::repair(&old, &chosen, || {
                        if admin && engine::settings::restore_point_on() {
                            engine::restorepoint::create(&i18n::get("restore.desc.fix"));
                        }
                    }))
                });
            }
            (Page::Programs, ManagedAction::Uninstall(program)) => {
                self.launch(JobKind::ManagedWrite, &i18n::get("status.applying"), move || {
                    let outcome = program_catalog::launch(&program);
                    Completed::ProgramLaunch(program.name, outcome)
                });
            }
            (Page::Tools, ManagedAction::Reset(id))
                if self.tools.iter().any(|row| matches!(row.operation(), Some(ToolOperation::Reset(key)) if key == id)) =>
            {
                self.tools_work(Some(ToolOperation::Reset(id)));
            }
            _ => {}
        }
    }

    fn tools_work(&mut self, action: Option<ToolOperation>) {
        let admin = self.admin();
        let kind = action.map_or(JobKind::ManagedRead, |tool| JobKind::ToolWrite(tool.id()));
        self.launch(kind, &i18n::get(if action.is_some() { "status.applying" } else { "status.scanning" }), move || {
            let (notice, restart) = match action {
                Some(ToolOperation::Switch(id, on)) => {
                    let result = engine::tools::set_on(id, on);
                    let rows = ToolRow::load(admin);
                    let notice = err_notice(result, |()| ToolRow::switch_notice(&rows, id, on));
                    return Completed::Tools(rows, Some(notice), false);
                }
                Some(ToolOperation::Reset(id)) => {
                    let result = engine::data::with_backup(|dir| engine::tools::run(id, dir));
                    let restart = id == "tray" && matches!(result, Ok((true, _)));
                    (Some(err_notice(result, |(changed, backup)| reset_message(changed, backup))), restart)
                }
                None => (None, false),
            };
            Completed::Tools(ToolRow::load(admin), notice, restart)
        });
        if action.is_some() { self.tools_page.repaint(); }
    }

    fn backup_item(&self, index: usize, action: u8) -> Option<BackupItem> {
        self.page_idle(Page::Backups).then(|| self.backup_view.item(index, action)).flatten()
    }

    fn backup_work(&mut self, reload_startup: bool, work: impl FnOnce() -> Notice + Send + 'static) {
        self.launch(JobKind::ManagedWrite, &i18n::get("status.applying"), move || {
            let notice = work();
            Completed::BackupScan(BackupPage::load(), Some(notice), reload_startup)
        });
    }

    fn prepare_backup(&mut self, work: impl FnOnce() -> io::Result<backup_actions::Prepared> + Send + 'static) {
        let tab = self.backups.tab;
        self.launch(JobKind::ManagedRead, &i18n::get("status.scanning"), move || Completed::BackupPrepared(tab, work()));
    }

    fn backup_action(&mut self, index: usize, action: u8) {
        match self.backup_item(index, action) {
            Some(BackupItem::Backup(index)) => {
                let restore = action == backups::PRIMARY;
                if let Some(saved) = self.backups.saved.get(index).filter(|saved| !restore || saved.restorable) {
                    let (saved, root) = (saved.clone(), engine::data::backup_root());
                    self.prepare_backup(move || backup_actions::Prepared::target(&root, saved, restore));
                }
            }
            Some(BackupItem::Data(DataItem::Flag(index))) => {
                let Some(setting) = backup_actions::SETTINGS.get(index) else { return; };
                let on = !(setting.get)();
                (setting.set)(on);
                self.row_buffer.clear_sprites();
                if setting.id == "log" && on {
                    self.launch(JobKind::ManagedWrite, &i18n::get("status.applying"), move || {
                        let (result, available) = BackupPage::start_log();
                        let notice = result.map(|()| i18n::get("backups.log.on"))
                            .map_err(|error| i18n::fmt("log.save.text", &[&action_error::error_text(&error)]));
                        Completed::LogStarted(index, available, notice)
                    });
                    return;
                }
                self.backups.set_flag(index, (setting.get)());
                if setting.id == "lowdisk" { self.overview.dismiss_warning(false); }
                let state = match (setting.id, on) {
                    ("restorepoint", true) if !self.admin() => "on.standard",
                    (_, true) => "on",
                    (_, false) => "off",
                };
                self.report_result(i18n::get(&format!("backups.{}.{state}", setting.id)));
                self.refresh_list_page(true, None);
            }
            Some(BackupItem::Data(DataItem::Reset)) => {
                let folder = self.backups.default_location.clone();
                self.prepare_backup(move || Ok(backup_actions::Prepared::ResetFolder(folder)));
            }
            Some(BackupItem::Data(DataItem::ClearHistory)) => self.prepare_backup(|| Ok(backup_actions::Prepared::ClearHistory)),
            Some(BackupItem::Data(DataItem::ClearBackups)) => {
                let root = engine::data::backup_root();
                let saved = self.backups.saved.clone();
                self.prepare_backup(move || backup_actions::Prepared::clear(root, saved));
            }
            Some(BackupItem::Data(DataItem::Open)) => match engine::data::ensure_root() {
                Ok(dir) => engine::sys::reveal(dir.path(), true),
                Err(error) => self.set_error(&error),
            },
            Some(BackupItem::Data(DataItem::Log)) => {
                if let Some(path) = engine::data::log_path() {
                    let _ = engine::sys::launch("notepad.exe", &engine::sys::quoted(&path));
                }
            }
            _ => {}
        }
    }

    fn present_dialog(&mut self, theme: Theme, now: Instant, frame: bool) -> std::result::Result<dialog::Updated, Box<dialog::Request<Followup>>> {
        let updated = self.dialog.present(&self.layout, theme, self.animation_enabled, now, frame).map_err(Box::new)?;
        if self.dialog.active() { return Ok(updated); }
        let request = if let Some(error) = self.pending_error.take() {
            dialog::Request { prompt: dialog::Prompt::error(error), action: None }
        } else if let Some((title, body)) = self.pending_notice.take() {
            dialog::Request { prompt: dialog::Prompt::notice(title, body), action: None }
        } else if let Some(error) = engine::data::take_save_error() {
            let body = i18n::fmt("settings.save.text", &[&action_error::error_text(&error)]);
            dialog::Request { prompt: dialog::Prompt::notice(i18n::get("settings.save.title"), body), action: None }
        } else if let Some((kind, error)) = engine::data::take_cleanup_error() {
            let key = match kind {
                engine::data::Cleanup::Retention => "backups.cleanup.old",
                engine::data::Cleanup::Receipts => "backups.cleanup.records",
            };
            let body = i18n::fmt(key, &[&action_error::error_text(&error)]);
            dialog::Request { prompt: dialog::Prompt::notice(i18n::get("backups.cleanup.title"), body), action: None }
        } else if let Some(error) = engine::data::take_log_error() {
            let body = i18n::fmt("log.save.text", &[&action_error::error_text(&error)]);
            dialog::Request { prompt: dialog::Prompt::notice(i18n::get("log.save.title"), body), action: None }
        } else if let Some(action) = self.followup.take() && let Some(prompt) = action.prompt() {
            dialog::Request { prompt, action: Some(action) }
        } else {
            return Ok(updated);
        };
        self.finish_page_animation(false);
        self.cancel_tile_press();
        self.dialog.start(self.hwnd, request, now).map_err(Box::new)?;
        self.dialog.present(&self.layout, theme, self.animation_enabled, now, true).map_err(Box::new)
    }

    fn finish_dialog(&mut self, choice: dialog::Choice) {
        if let Some(action) = self.dialog.finish(choice, Instant::now()) {
            self.continue_after_confirmation(action);
        }
        self.worker_event.signal();
    }

    fn dialog_input(&mut self, message: &MSG) -> bool {
        if !self.dialog.active() { return false; }
        match message.message {
            WM_KEYDOWN => {
                let press = KeyPress { code: message.wParam.0, repeated: message.lParam.0 & (1 << 30) != 0 };
                if let Some(choice) = self.dialog.key(low(press.code), press.repeated, self.layout.dpi) {
                    self.finish_dialog(choice);
                }
            }
            WM_MOUSEWHEEL => self.dialog.wheel(high(message.wParam.0) as i16, self.layout.dpi),
            WM_KEYUP | WM_CHAR | WM_SYSCHAR | WM_MOUSEHWHEEL => {}
            _ => return false,
        }
        true
    }

    fn continue_after_confirmation(&mut self, action: Followup) {
        if matches!(action, Followup::ExitUnsaved(_)) {
            engine::data::discard_unsaved_settings();
            unsafe { PostQuitMessage(0); }
            return;
        }
        if self.job.is_some() { return; }
        match action {
            Followup::Clean(source, confirmation) => self.apply_clean(source, &confirmation),
            Followup::Manage(action) => self.apply_management(action),
            Followup::Backup(tab, prepared) if tab.matches_view(self.page, self.backups.tab) => {
                let reload = prepared.restores_startup();
                if reload {
                    self.registry = Registry::default();
                    self.startup_preload = None;
                    self.startup.loaded = false;
                }
                self.backup_work(reload, move || prepared.apply());
            }
            Followup::Restart(_) if self.page == Page::Tools => {
                let admin = self.admin();
                self.launch(JobKind::ManagedWrite, &i18n::get("status.applying"), move || {
                    let result = err_notice(engine::tools::restart_pc(), |()| i18n::get("tools.restart.scheduled"));
                    Completed::Tools(ToolRow::load(admin), Some(result), false)
                });
                self.tools_page.repaint();
            }
            _ => {}
        }
    }

    fn finish_management(&mut self, result: std::result::Result<Completed, TryRecvError>) {
        let admin = self.admin();
        let mut selected = None;
        let mut program_note = None;
        let mut status_note = None;
        let mut failed = false;
        let mut program_list_changed = false;
        let mut list_changed = true;
        match result {
            Ok(Completed::StartupScan(entries)) => self.startup.update(entries),
            Ok(Completed::StartupToggle(entry, outcome)) => {
                selected = self.startup.replace_entry(entry);
                if let Err(error) = outcome { self.set_error(&error); }
            }
            Ok(Completed::StartupRemove(Ok(result))) => {
                let cursor = self.startup_page.cursor();
                self.startup.update(result.entries);
                selected = cursor.and_then(|row| self.startup.visible_index(row));
                let (text, warning) = startup_removal_message(result.group, result.state_kept, result.backup);
                status_note = Some(text.clone());
                if warning { self.toast.push(text, true, Instant::now()); } else { self.notify(text); }
            }
            Ok(Completed::RegistryScan(issues)) => self.registry.update(issues, admin),
            Ok(Completed::RegistryApply(Ok(result))) => {
                self.registry.update(result.issues, admin);
                if let Some(error) = result.history_error {
                    self.pending_notice = Some((i18n::get("save.records.title"), i18n::fmt("save.history.failed", &[&action_error::error_text(&error)])));
                }
                let text = i18n::fmt(match result.backup {
                    engine::data::BackupStatus::Saved => "toast.fixed.saved",
                    engine::data::BackupStatus::NotKept => "toast.fixed",
                    engine::data::BackupStatus::Unconfirmed => "toast.fixed.unconfirmed",
                }, &[&result.fixed.to_string(), &result.total.to_string()]);
                status_note = Some(text.clone());
                if result.errors.is_empty() {
                    self.notify(text);
                } else {
                    let mut text = format!("{text}\n{}", i18n::fmt("msg.errors", &[&result.errors.len().to_string()]));
                    for (name, error) in result.errors.iter().take(5) {
                        text.push_str(&format!("\n{name} · {}", action_error::error_text(error)));
                    }
                    self.pending_error = Some(text);
                }
            }
            Ok(Completed::ProgramScan(rows)) => {
                self.programs.replace(rows);
                program_list_changed = true;
            }
            Ok(Completed::ProgramLaunch(name, outcome)) => {
                match outcome {
                    Ok(()) => {
                        let text = i18n::get("uninst.started");
                        self.notify(text.clone());
                        program_note = Some(text);
                    }
                    Err(error) if error.to_string() == engine::programs::ELEVATED_USER_ENTRY => {
                        self.pending_error = Some(i18n::fmt("uninst.elevated", &[&clean_run::ltr(&name)]));
                    }
                    Err(error) if error.raw_os_error() == Some(1223) => program_note = Some(action_error::error_text(&error)),
                    Err(error) => self.set_error(&error),
                }
                if program_note.is_none() { program_note = Some(i18n::get("msg.failed")); }
            }
            Ok(Completed::Tools(rows, outcome, restart)) => {
                let had_action = outcome.is_some() || restart;
                list_changed = self.tools != rows || (self.tools_page.is_empty() && !rows.is_empty());
                if list_changed {
                    self.tools = rows;
                } else if had_action {
                    self.row_buffer.clear_sprites();
                    self.tools_page.repaint();
                }
                match outcome {
                    Some(Ok(status)) if restart => self.followup = Some(Followup::Restart(status)),
                    other => self.report_notice(other),
                }
            }
            Ok(Completed::LogStarted(index, available, notice)) => {
                self.backups.update_log(index, available);
                self.report_notice(Some(notice));
                self.mark_dirty();
            }
            Ok(Completed::BackupScan(mut page, outcome, reload)) => {
                page.tab = self.backups.tab;
                if self.backups.location_changed(&page) {
                    self.delivery_scan = None;
                    self.cleaner.reset_location(self.backups.selection_changed(&page));
                    self.registry = Registry::default();
                    if self.dark != engine::settings::dark() { self.update_appearance(); }
                    self.overview.dismiss_warning(false);
                    self.row_buffer.clear_sprites();
                }
                list_changed = reload || !self.backups.same_data(&page);
                if list_changed {
                    self.backups = page;
                    self.measure_page_header();
                }
                if reload {
                    self.startup.invalidate();
                    engine::startup::invalidate_cache();
                    self.startup_preload = self.worker_event.spawn(engine::startup::list_cached).ok();
                }
                self.report_notice(outcome);
                if list_changed { self.mark_dirty(); }
            }
            Ok(Completed::BackupPrepared(tab, result)) => {
                list_changed = false;
                if tab.matches_view(self.page, self.backups.tab) && !self.dialog.active() {
                    match result {
                        Ok(prepared) if prepared.prompt().is_some() => self.followup = Some(Followup::Backup(tab, prepared)),
                        Ok(_) => self.notify(i18n::get("backups.empty")),
                        Err(error) => self.set_error(&error),
                    }
                }
            }
            Ok(Completed::StartupRemove(Err(error)) | Completed::RegistryApply(Err(error))) => {
                self.set_error(&error);
                if self.page == Page::Startup { selected = self.startup_page.selected(); } else { self.registry.update_summary(admin); }
            }
            _ => {
                if self.page == Page::Programs { program_note = Some(i18n::get("msg.failed")); }
                else if matches!(self.page, Page::Tools | Page::Backups) { self.pending_error = Some(i18n::get("msg.failed")); }
                else { failed = true; }
            }
        }
        match self.page {
            Page::Programs => {
                if program_list_changed { self.refresh_program_view(None); }
                if let Some(note) = program_note { self.program_status = note; }
                self.invalidate_program_status();
            }
            Page::Startup | Page::Registry | Page::Tools | Page::Backups if list_changed => self.refresh_list_page(true, selected),
            _ => {}
        }
        if failed { self.set_status(i18n::get("msg.failed")); }
        let status = match self.page {
            Page::Startup => Some(&mut self.startup.status),
            Page::Registry => Some(&mut self.registry.status),
            _ => None,
        };
        if let (Some(status), Some(note)) = (status, status_note) {
            status.push_str("  ·  ");
            status.push_str(&note);
        }
        self.sync_controls();
    }

    fn disk_action(&mut self, action: i32) {
        if !self.disk_idle() { return; }
        match action {
            1 if self.model.selected_kind() == Some(diskmap::Kind::Dir) => {
                if let Some(node) = self.model.selected { self.activate(Entry::Node(node)); }
            }
            2 => {
                if let Some((path, is_dir)) = self.model.reveal_target() {
                    engine::sys::reveal(&path, is_dir);
                }
            }
            3 | 4 => {
                if let Some(node) = self.model.selected {
                    self.show_view(if action == 3 { View::Duplicates } else { View::Programs }, Some(node));
                }
            }
            5 => {
                if let Some((path, _)) = self.model.reveal_target()
                    && crate::notice::copy_to_clipboard(self.hwnd, &path.to_string_lossy())
                {
                    self.notify(i18n::get("native.disk.copied"));
                }
            }
            6 => self.show_view(View::Duplicates, None),
            7 => {
                if self.model.up() { self.reflow_map(); }
                self.sync_page();
                self.animate_list_change();
            }
            8 => {
                if self.model.current() != 0 {
                    self.activate(Entry::Node(0));
                    self.animate_list_change();
                }
            }
            9 => self.start(),
            10 => self.show_view(View::Largest, None),
            11 => self.show_view(View::Programs, None),
            _ => {}
        }
    }

    fn set_disk_location(&mut self, folder: &std::path::Path, auto_scan: bool) {
        if !self.disk_idle() { return; }
        let changed = self.controls.path() != folder || self.model.tree().is_some_and(|tree| tree.root != folder);
        let index = self.controls.extras.places.iter().position(|(_, path)| path == folder);
        self.controls.extras.locations.select(index);
        self.controls.set_path(folder);
        self.close_disk_path(false);
        let restored = changed && self.swap_disk_model(folder);
        if changed {
            self.reflow_map();
            self.sync_page();
        }
        if auto_scan && (changed && !restored || self.model.tree().is_none()) {
            self.start();
        }
    }

    fn swap_disk_model(&mut self, folder: &std::path::Path) -> bool {
        if self.model.tree().is_some_and(|tree| tree.root == folder) { return true; }
        let cached = self.disk_cache.iter().position(|model| model.tree().is_some_and(|tree| tree.root == folder));
        let next = cached.map(|index| self.disk_cache.remove(index));
        let restored = next.is_some();
        let previous = std::mem::replace(&mut self.model, next.unwrap_or_default());
        self.model.hover(None);
        if let Some(root) = previous.tree().map(|tree| tree.root.clone()) {
            self.disk_cache.retain(|model| model.tree().is_none_or(|tree| tree.root != root));
            self.disk_cache.push(previous);
            if self.disk_cache.len() > DISK_CACHE { self.disk_cache.remove(0); }
        }
        restored
    }

    fn focus_related(&mut self, view: View, node: u32) {
        if let Some(entry) = self.model.related(view, node) { self.model.activate(entry); }
        else { self.model.status = i18n::get(if view == View::Duplicates { "native.disk.copies.none" } else { "native.disk.owner.none" }); }
    }

    fn show_view(&mut self, view: View, focus: Option<u32>) {
        if !self.disk_idle() {
            return;
        }
        if !self.controls.extras.narrow_details && size(self.layout.title).0 < scale(720, self.layout.dpi) {
            self.controls.extras.narrow_details = true;
            self.reflow_map();
        }
        self.model.show(view);
        self.controls.extras.views.select(Some(self.model.view as usize));
        if !self.model.needs_analysis(view) {
            if let Some(node) = focus { self.focus_related(view, node); }
            self.sync_page();
            return;
        }
        self.sync_page();
        let Some(tree) = self.model.tree().cloned() else { return };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (analysis, message) = match view {
            View::Duplicates => (Analysis::Duplicates, "disk.finding"),
            View::Programs => (Analysis::Owners, "disk.grouping"),
            _ => return,
        };
        self.launch(JobKind::Analysis(view, cancel, focus), i18n::get_ref(message), move || {
            Completed::Analysis(analysis.run(&tree, &worker_cancel))
        });
    }

    fn launch(&mut self, kind: JobKind, message: &str, work: impl FnOnce() -> Completed + Send + 'static) {
        let disk = matches!(kind, JobKind::Scan(_) | JobKind::Analysis(..));
        match self.worker_event.spawn(work) {
            Ok(rx) => {
                if disk { self.cancel_tile_press(); self.hover_tile(None); }
                else { self.model.hover(None); }
                if self.page == Page::Overview {
                    let status = match &kind {
                        JobKind::Drives(_) => overview::OverviewStatus::Key("native.overview.reading"),
                        JobKind::CleanScan => overview::OverviewStatus::Key("hero.busy.text"),
                        JobKind::CleanApply => overview::OverviewStatus::Key("status.cleaning"),
                        _ => overview::OverviewStatus::Custom(message.into()),
                    };
                    self.set_overview_status(status);
                } else {
                    self.set_status(message.into());
                }
                if matches!(kind, JobKind::Scan(_)) {
                    arm_timer(self.hwnd, TIMER, Duration::from_millis(80));
                }
                let slot = if disk { &mut self.disk_job } else { &mut self.job };
                debug_assert!(slot.is_none());
                *slot = Some(Job { kind, rx });
                if disk { self.update_disk_chrome(); }
            }
            Err(error) => {
                let message = i18n::fmt("native.work.failed", &[&action_error::error_text(&error)]);
                if matches!(self.page, Page::Tools | Page::Backups) { self.pending_error = Some(message); }
                else { self.set_status(message); }
            }
        }
        self.sync_controls();
    }

    fn finish_startup_preload(&mut self) {
        let Some(task) = &self.startup_preload else { return };
        let outcome = task.try_recv();
        if matches!(outcome, Err(TryRecvError::Empty)) { return; }
        self.startup_preload = None;
        if self.startup.loaded { return; }
        if let Ok(entries) = outcome { self.startup.update(entries); }
        if self.page == Page::Startup {
            self.refresh_list_page(false, None);
            if !self.startup.loaded { self.set_status(i18n::get("msg.failed")); }
        }
        if matches!(self.page, Page::Startup | Page::Overview) { self.sync_controls(); }
    }

    fn rest_in(&self, wait: Duration) { arm_timer(self.hwnd, REST_TIMER, wait); }

    fn rest(&mut self) {
        if self.job.is_some() || self.disk_job.is_some() { return; }
        let minimized = unsafe { IsIconic(self.hwnd) }.as_bool();
        if !minimized && let Some(wait) = rest_wait(LAST_INPUT.get(), Instant::now()) {
            self.rest_in(wait);
            return;
        }
        self.rested.set(true);
        paint::release_scratch();
        self.row_buffer.clear_sprites();
        self.list_layer = None;
        if minimized || self.page != Page::Disk { self.disk_map.release(); }
        if minimized {
            self.disk_cache = Vec::new();
            self.surface = None;
            self.backdrop = None;
        }
        release_memory();
    }

    fn unrest(&self) { if self.rested.replace(false) { self.rest_in(REST_AFTER); } }

    fn tick(&mut self) {
        let working = self.job.is_some() || self.disk_job.is_some() || self.startup_preload.is_some();
        self.finish_startup_preload();
        self.tick_disk();
        self.tick_job();
        if working && self.job.is_none() && self.disk_job.is_none() { self.rest_in(REST_AFTER); }
        let confirming = self.followup.is_some() || self.dialog.awaiting_choice();
        if self.job.is_none() && !confirming && Self::collect_delivery(&mut self.delivery_scan, &mut self.cleaner.targets) {
            self.cleaner.refresh_scan();
            self.row_buffer.clear_sprites();
            if self.page == Page::Clean { self.refresh_clean_view(true); }
            else if self.page == Page::Overview { self.sync_controls(); }
        }
    }

    fn tick_job(&mut self) {
        let Some(job) = &self.job else { return };
        let outcome = job.rx.try_recv();
        if matches!(outcome, Err(TryRecvError::Empty)) { return; }
        let job = self.job.take().unwrap();
        if matches!(job.kind, JobKind::CleanScan) {
            self.finish_clean_scan(outcome);
            return;
        }
        if matches!(self.page, Page::Programs | Page::Startup | Page::Registry | Page::Tools | Page::Backups) {
            self.finish_management(outcome);
            return;
        }
        if self.page == Page::Clean {
            let detail_job = matches!(job.kind, JobKind::CleanDetails(_, _));
            match (job.kind, outcome) {
                (JobKind::CleanApply, Ok(Completed::CleanApply(targets, result, drives))) => {
                    let warning = result.incomplete();
                    if !result.save_errors.is_empty() {
                        self.pending_notice = Some((i18n::get("save.records.title"), result.save_errors.join("\n\n")));
                    }
                    let notice = self.cleaner.finish_clean(targets, result);
                    self.toast.push(notice, warning, Instant::now());
                    self.overview.update(drives);
                    self.set_overview_status(overview::OverviewStatus::None);
                    self.show_controls();
                }
                (JobKind::CleanDetails(index, cancel), Ok(Completed::CleanDetails(rows))) => {
                    if !cancel.load(Ordering::Relaxed) { self.cleaner.show_details(index, rows); }
                }
                (JobKind::CleanDetails(index, _), _) => self.cleaner.fail_details(index),
                _ => { self.cleaner.set_status(i18n::get("msg.failed")); }
            }
            self.refresh_clean_view(detail_job);
            if detail_job && !self.clean_modal() { self.focus_clean_details(DetailFrame::Closed); }
            return;
        }
        if let JobKind::Drives(cancel) = &job.kind {
            if cancel.load(Ordering::Relaxed) {
                self.set_overview_status(overview::OverviewStatus::Key("msg.cancelled"));
            } else if let Ok(Completed::Drives(drives)) = outcome {
                self.overview.update(drives);
                self.set_overview_status(overview::OverviewStatus::None);
            } else {
                self.set_overview_status(overview::OverviewStatus::Key("native.overview.failed"));
            }
            self.sync_controls();
        }
    }

    fn tick_disk(&mut self) {
        let Some(job) = &self.disk_job else { return };
        let outcome = job.rx.try_recv();
        if matches!(outcome, Err(TryRecvError::Empty)) {
            if self.page == Page::Disk && let JobKind::Scan(progress) = &job.kind
                && !progress.cancel.load(Ordering::Relaxed)
            {
                self.model.status = i18n::fmt("disk.status.scanning", &[&progress.files.load(Ordering::Relaxed).to_string(),
                    &engine::data::format_size(progress.bytes.load(Ordering::Relaxed))]);
                self.invalidate_disk_status();
            }
            return;
        }
        let job = self.disk_job.take().unwrap();
        if matches!(job.kind, JobKind::Scan(_)) { unsafe { let _ = KillTimer(Some(self.hwnd), TIMER); } }
        if job.kind.cancel_flag().is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
            self.model.status = i18n::get("disk.cancelled");
        } else {
            match outcome {
                Ok(Completed::Scan(Ok(Some(snapshot)))) => {
                    self.model.load(snapshot);
                    if self.page == Page::Disk { self.reflow_map(); }
                }
                Ok(Completed::Scan(Err(error))) => self.model.status = i18n::fmt("native.disk.read.error", &[&action_error::error_text(&error)]),
                Ok(Completed::Analysis(Some(analysis))) => {
                    self.model.finish_analysis(analysis);
                    if let JobKind::Analysis(view, _, Some(node)) = job.kind { self.focus_related(view, node); }
                }
                Ok(_) => self.model.status = i18n::get("disk.cancelled"),
                Err(_) => self.model.status = i18n::get("msg.failed"),
            }
        }
        if self.model.needs_analysis(self.model.view)
            && let JobKind::Analysis(view, _, _) = job.kind
            && self.model.view == view
        {
            self.model.show(View::Folder);
        }
        if self.page == Page::Disk {
            self.sync_page();
        } else if self.page == Page::Overview {
            self.sync_controls();
        }
    }

    fn activate(&mut self, entry: Entry) {
        if self.model.activate(entry) {
            self.reflow_map();
        }
        self.sync_page();
    }

    fn row(&mut self, activate: bool) {
        if !self.disk_idle() {
            return;
        }
        let index = send(self.controls.rows, LB_GETCURSEL, 0, 0);
        let Some(row) = usize::try_from(index).ok().and_then(|i| self.model.rows.get(i)) else { return };
        if activate {
            if self.model.activate_row(row.entry) { self.reflow_map(); }
            self.sync_page();
        } else {
            let previous = self.model.selected;
            if let Entry::Node(node) = row.entry {
                self.model.select(node);
            } else {
                self.model.clear_selection(row.caption().replace('\t', "  ·  "));
            }
            self.invalidate_selection(previous);
        }
    }

    fn click(&mut self, x: i32, y: i32, twice: bool) -> bool {
        if self.clean_modal() {
            return !twice && self.cleaner.press_details(x, y);
        }
        if !self.disk_idle() { return false; }
        let tile = self.disk_map.tile_at(&self.tiles, x, y - motion::offset());
        let capture = self.tile_press.begin(tile, twice);
        self.hover_tile(tile);
        capture
    }

    fn release_tile(&mut self, x: i32, y: i32) -> bool {
        if self.clean_modal() {
            let in_client = paint::contains(rect(0, 0, self.layout.width, self.layout.height), x, y);
            let release = self.cleaner.release_details(x, y);
            if in_client && release == Some(true) { self.close_clean_details(); }
            return release.is_some();
        }
        let available = self.disk_idle();
        let tile = available.then(|| self.disk_map.tile_at(&self.tiles, x, y - motion::offset())).flatten();
        let (handled, click) = self.tile_press.finish(tile);
        if handled { self.hover_tile(tile); }
        if let Some((index, double)) = click
            && let Some(node) = self.tiles.get(index).and_then(|tile| tile.node)
        {
            if double {
                self.activate(Entry::Node(node));
            } else {
                let previous = self.model.selected;
                if self.model.select(node) {
                    self.sync_selection();
                    self.invalidate_selection(previous);
                }
            }
        }
        handled
    }

    fn cancel_tile_press(&mut self) {
        self.cleaner.cancel_detail_press();
        if self.tile_press.cancel() {
            self.hover_tile(self.tile_feedback.focus().hot);
            shell::release_capture(self.hwnd);
        }
    }

    fn update_tile_feedback(&mut self, focus: disk::TileFocus) {
        let offset = motion::offset();
        let hwnd = self.hwnd;
        let animate = self.animates() && !self.quiet();
        self.tile_feedback.set(focus, &self.tiles, self.layout.dpi, animate, |area| invalidate_area(hwnd, motion::translated(area, offset)));
    }

    fn hover_tile(&mut self, tile: Option<usize>) {
        let pressed = self.tile_press.held_at(tile);
        let focus = disk::TileFocus { hot: tile, pressed, ..self.tile_feedback.focus() };
        self.update_tile_feedback(focus);
        let node = tile.and_then(|index| self.tiles.get(index)?.node);
        if self.model.hover(node) { self.invalidate_disk_status(); }
    }

    fn refresh_tile_selection(&mut self) {
        let selected = self.model.selected.and_then(|node| self.tiles.iter().position(|tile| tile.node == Some(node)));
        self.update_tile_feedback(disk::TileFocus { selected, ..self.tile_feedback.focus() });
    }

    fn update_hover(&mut self, point: Option<(i32, i32)>) {
        let now = Instant::now();
        if point.is_none() { self.tracking_mouse = false; }
        let animates = self.animates() && !self.quiet();
        if self.page == Page::Clean {
            let hovered = point.is_some_and(|(x, y)| animates && !self.cleaner.in_details() && self.cleaner.status_hit(&self.layout, self.cleaning_page(), x, y - motion::offset()));
            if self.cleaner.hover_status(hovered, now) { self.invalidate_page_area(self.cleaner.status_area(&self.layout)); }
            if hovered && !self.tracking_mouse { self.tracking_mouse = shell::track_leave(self.hwnd); }
            return;
        }
        if let Some((motion, status)) = self.status_marquee() {
            let hovered = point.is_some_and(|(x, y)| animates && paint::contains(status, x, y - motion::offset()));
            if motion.borrow_mut().hover(hovered.then_some(0), now) { self.invalidate_page_area(status); }
            if hovered && !self.tracking_mouse { self.tracking_mouse = shell::track_leave(self.hwnd); }
            return;
        }
        if let Some((x, y)) = point {
            if !self.disk_idle() { return; }
            let y = y - motion::offset();
            let tile = self.disk_map.tile_at(&self.tiles, x, y);
            let detail = (self.animates() && self.model.selection_info.is_some())
                .then(|| self.controls.detail_labels().and_then(|labels| labels.iter().position(|&area| paint::contains(area, x, y))))
                .flatten();
            self.hover_disk_detail(detail);
            if (tile.and_then(|index| self.tiles.get(index)?.node).is_some() || detail.is_some()) && !self.tracking_mouse {
                self.tracking_mouse = shell::track_leave(self.hwnd);
            }
            self.hover_tile(tile);
        } else {
            self.hover_disk_detail(None);
            self.hover_tile(None);
        }
    }

    fn hover_disk_detail(&mut self, label: Option<usize>) {
        if self.disk_detail_motion.get_mut().hover(label, Instant::now()) && let Some(labels) = self.controls.detail_labels() {
            for area in labels { self.invalidate_page_area(area); }
        }
    }

    fn invalidate_selection(&mut self, previous: Option<u32>) {
        if self.model.selected != previous { *self.disk_detail_motion.get_mut() = rows::RowMarquees::default(); }
        self.refresh_tile_selection();
        self.update_disk_chrome();
    }

    fn list_group_area(&self) -> Option<RECT> {
        match self.page {
            Page::Programs => self.program_page.group_area(&self.layout),
            Page::Startup => self.startup_page.group_area(&self.layout),
            Page::Registry => self.registry_page.group_area(&self.layout),
            Page::Tools => self.tools_page.group_area(&self.layout),
            Page::Backups => self.backup_view.group_area(&self.layout),
            _ => None,
        }
    }

    fn sync_backdrop(&mut self, w: i32, h: i32, theme: Theme) -> (bool, bool, Option<skin::BackdropLayer>) {
        let acrylic = acrylic::painting();
        if acrylic != self.backdrop_acrylic {
            self.backdrop_acrylic = acrylic;
            self.backdrop_dirty = true;
            self.base_dirty = true;
        }
        if self.surface.as_ref().is_none_or(|s| (s.width, s.height) != (w, h)) {
            self.surface = Surface::new(w, h).ok();
            self.base_dirty = true;
        }
        let new_size = self.backdrop.as_ref().is_none_or(|s| (s.width, s.height) != (w, h));
        if !new_size && !self.backdrop_dirty { return (false, false, None); }
        let base = if self.base_dirty { self.surface.as_mut() } else { None };
        let preparing = base.is_some();
        if new_size {
            self.backdrop = skin::backdrop_surface(w, h, self.layout.dpi, theme, base);
        } else if let Some(backdrop) = &mut self.backdrop
            && !skin::repaint_backdrop(backdrop, self.layout.dpi, theme, base)
        {
            self.backdrop = None;
        }
        self.backdrop_dirty = false;
        let prev_list = self.list_layer.take();
        self.row_buffer.clear_sprites();
        self.disk_map.invalidate();
        (true, preparing && self.backdrop.is_some(), prev_list)
    }

    fn render_base(&self, ctx: PaintCtx<'_>, disk: Option<&disk::Bounds>, group: skin::ListGroup<'_>,
        modal: bool, loading: bool, memory: Option<&mut Surface>, base_prepared: bool)
    {
        let logo = HICON(unsafe { GetClassLongPtrW(self.hwnd, GCLP_HICON) } as *mut c_void);
        let admin = self.admin();
        if !base_prepared && self.backdrop.as_ref().is_none_or(|s| s.blit(ctx.dc, rect(0, 0, ctx.layout.width, ctx.layout.height)).is_err()) {
            skin::backdrop(ctx.dc, ctx.layout.width, ctx.layout.height, ctx.dpi(), ctx.theme);
        }
        self.navigation.draw(ctx.dc, ctx.layout, ctx.theme, admin, logo);
        if modal {
            self.navigation.draw_behind_modal(ctx.dc, ctx.layout, ctx.theme, admin, unsafe { IsZoomed(self.hwnd) }.as_bool(), self.page);
        }
        match self.page {
            Page::Overview => self.overview.draw(ctx, loading),
            Page::Clean => self.cleaner.draw(ctx, memory),
            Page::Disk => disk::draw_base(ctx, disk.unwrap(), &self.model, &self.tiles, self.disk_map.layer()),
            Page::Startup => self.startup_page.draw(ctx, &self.startup, loading, group),
            Page::Registry => self.registry_page.draw(ctx, &self.registry, loading, group),
            Page::Programs => self.program_page.draw(ctx, self.programs.loaded, loading, group),
            Page::Tools => self.tools_page.draw(ctx, group),
            Page::Backups => self.backup_view.draw(ctx, &self.backups, group),
        }
    }

    fn patch_list(&self, surface: &mut Surface, backdrop: &Surface, panel: RECT, group: skin::ListGroup<'_>, theme: Theme) -> bool {
        let footer = match self.page {
            Page::Programs => Some(self.program_page.footer_area(&self.layout)),
            Page::Startup => Some(self.startup_page.footer_area(&self.layout)),
            Page::Registry => Some(self.registry_page.footer_area(&self.layout)),
            _ => None,
        }.map(|f| skin::panel_shadow_bounds(f, self.layout.dpi));
        group.repaint_region(surface, backdrop, panel, footer, &self.layout, theme, |surface, area, overlap| match self.page {
            Page::Programs => self.program_page.patch_chrome(surface, area, &self.layout, theme, overlap),
            Page::Startup => self.startup_page.patch_chrome(surface, area, &self.layout, theme, overlap),
            Page::Registry => self.registry_page.patch_chrome(surface, area, &self.layout, theme, overlap),
            Page::Backups => self.backup_view.patch_chrome(surface, area, &self.layout, theme),
            _ => {}
        })
    }

    fn paint_client(&mut self, dc: HDC, damage: RECT) -> (bool, Option<RECT>) {
        let (w, h) = (self.layout.width, self.layout.height);
        if dc.is_invalid() || w <= 0 || h <= 0 { return (false, None); }
        let theme = self.theme();
        motion::calm(!self.animates());
        let (backdrop_changed, base_prepared, prev_list) = self.sync_backdrop(w, h, theme);
        let animation_ms = (self.animation_enabled && !theme.contrast).then(|| self.animation_epoch.elapsed().as_millis() as u64);
        let scanning = self.scanning_overview();
        let loading = self.loading();
        let modal = self.clean_modal();
        let disk_bounds = (self.page == Page::Disk).then(|| self.controls.bounds(&self.layout, &self.model));
        let mut repaint_disk = None;
        if let (Some(bounds), Some(backdrop)) = (&disk_bounds, &self.backdrop)
            && self.disk_map.prepare(bounds, backdrop, &self.fonts, &self.tiles, theme)
        {
            if !self.base_dirty { repaint_disk = Some(bounds.map_panel); }
            self.base_dirty = true;
        }
        let dirty = self.base_dirty || self.list_group_dirty;
        let list_panel = dirty.then(|| self.list_group_area()).flatten();
        let list_opacity = self.list_opacity();
        if let Some(backdrop) = &self.backdrop && let Some(area) = list_panel
            && self.list_layer.as_ref().is_none_or(|layer| !layer.matches(area))
        {
            let previous = self.list_layer.take().or(prev_list);
            self.list_layer = skin::group_layer(backdrop, area, self.layout.dpi, theme, previous);
        }
        let list_group = skin::ListGroup { layer: self.list_layer.as_ref(), opacity: list_opacity };
        let list_page = matches!(self.page, Page::Tools | Page::Programs | Page::Startup | Page::Registry | Page::Backups);
        let can_patch = self.list_group_dirty && !self.base_dirty && !backdrop_changed
            && list_page && list_panel.is_some_and(|panel| self.painted_list_group == Some((self.page, panel)))
            && acrylic::alpha_valid();
        let ctx = PaintCtx { dc, fonts: &self.fonts, palette: &self.palette, layout: &self.layout, theme };
        let offset = motion::offset();
        let now = Instant::now();
        let mut details_painted = false;
        let mut slide_failed = false;
        if self.surface.is_some() {
            if dirty {
                let mut surface = self.surface.take().unwrap();
                let patched = can_patch && list_panel.zip(self.backdrop.as_ref())
                    .is_some_and(|(panel, backdrop)| self.patch_list(&mut surface, backdrop, panel, list_group, theme));
                if !patched {
                    self.render_base(ctx.with_dc(surface.dc), disk_bounds.as_ref(), list_group, modal, loading, Some(&mut surface), base_prepared);
                    self.painted_loading = loading;
                }
                self.surface = Some(surface);
                self.list_group_dirty = false;
                self.painted_list_group = list_panel.filter(|_| list_page).map(|panel| (self.page, panel));
                self.base_dirty = false;
                Surface::flush_gdi();
            }
            let surface = self.surface.as_ref().unwrap();
            if modal && offset == 0 {
                details_painted = self.cleaner.draw_detail_motion(dc, damage, &self.fonts, theme, now, Some(surface));
            }
            let blitted = if details_painted { Ok(()) }
            else if offset != 0 && let Some(backdrop) = &self.backdrop {
                motion::blit_page(surface, backdrop, dc, damage, motion::page_area(&self.layout), offset)
            } else { surface.blit(dc, damage) };
            if blitted.is_err() {
                slide_failed = offset != 0;
                self.render_base(ctx, disk_bounds.as_ref(), list_group, modal, loading, None, false);
            }
        } else {
            slide_failed = offset != 0;
            self.render_base(ctx, disk_bounds.as_ref(), list_group, modal, loading, None, false);
        }
        if !modal {
            self.navigation.draw_selection(dc, damage, theme);
            shell::draw_button_shadows(self.hwnd, dc, damage, self.layout.dpi, theme);
        }
        let shifted = offset != 0 && !slide_failed && unsafe { OffsetViewportOrgEx(dc, 0, offset, None) }.as_bool();
        slide_failed |= offset != 0 && !shifted;
        let damage = if shifted { motion::translated(damage, -offset) } else { damage };
        let job_busy = self.job.is_some();
        let job_phase = animation_ms.filter(|_| job_busy);
        match self.page {
            Page::Overview => {
                let page = motion::translated(motion::page_area(&self.layout), if shifted { -offset } else { 0 });
                let saved = unsafe { SaveDC(dc) };
                if saved != 0 { unsafe { IntersectClipRect(dc, page.left, page.top, page.right, page.bottom); } }
                self.overview.draw_status(ctx, scanning);
                self.overview.draw_ring_text(ctx, scanning);
                if saved != 0 { unsafe { let _ = RestoreDC(dc, saved); } }
                self.overview.draw_motion(self.hwnd, dc, self.layout.dpi, theme, animation_ms, scanning);
            }
            Page::Clean if !modal => {
                self.cleaner.draw_status(ctx, self.cleaning_page());
                if self.cleaning_page() { self.cleaner.draw_progress(dc, &self.layout, theme, animation_ms); }
            }
            Page::Clean => if !details_painted { self.cleaner.draw_detail_motion(dc, damage, &self.fonts, theme, now, None); },
            Page::Startup => self.startup_page.draw_status(ctx, &self.startup, damage, job_busy, job_phase),
            Page::Registry => self.registry_page.draw_status(ctx, &self.registry.status, damage, job_busy, job_phase),
            Page::Programs => self.program_page.draw_status(ctx, &self.program_status, &self.programs, self.admin(), job_busy, damage, job_phase),
            Page::Tools => {}
            Page::Backups => self.backup_view.draw_status(ctx, damage, job_busy),
            Page::Disk => {
                let busy = self.disk_job.is_some();
                self.controls.extras.locations.draw(dc, damage, theme);
                self.controls.extras.views.draw(dc, damage, theme);
                let intro_alpha = self.map_intro.filter(|_| !theme.contrast && self.animation_enabled)
                    .map_or(255, |intro| motion::level(intro.sample_to_rest(now).0 as f32));
                disk::draw_overlay(ctx, disk_bounds.as_ref().unwrap(), &self.model, &self.tiles, damage, busy,
                    animation_ms.filter(|_| busy), animation_ms.map(|_| &self.disk_detail_motion),
                    self.disk_map.overlay(&self.tile_feedback), intro_alpha, &self.map_intro_scratch);
            }
        }
        if shifted { unsafe { let _ = OffsetViewportOrgEx(dc, 0, -offset, None); } }
        (slide_failed, repaint_disk)
    }

    fn update_page_alpha(&mut self, alpha: u8) {
        if self.page_alpha == alpha { return; }
        self.page_alpha = alpha;
        invalidate_area(self.hwnd, motion::page_area(&self.layout));
        motion::invalidate_page_controls();
    }

    fn fade_page(&self, surface: &mut Surface, damage: RECT, buffer_origin: POINT, client_origin: POINT, flush: bool) -> Option<paint::ValidatedAlpha> {
        if self.page_alpha == 255 { return None; }
        let Some(backdrop) = &self.backdrop else {
            acrylic::fail();
            return None;
        };
        let page = motion::page_area(&self.layout);
        let clipped = RECT {
            left: damage.left.max(page.left - client_origin.x),
            top: damage.top.max(page.top - client_origin.y),
            right: damage.right.min(page.right - client_origin.x),
            bottom: damage.bottom.min(page.bottom - client_origin.y),
        };
        let (w, h) = size(clipped);
        if w <= 0 || h <= 0 { return None; }
        let source = POINT { x: clipped.left + client_origin.x, y: clipped.top + client_origin.y };
        let area = rect(clipped.left + buffer_origin.x, clipped.top + buffer_origin.y, w, h);
        if acrylic::painting() {
            let checked = surface.fade_region_checked_mode(area, backdrop, source, self.page_alpha, flush);
            if checked.is_none() { acrylic::fail(); }
            return checked;
        }
        surface.fade_region_opaque(area, backdrop, source, self.page_alpha, flush);
        None
    }

    fn paint(&mut self) {
        let mut info = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(self.hwnd, &mut info) };
        let drawable = !dc.is_invalid() && self.layout.width > 0 && self.layout.height > 0;
        let mut pass = (false, None);
        if drawable {
            let alpha = self.acrylic_enabled.get();
            if alpha || self.page_alpha < 255 {
                let frame = self.acrylic_frame.clone();
                let damage = RECT { left: info.rcPaint.left.max(0), top: info.rcPaint.top.max(0),
                    right: info.rcPaint.right.min(self.layout.width), bottom: info.rcPaint.bottom.min(self.layout.height) };
                let clear = alpha && self.surface.is_none();
                let drawn = frame.draw_mode(dc, damage, clear, alpha, |surface, origin| {
                    pass = self.paint_client(surface.dc, damage);
                    self.fade_page(surface, damage, origin, POINT::default(), true)
                });
                if !drawn {
                    self.acrylic_frame = acrylic::PaintBuffer::default();
                    if alpha { self.fail_acrylic(); }
                    pass = self.paint_client(dc, info.rcPaint);
                }
            } else {
                pass = self.paint_client(dc, info.rcPaint);
            }
        }
        let (slide_failed, repaint_disk) = pass;
        let (paint_width, paint_height) = size(info.rcPaint);
        let painted = drawable && paint_width > 0 && paint_height > 0;
        if painted { self.unrest(); }
        #[cfg(test)]
        idle_tests::PAINTS[0].fetch_add(usize::from(painted), Ordering::Relaxed);
        let painted_page = painted && !slide_failed && self.transition.as_ref().is_some_and(Transition::awaiting_paint)
            && motion::page_painted(dc, &self.layout, info.rcPaint);
        unsafe { let _ = EndPaint(self.hwnd, &info); }
        if slide_failed { self.finish_page_animation(true); }
        if let Some(area) = repaint_disk { invalidate_area(self.hwnd, motion::translated(area, motion::offset())); }
        let now = Instant::now();
        let revealed = painted_page && self.transition.as_mut().is_some_and(|transition| transition.presented(now));
        if revealed { self.update_row_gate(now); }
    }

    fn control_background(&self, control: HWND) -> Option<(&Surface, POINT)> {
        let mut bounds = RECT::default();
        unsafe { GetWindowRect(control, &mut bounds) }.ok()?;
        let mut origin = POINT { x: bounds.left, y: bounds.top };
        if !unsafe { ScreenToClient(self.hwnd, &mut origin) }.as_bool() { return None; }
        origin.y -= motion::control_offset(control);
        Some((self.surface.as_ref().or(self.backdrop.as_ref())?, origin))
    }

    fn edit_brush(&self, control: HWND, dc: HDC, enabled: bool) -> Option<HBRUSH> {
        if control == self.controls.path {
            let ink = if enabled { self.palette.text } else { self.palette.secondary };
            return acrylic::edit_brush(dc, ink);
        }
        if self.page != Page::Programs || self.program_page.search != control { return None; }
        let theme = self.theme();
        let ink = skin::color(if enabled { theme.text } else { theme.muted });
        if let Some(brush) = acrylic::edit_brush(dc, ink) { return Some(brush); }
        let brush = HBRUSH(unsafe { GetStockObject(HOLLOW_BRUSH) }.0);
        if brush.is_invalid() { return None; }
        let (surface, origin) = self.control_background(control)?;
        let mut bounds = RECT::default();
        unsafe { GetClientRect(control, &mut bounds) }.ok()?;
        surface.copy(dc, bounds, origin.x, origin.y).ok()?;
        unsafe {
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, ink);
        }
        Some(brush)
    }

    fn paint_control(&self, client: Option<HWND>, target: HDC, damage: RECT, draw: impl Fn(HDC) -> bool) -> bool {
        self.paint_control_mode(client, target, damage, true, draw)
    }

    fn paint_control_mode(&self, client: Option<HWND>, target: HDC, damage: RECT, clear: bool, draw: impl Fn(HDC) -> bool) -> bool {
        #[cfg(test)]
        idle_tests::PAINTS[1].fetch_add(1, Ordering::Relaxed);
        let (width, height) = size(damage);
        let alpha = self.acrylic_enabled.get();
        if width > 0 && height > 0 {
            let mut clip = RECT::default();
            let region = unsafe { GetClipBox(target, &mut clip) };
            if region == NULLREGION { return true; }
            let damage = if region.0 > NULLREGION.0 {
                RECT { left: damage.left.max(clip.left), top: damage.top.max(clip.top),
                    right: damage.right.min(clip.right), bottom: damage.bottom.min(clip.bottom) }
            } else { damage };
            if damage.left >= damage.right || damage.top >= damage.bottom { return true; }
            let origin = (self.page_alpha < 255).then(|| client.filter(|&hwnd| motion::is_page_control(hwnd)).and_then(|hwnd| {
                let mut origin = POINT::default();
                unsafe { ClientToScreen(hwnd, &mut origin).as_bool() && ScreenToClient(self.hwnd, &mut origin).as_bool() }
                    .then_some(origin)
            })).flatten();
            let mut handled = None;
            self.unrest();
            let presented = self.acrylic_control.draw_in_client_mode(client, target, damage, alpha && clear, alpha, |surface, offset| {
                let _active_surface = ActiveSurfaceGuard::enter(surface, offset, damage, alpha);
                handled = Some(draw(surface.dc));
                if handled == Some(true) && let Some(origin) = origin {
                    let flush = !alpha || ACTIVE_SURFACE.get().is_some_and(|active| !active.flushed);
                    self.fade_page(surface, damage, offset, origin, flush)
                } else { None }
            });
            if handled == Some(false) { return false; }
            if presented { return true; }
            if alpha { self.fail_acrylic(); }
        }
        draw(target)
    }

    fn paint_row_background(&self, control: HWND, dc: HDC, area: RECT) {
        if let Some(mut active) = ACTIVE_SURFACE.get() && active.dc == dc {
            if !active.flushed {
                Surface::flush_gdi();
                active.flushed = true;
            }
            let clip = RECT {
                left: active.clip.left.max(area.left + active.offset.x),
                top: active.clip.top.max(area.top + active.offset.y),
                right: active.clip.right.min(area.right + active.offset.x),
                bottom: active.clip.bottom.min(area.bottom + active.offset.y),
            };
            let dx = area.left + active.offset.x;
            let dy = area.top + active.offset.y;
            let copied = self.control_background(control).is_some_and(|(surface, origin)| unsafe {
                paint::copy_rect_raw(active.bits, active.width, active.height, clip,
                    dx, dy, surface, POINT { x: origin.x + area.left, y: origin.y + area.top })
            });
            if !copied {
                if !self.control_background(control).is_some_and(|(surface, origin)| {
                    surface.copy(dc, area, origin.x + area.left, origin.y + area.top).is_ok()
                }) {
                    paint::fill(dc, area, self.palette.base);
                }
                active.flushed = false;
            }
            ACTIVE_SURFACE.set(Some(active));
            return;
        }
        if !self.control_background(control).is_some_and(|(surface, origin)| {
            surface.copy(dc, area, origin.x + area.left, origin.y + area.top).is_ok()
        }) {
            paint::fill(dc, area, self.palette.base);
        }
    }

    fn paint_item(&self, item: &DRAWITEMSTRUCT) -> bool {
        let list = (item.CtlType == windows::Win32::UI::Controls::ODT_LISTBOX).then_some(item.hwndItem);
        if self.acrylic_enabled.get() && self.page_alpha == 255 && list.is_some()
            && (matches!(self.page, Page::Programs | Page::Startup | Page::Registry | Page::Tools)
                || self.page == Page::Backups && self.job.is_none())
            && let Some(pose) = self.row_intro.as_ref().and_then(|rows| rows.pose(item, self.layout.dpi))
            && self.draw_button(item, ItemPaint::EnteringRow(pose))
        {
            return true;
        }
        let skip_clear = list.is_some()
            && self.surface.is_some()
            && self.row_sprite_key(item, self.row_intro.as_ref().and_then(|rows| rows.pose(item, self.layout.dpi)),
                item.rcItem.right - item.rcItem.left, item.rcItem.bottom - item.rcItem.top, false).is_some();
        self.paint_control_mode((!item.hwndItem.is_invalid()).then_some(item.hwndItem), item.hDC, item.rcItem, !skip_clear, |dc|
            self.draw_button(&DRAWITEMSTRUCT { hDC: dc, ..*item }, ItemPaint::Control))
    }

    fn draw_button(&self, item: &DRAWITEMSTRUCT, target: ItemPaint) -> bool {
        let background_ready = matches!(target, ItemPaint::ScrolledList | ItemPaint::BufferedList);
        let scrolling = matches!(target, ItemPaint::ScrolledList);
        let navigation_item = item.CtlType == windows::Win32::UI::Controls::ODT_BUTTON
            && (u32::from(shell::PAGE_FIRST)..=u32::from(shell::CLOSE)).contains(&item.CtlID);
        let page_item = match self.page {
            Page::Overview => Overview::owns_item(item),
            Page::Clean => Cleaner::owns_item(item),
            Page::Disk => self.controls.owns_item(item),
            Page::Programs => ProgramPage::owns_item(item),
            Page::Startup => StartupPage::owns_item(item),
            Page::Registry => RegistryPage::owns_item(item),
            Page::Tools => item.CtlID == u32::from(tools::LIST),
            Page::Backups => BackupView::owns_item(item),
        };
        if !navigation_item && !page_item { return false; }
        motion::calm(!self.animates());
        let theme = self.theme();
        let pose = match target {
            ItemPaint::EnteringRow(pose) => Some(pose),
            _ => self.row_intro.as_ref().and_then(|rows| rows.pose(item, self.layout.dpi)),
        };
        let source = (!background_ready || pose.is_some()).then(|| self.control_background(item.hwndItem)).flatten()
            .map(|(surface, origin)| (surface, POINT { x: origin.x + item.rcItem.left, y: origin.y + item.rcItem.top }));
        if !navigation_item && self.page == Page::Overview && let Some((background, origin)) = source
            && item.CtlID == u32::from(TOP_ITEMS)
            && self.overview.draw_top_motion(item, &self.fonts, theme, background, origin, &self.row_buffer)
        {
            return true;
        }
        let draw = |item: &DRAWITEMSTRUCT| shell::with_row_text(item, self.fonts.dpi,
            self.animation_enabled && !theme.contrast, |labels| {
            if navigation_item {
                let state = shell::ButtonState::read(item);
                self.navigation.draw_button(item, self.layout.dpi, theme, self.requested_page(), unsafe { IsZoomed(self.hwnd) }.as_bool(), &state);
                return;
            }
            let admin = self.admin();
            let idle = self.job.is_none();
            match self.page {
                Page::Overview => self.overview.draw_item(item, &self.fonts, theme,
                    self.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::Drives(_)))),
                Page::Clean => self.cleaner.draw_item(item, &self.fonts, theme, labels),
                Page::Programs => self.program_page.draw_item(item, &self.fonts, theme, &self.programs, admin, labels),
                Page::Startup => self.startup_page.draw_item(item, &self.fonts, theme, &self.startup, admin, idle, labels),
                Page::Registry => self.registry_page.draw_item(item, &self.fonts, theme, &self.registry, admin, labels),
                Page::Tools => {
                    let busy = self.job.as_ref().and_then(|job| match job.kind {
                        JobKind::ToolWrite(id) => Some(id),
                        _ => None,
                    });
                    self.tools_page.draw_item(item, &self.fonts, theme, &self.tools, busy, labels);
                }
                Page::Backups => self.backup_view.draw_item(item, &self.fonts, theme, idle, labels),
                Page::Disk => disk::draw_item(item, &self.fonts, theme, &self.model, self.disk_job.is_some(), &self.controls.extras, labels),
            }
        });
        if let ItemPaint::EnteringRow(pose) = target {
            return source.is_some_and(|(background, origin)|
                self.row_buffer.present_alpha_sprite(background, origin, item, pose,
                    self.row_sprite_key(item, Some(pose), item.rcItem.right - item.rcItem.left, item.rcItem.bottom - item.rcItem.top, false),
                    &draw));
        }
        if let Some(done) = self.draw_row_sprite(item, pose, source, background_ready, scrolling, &draw) {
            return done;
        }
        let buffered = source.zip(pose).is_some_and(|((background, origin), pose)|
            self.row_buffer.draw(background, origin, item, pose, draw));
        if !buffered {
            if !background_ready && !source.is_some_and(|(surface, origin)| surface.copy(item.hDC, item.rcItem, origin.x, origin.y).is_ok()) {
                paint::fill(item.hDC, item.rcItem, self.palette.base);
            }
            draw(item);
        }
        if let Some(mut active) = ACTIVE_SURFACE.get() {
            active.flushed = false;
            ACTIVE_SURFACE.set(Some(active));
        }
        if !navigation_item && self.page == Page::Backups && item.CtlID == u32::from(backups::LIST) && self.job.is_some() {
            self.backup_view.draw_row_progress(item, &self.layout, theme);
        }
        true
    }

    fn row_sprite_key(&self, item: &DRAWITEMSTRUCT, pose: Option<rows::RowPose>, w: i32, h: i32, scrolling: bool) -> Option<rows::RowSpriteKey> {
        if item.CtlType != windows::Win32::UI::Controls::ODT_LISTBOX
            || item.itemID == u32::MAX
            || (self.page == Page::Clean && item.CtlID != u32::from(clean::LIST))
            || (self.page == Page::Disk && item.CtlID != u32::from(ROWS))
            || !matches!(self.page, Page::Clean | Page::Disk | Page::Programs | Page::Startup | Page::Registry | Page::Tools | Page::Backups)
            || self.job.as_ref().is_some_and(|job| !(self.page == Page::Tools && matches!(job.kind, JobKind::ManagedRead)))
            || self.disk_job.is_some()
        {
            return None;
        }
        let animating = pose.is_some()
            || self.row_intro.as_ref().is_some_and(|rows| rows.any_active(self.layout.dpi))
            || self.list_opacity() < 255
            || self.page_alpha < 255
            || scrolling;
        if !animating || shell::row_sprite_dynamic(item) {
            return None;
        }
        Some(rows::RowSpriteKey {
            app: self as *const Self as usize,
            page: self.page as u8,
            ctl_id: item.CtlID,
            item_id: item.itemID,
            item_state: item.itemState.0,
            w,
            h,
            dpi: self.layout.dpi,
            dark: self.dark,
            night_bits: self.theme_night.to_bits(),
            busy: false,
        })
    }

    fn draw_row_sprite(&self, item: &DRAWITEMSTRUCT, pose: Option<rows::RowPose>,
        source: Option<(&Surface, POINT)>, background_ready: bool, scrolling: bool, draw: &impl Fn(&DRAWITEMSTRUCT)) -> Option<bool>
    {
        let mut active = ACTIVE_SURFACE.get()?;
        if active.dc != item.hDC { return None; }
        let (w, h) = size(item.rcItem);
        let key = self.row_sprite_key(item, pose, w, h, scrolling)?;
        if w <= 0 || h <= 0 { return Some(true); }
        let clip = RECT {
            left: active.clip.left.max(item.rcItem.left + active.offset.x),
            top: active.clip.top.max(item.rcItem.top + active.offset.y),
            right: active.clip.right.min(item.rcItem.right + active.offset.x),
            bottom: active.clip.bottom.min(item.rcItem.bottom + active.offset.y),
        };
        if !background_ready {
            let copied = source.is_some_and(|(surface, origin)| unsafe {
                paint::copy_rect_raw(active.bits, active.width, active.height, clip,
                    item.rcItem.left + active.offset.x, item.rcItem.top + active.offset.y, surface, origin)
            });
            if !copied {
                if !source.is_some_and(|(surface, origin)| surface.copy(item.hDC, item.rcItem, origin.x, origin.y).is_ok()) {
                    paint::fill(item.hDC, item.rcItem, self.palette.base);
                }
                active.flushed = false;
            }
        }
        if pose.is_some_and(rows::RowPose::hidden) {
            if !active.flushed { ACTIVE_SURFACE.set(Some(active)); }
            return Some(true);
        }
        let opacity = pose.map_or(255, rows::RowPose::alpha);
        let lift = pose.map_or(0, rows::RowPose::lift);
        let dx = item.rcItem.left + active.offset.x;
        let dy = item.rcItem.top + active.offset.y + lift;
        let ok = self.row_buffer.composite_sprite(
            key, item, active.bits, active.width, active.height, clip, dx, dy, opacity,
            || if !active.flushed {
                Surface::flush_gdi();
                active.flushed = true;
            },
            |local| draw(local),
        );
        ACTIVE_SURFACE.set(Some(active));
        ok.then_some(true)
    }

    fn key(&mut self, target: HWND, press: KeyPress) -> bool {
        if self.page == Page::Clean {
            match self.cleaner.detail_key(press) {
                clean::DetailKey::Pass => {}
                clean::DetailKey::Consume => return true,
                clean::DetailKey::Close => return self.close_clean_details(),
                clean::DetailKey::FinishOpening => {
                    self.advance_clean_details(Instant::now(), false);
                    return true;
                }
            }
        }
        let key = low(press.code);
        let ctrl = || unsafe { GetKeyState(i32::from(VK_CONTROL.0)) < 0 && GetKeyState(i32::from(VK_MENU.0)) >= 0 };
        if key == VK_ESCAPE.0 {
            if press.repeated { return true; }
            if self.disk_idle() && self.close_disk_path(true) { return true; }
            return self.cancel();
        }
        if key == VK_F6.0 && self.toggle_disk_details() { return true; }
        if key == VK_L.0 && ctrl() && self.edit_disk_path() { return true; }
        if key == VK_F5.0 {
            match self.page {
                Page::Overview => self.refresh_drives(),
                Page::Programs => self.program_command(programs::REFRESH),
                Page::Startup => self.startup_command(startup::REFRESH),
                Page::Registry => self.registry_command(registry::SCAN),
                Page::Tools if self.page_idle(Page::Tools) => self.tools_work(None),
                Page::Backups if self.page_idle(Page::Backups) => {
                    self.launch(JobKind::ManagedRead, &i18n::get("status.scanning"), || Completed::BackupScan(BackupPage::load(), None, false));
                }
                _ => return false,
            }
            return true;
        }
        if self.page == Page::Clean && target == self.cleaner.control(clean::LIST) {
            let moves = [VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_PRIOR, VK_NEXT, VK_HOME, VK_END].iter().any(|known| known.0 == key);
            if moves && (self.job.is_some() || self.cleaner.move_category(key)) { return true; }
            if key == VK_SPACE.0 { return press.once(|| self.clean_command(clean::TOGGLE)); }
            if key == VK_RETURN.0 { return press.once(|| self.clean_command(clean::LIST)); }
        }
        if self.page == Page::Tools && target == self.tools_page.list && (key == VK_RETURN.0 || key == VK_SPACE.0) {
            return act_selected(self.tools_page.selected(), press, |index| self.tool_action(index));
        }
        if self.page == Page::Programs && target == self.program_page.list && key == VK_O.0 && ctrl() {
            if let Some(index) = self.program_page.selected() { self.program_action(index, programs::OPEN_FOLDER); }
            return true;
        }
        if self.page == Page::Startup && target == self.startup_page.list {
            let action = if key == VK_SPACE.0 { startup::TOGGLE }
                else if key == VK_DELETE.0 { startup::REMOVE } else { 0 };
            if action != 0 {
                return act_selected(self.startup_page.selected(), press, |index| self.startup_action(index, action));
            }
        }
        if key == VK_SPACE.0 && self.page == Page::Registry && target == self.registry_page.list {
            return act_selected(self.registry_page.selected(), press, |index| self.registry_action(index));
        }
        if key != VK_RETURN.0 { return false; }
        if self.page == Page::Clean && target == self.cleaner.control(clean::DETAIL_LIST) {
            return press.once(|| self.clean_command(clean::DETAIL_LIST));
        }
        if self.page == Page::Programs && target == self.program_page.list {
            return act_selected(self.program_page.selected(), press, |index| self.program_action(index, programs::UNINSTALL));
        }
        if self.page == Page::Overview && target == self.overview.list {
            return press.once(|| self.open_drive());
        }
        let owns_button = self.navigation.button(target) || match self.page {
            Page::Overview => self.overview.button(target),
            Page::Clean => self.cleaner.button(target),
            Page::Disk => self.controls.button(target),
            Page::Programs => self.program_page.button(target),
            Page::Startup => self.startup_page.button(target),
            Page::Registry => self.registry_page.button(target),
            Page::Backups => self.backup_view.button(target),
            Page::Tools => false,
        };
        if owns_button {
            return press.once(|| { let _ = unsafe { PostMessageW(Some(target), BM_CLICK, WPARAM(0), LPARAM(0)) }; });
        }
        if target == self.controls.path { return press.once(|| self.start()); }
        if target == self.controls.rows { return press.once(|| self.row(true)); }
        false
    }
}

struct Com;

impl Drop for Com {
    fn drop(&mut self) { unsafe { CoUninitialize(); } }
}

fn startup_removal_message(group: usize, state_kept: bool, backup: engine::data::BackupStatus) -> (String, bool) {
    use engine::data::BackupStatus;
    let mut text = if state_kept { i18n::get("toast.removed.kept") } else { i18n::get(&format!("toast.removed.{group}")) };
    text.push(' ');
    text.push_str(i18n::get_ref(match backup {
        BackupStatus::Saved => "startup.backup.saved",
        BackupStatus::NotKept => "startup.backup.none",
        BackupStatus::Unconfirmed => "startup.backup.unknown",
    }));
    (text, state_kept || backup == BackupStatus::Unconfirmed)
}

fn reset_message(changed: bool, backup: engine::data::BackupStatus) -> String {
    use engine::data::BackupStatus;
    i18n::get(match (changed, backup) {
        (false, _) => "tools.none",
        (true, BackupStatus::Saved) => "tools.done",
        (true, BackupStatus::NotKept) => "tools.done.unbacked",
        (true, BackupStatus::Unconfirmed) => "tools.done.unconfirmed",
    })
}

#[cfg(test)]
mod tests {
    use super::{Followup, Page, reset_message, start_notice};

    #[test]
    fn start_notice_names_the_cause_and_the_kept_folder() {
        use std::io::Error;
        let folder = "X:\\Apps\\data-old";
        let kept = |reset| Ok(Some(crate::engine::data::KeptCopy { folder: folder.into(), reset }));
        let titled = |key, notice: Option<(String, String)>| notice.is_some_and(|(title, _)| title == crate::i18n::get(key));
        assert!(start_notice(None, Ok(None)).is_none());
        assert!(titled("settings.load.title", start_notice(Some(Error::other("damaged")), Ok(None))));
        for load in [None, Some("sharedfolder"), Some("missingdata")] {
            let (title, text) = start_notice(load.map(Error::other), Err(Error::other(format!("full\nOriginal data kept in {folder}. taken")))).unwrap();
            assert_eq!(title, crate::i18n::get("data.copied.failed.title"));
            assert!(text.contains(folder));
        }
        let texts = [(None, false), (None, true), (Some("unreadable"), true)].map(|(load, reset)| start_notice(load.map(Error::other), kept(reset)).unwrap());
        assert!(texts.iter().all(|(_, text)| text.contains(folder)));
        assert_ne!(texts[0].1, texts[1].1);
        assert_eq!(texts[2].0, crate::i18n::get("settings.load.title"));
    }

    #[test]
    fn page_descriptions_fit_on_one_line_in_the_smallest_window() {
        use super::paint::{APP_MIN_HEIGHT, APP_MIN_WIDTH, Fonts, Layout, scale};
        let texts = ["home.sub", "clean.sub", "uninst.sub", "start.sub.0", "start.sub.1", "start.sub.1.nobackup", "start.sub.2", "start.sub.3",
            "start.tasks.partial", "reg.sub", "tools.sub", "backups.sub.list", "backups.sub.data", "backups.sub.history", "backups.partial", "history.partial"]
            .map(|key| (key, crate::i18n::fmt(key, &["1023.99 GB"])));
        let mut wrapped = Vec::new();
        for dpi in [96, 120, 144, 168, 192, 240] {
            let fonts = Fonts::new(dpi);
            for (key, text) in &texts {
                let mut layout = Layout::new(scale(APP_MIN_WIDTH, dpi), scale(APP_MIN_HEIGHT, dpi), dpi);
                let top = layout.section_y(0);
                layout.measure_header(&fonts, text);
                if layout.section_y(0) != top { wrapped.push((dpi, *key)); }
            }
        }
        assert!(wrapped.is_empty(), "{wrapped:?}");
    }

    #[test]
    fn small_screens_lower_the_scale_until_the_window_fits() {
        use super::{RECT, fitted_dpi, rect, scale, size, startup_bounds};
        for (width, height, dpi, expected) in [(1920, 996, 168, 159), (1920, 984, 192, 157), (1366, 708, 120, 113), (2560, 1392, 96, 96), (3840, 2064, 192, 192), (1024, 560, 96, 96), (1024, 560, 144, 96)] {
            let work = rect(0, 0, width, height);
            let fitted = fitted_dpi(dpi, Some(work));
            assert_eq!(fitted, expected, "{width}x{height} {dpi}");
            let least = (scale(super::paint::APP_MIN_WIDTH, fitted), scale(super::paint::APP_MIN_HEIGHT, fitted));
            if expected > 96 { assert!(least.0 <= width && least.1 <= height); }
            assert_eq!(size(startup_bounds((1080, 740), fitted, Some(work))).1.max(height), height);
        }
        assert_eq!((fitted_dpi(0, None), fitted_dpi(144, None), fitted_dpi(144, Some(RECT::default()))), (96, 144, 144));
    }

    #[test]
    fn windows_below_the_minimum_grow_inside_the_work_area() {
        use super::{grown_bounds, rect};
        let work = rect(0, 0, 3840, 2064);
        assert_eq!(grown_bounds(rect(3000, 1500, 1413, 981), 192, work), Some(rect(2112, 864, 1728, 1200)));
        assert_eq!(grown_bounds(rect(100, 50, 1413, 1300), 192, work), Some(rect(100, 50, 1728, 1300)));
        assert_eq!(grown_bounds(rect(100, 50, 1728, 1200), 192, work), None);
        assert_eq!(grown_bounds(rect(-1900, 10, 600, 400), 96, rect(-1920, 0, 800, 560)), Some(rect(-1920, 0, 800, 560)));
    }

    #[test]
    fn rest_waits_until_the_window_is_unused() {
        use super::{Duration, Instant, REST_AFTER, rest_wait};
        let input = Instant::now();
        assert_eq!(rest_wait(None, input), None);
        for (left, expected) in [(2000, Some(2000)), (1500, Some(1500)), (1000, Some(1000)), (999, Some(1000)), (1, Some(1000)), (0, None)] {
            assert_eq!(rest_wait(Some(input), input + REST_AFTER - Duration::from_millis(left)), expected.map(Duration::from_millis), "{left}");
        }
        assert_eq!(rest_wait(Some(input), input + REST_AFTER * 10), None);
    }

    #[test]
    fn restores_the_stored_page_order() {
        for (index, page) in [Page::Overview, Page::Clean, Page::Registry, Page::Startup, Page::Programs, Page::Disk, Page::Tools, Page::Backups].into_iter().enumerate() {
            assert!(Page::from_saved(Some(index as i32)) == page);
        }
        for invalid in [None, Some(-1), Some(8)] {
            assert!(Page::from_saved(invalid) == Page::Overview);
        }
    }

    use crate::engine::data::BackupStatus::{NotKept, Saved, Unconfirmed};

    #[test]
    fn startup_removal_distinguishes_backup_and_state_results() {
        for state_kept in [false, true] {
            for status in [Saved, NotKept, Unconfirmed] {
                let (text, warning) = super::startup_removal_message(0, state_kept, status);
                assert_eq!(text.contains("Windows still keeps"), state_kept);
                assert_eq!(text.contains("Backup saved"), status == Saved);
                assert_eq!(text.contains("No backup"), status == NotKept);
                assert_eq!(text.contains("Check Backups"), status == Unconfirmed);
                assert_eq!(warning, state_kept || status == Unconfirmed);
            }
        }
        for (group, word) in ["startup", "task", "menu", "Service"].into_iter().enumerate() {
            assert!(super::startup_removal_message(group, false, Saved).0.contains(word));
        }
    }

    #[test]
    fn only_confirmed_backups_are_reported_as_saved() {
        assert_eq!(reset_message(true, Saved), "Reset done. Backup saved.");
        assert_eq!(reset_message(true, NotKept), "Reset done. No backup was kept.");
        assert!(reset_message(true, Unconfirmed).contains("Check Backups"));
        for status in [Saved, NotKept, Unconfirmed] {
            assert_eq!(reset_message(false, status), "No settings to reset.");
        }
    }

    #[test]
    fn tray_restart_prompt_includes_backup_result() {
        for status in [Saved, NotKept, Unconfirmed] {
            let text = reset_message(true, status);
            let prompt = Followup::Restart(text.clone()).prompt().unwrap();
            assert!(prompt.body.contains(&text));
            assert!(prompt.body.contains("restart"));
        }
    }

    #[test]
    fn failed_exit_save_requires_confirmation() {
        let prompt = Followup::ExitUnsaved("disk full".into()).prompt().unwrap();
        assert!(prompt.body.contains("disk full"));
        assert!(prompt.cancel.is_some());
        assert_eq!(prompt.accept, "Close without saving");
    }
}

fn err_notice<T>(res: io::Result<T>, ok: impl FnOnce(T) -> String) -> Notice {
    res.map(ok).map_err(|error| action_error::error_text(&error))
}

fn act_selected(index: Option<usize>, press: KeyPress, f: impl FnOnce(usize)) -> bool {
    press.once(|| if let Some(index) = index { f(index); })
}

fn pick_folder(hwnd: HWND) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetOptions(dialog.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        dialog.Show(Some(hwnd)).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Some(path)
    }
}

fn activate_backup(hwnd: HWND, index: usize, action: u8) {
    let item = with_app(|app| app.backup_item(index, action)).flatten();
    if item == Some(BackupItem::Data(DataItem::Location)) {
        if let Some(folder) = pick_folder(hwnd) {
            with_app(|app| {
                if app.backup_item(index, action) == item {
                    app.backup_work(false, move || backup_actions::location_message(engine::data::select_location(&folder), "backups.folder.moved"));
                }
            });
        }
    } else if item.is_some() {
        with_app(|app| app.backup_action(index, action));
    }
}

#[derive(Clone, Copy)]
struct KeyPress {
    code: usize,
    repeated: bool,
}

impl KeyPress {
    fn once(self, action: impl FnOnce()) -> bool {
        if !self.repeated { action(); }
        true
    }
}

fn dispatch_key(hwnd: HWND, target: HWND, press: KeyPress) -> bool {
    let key = press.code;
    let action = if key == usize::from(VK_RETURN.0) || key == usize::from(VK_SPACE.0) { backups::PRIMARY }
        else if key == usize::from(VK_DELETE.0) { backups::DELETE } else { 0 };
    if action != 0 && let Some(row) = with_app(|app| {
        (app.backup_view.list == target).then(|| app.backup_view.selected()).flatten()
            .and_then(|row| app.backup_item(row, action).map(|_| row))
    }).flatten() {
        return press.once(|| activate_backup(hwnd, row, action));
    }
    if key == usize::from(VK_RETURN.0)
        && let Some((title, detail)) = with_app(|app| app.list_details(target, None)).flatten()
    {
        return press.once(|| { with_app(|app| app.pending_notice = Some((title, detail))); });
    }
    with_app(|app| app.key(target, press)) == Some(true)
}

fn low(value: usize) -> u16 { value as u16 }
fn high(value: usize) -> u16 { (value >> 16) as u16 }
fn lp_xy(lp: LPARAM) -> (i32, i32) { (i32::from(low(lp.0 as usize) as i16), i32::from(high(lp.0 as usize) as i16)) }
fn window_dpi(hwnd: HWND) -> u32 {
    #[cfg(test)]
    if let dpi @ 1.. = idle_tests::DPI.load(Ordering::Relaxed) { return dpi; }
    let monitor = unsafe { MonitorFromWindow(GetAncestor(hwnd, GA_ROOT), MONITOR_DEFAULTTONEAREST) };
    fitted_dpi(unsafe { GetDpiForWindow(hwnd) }, monitor_info(monitor).map(|info| info.rcWork))
}

fn fitted_dpi(dpi: u32, work: Option<RECT>) -> u32 {
    let fit = |pixels: i32, logical: i32| (pixels.max(0) as u32).saturating_mul(96) / logical as u32;
    let limit = work.map(size).filter(|&(w, h)| w > 0 && h > 0)
        .map_or(u32::MAX, |(w, h)| fit(w, paint::APP_MIN_WIDTH).min(fit(h, paint::APP_MIN_HEIGHT)));
    dpi.min(limit).max(96)
}

fn release_memory() {
    let _ = engine::pool::spawn(|| {
        diskmap::release_cache();
        engine::startup::release_caches();
        engine::memory::return_unused();
    });
}

#[cfg(test)]
#[test]
fn a_rest_without_a_free_thread_is_skipped() { engine::pool::without_threads(release_memory); }

fn rest_wait(input: Option<Instant>, now: Instant) -> Option<Duration> {
    let left = REST_AFTER.saturating_sub(now.saturating_duration_since(input?));
    (!left.is_zero()).then(|| left.max(Duration::from_secs(1)))
}

fn refit_window(hwnd: HWND) {
    if DRAGGING.get() || unsafe { IsIconic(hwnd) }.as_bool() { return; }
    let dpi = window_dpi(hwnd);
    if with_app(|app| app.layout.dpi != dpi && { app.resize(dpi); app.layout.dpi == dpi }) != Some(true) { return; }
    let mut bounds = RECT::default();
    if unsafe { IsZoomed(hwnd).as_bool() || GetWindowRect(hwnd, &mut bounds).is_err() } { return; }
    let work = monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }).map(|info| info.rcWork);
    if let Some(area) = work.and_then(|work| grown_bounds(bounds, dpi, work)) {
        let (w, h) = size(area);
        unsafe { let _ = SetWindowPos(hwnd, None, area.left, area.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE); }
    }
}

fn grown_bounds(bounds: RECT, dpi: u32, work: RECT) -> Option<RECT> {
    let ((w, h), (work_w, work_h)) = (size(bounds), size(work));
    let grown = (w.max(scale(paint::APP_MIN_WIDTH, dpi).min(work_w)), h.max(scale(paint::APP_MIN_HEIGHT, dpi).min(work_h)));
    (grown != (w, h)).then(|| {
        let place = |start: i32, length: i32, from: i32, to: i32| start.min(to - length).max(from);
        rect(place(bounds.left, grown.0, work.left, work.right), place(bounds.top, grown.1, work.top, work.bottom), grown.0, grown.1)
    })
}

fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool().then_some(info)
}

fn msg_box(hwnd: HWND, title: &str, body: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(Some(hwnd), PCWSTR(wide(body).as_ptr()), PCWSTR(wide(title).as_ptr()), flags) }
}

fn task_dialog(hwnd: HWND, title: &str, body: &str, confirm: bool) -> Option<bool> {
    let (title, body) = (wide(title), wide(body));
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW | TDF_SIZE_TO_CONTENT,
        dwCommonButtons: if confirm { TDCBF_YES_BUTTON | TDCBF_NO_BUTTON } else { TDCBF_OK_BUTTON },
        pszWindowTitle: w!("Wisping"),
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: if confirm { TD_WARNING_ICON } else { TD_ERROR_ICON } },
        pszMainInstruction: PCWSTR(title.as_ptr()),
        pszContent: PCWSTR(body.as_ptr()),
        nDefaultButton: if confirm { IDNO.0 } else { IDOK.0 },
        ..Default::default()
    };
    let mut pressed = 0;
    unsafe { TaskDialogIndirect(&config, Some(&mut pressed), None, None) }.ok().map(|()| pressed == IDYES.0)
}

fn fallback_dialog(hwnd: HWND, mut request: dialog::Request<Followup>) {
    let p = &request.prompt;
    let confirm = request.action.is_some();
    let accepted = task_dialog(hwnd, &p.title, &p.body, confirm).unwrap_or_else(|| {
        let flags = if confirm { MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 } else { MB_OK | MB_ICONERROR };
        msg_box(hwnd, &p.title, &p.body, flags) == IDYES
    });
    if accepted && let Some(action) = request.action.take() {
        with_app(|app| app.continue_after_confirmation(action));
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    guard_window(msg, || window_message(hwnd, msg, wp, lp))
}

fn guard_window(msg: u32, process: impl FnOnce() -> LRESULT) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(process)) {
        Ok(result) => result,
        Err(cause) => {
            crate::forget_panic();
            let previous = WINDOW_ERROR.take();
            WINDOW_ERROR.set(previous.or_else(|| Some(panic_error(cause.as_ref()))));
            if msg == WM_CREATE { return LRESULT(-1); }
            if msg != WM_NCCREATE { unsafe { PostQuitMessage(1); } }
            LRESULT(0)
        }
    }
}

#[expect(clippy::disallowed_methods)]
fn panic_error(cause: &(dyn std::any::Any + Send)) -> Error {
    let details = cause.downcast_ref::<String>().map(String::as_str)
        .or_else(|| cause.downcast_ref::<&str>().copied()).unwrap_or("Unexpected panic");
    Error::new(E_UNEXPECTED, format!("{details}\0"))
}

#[cfg(test)]
#[test]
fn a_panic_keeps_its_text() {
    let causes: [(Box<dyn std::any::Any + Send>, &str); 3] = [(Box::new("kept"), "kept"), (Box::new("how".to_string()), "how"), (Box::new(7), "Unexpected panic")];
    for (cause, text) in causes { assert_eq!(panic_error(cause.as_ref()).message(), text); }
}

fn wm_shell_command(hwnd: HWND, id: u16) {
    if let Some(page) = Navigation::page(id) { with_app(|app| app.request_page(page)); return; }
    match id {
        shell::THEME => { with_app(|app| if app.job.is_none() { app.change_theme(); }); }
        shell::ELEVATE if with_app(|app| app.job.is_none() && !app.admin()) == Some(true) => match engine::sys::restart_elevated(Some(hwnd)) {
            Ok(()) => { let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }; }
            Err(error) if error.raw_os_error() == Some(1223) => {}
            Err(error) => { with_app(|app| app.pending_error = Some(action_error::error_text(&error))); }
        },
        shell::MINIMIZE | shell::MAXIMIZE | shell::CLOSE => {
            let cmd = match id {
                shell::MINIMIZE => SC_MINIMIZE,
                shell::MAXIMIZE if unsafe { IsZoomed(hwnd) }.as_bool() => SC_RESTORE,
                shell::MAXIMIZE => SC_MAXIMIZE,
                _ => SC_CLOSE,
            };
            let _ = unsafe { PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0)) };
        }
        _ => {}
    }
}

fn disk_popup_locations(hwnd: HWND) {
    let Some((button, narrow, details, current, places)) = with_app(|app| app.disk_idle()
        .then(|| (app.controls.locations, size(app.layout.title).0 < scale(720, app.layout.dpi),
            app.controls.extras.narrow_details, app.controls.path(), app.controls.extras.places.clone()))).flatten()
    else { return; };
    let choices = maintenance::disk_extra_locations(&places);
    let normalize = |p: &std::path::Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let current_norm = normalize(&current);
    let mut entries: Vec<_> = choices.iter().enumerate().map(|(i, (label, path))| {
        let flag = if !current_norm.is_empty() && normalize(path) == current_norm { MF_ENABLED | MF_CHECKED } else { MF_ENABLED };
        (i + 1, label.as_str(), flag)
    }).collect();
    let (browse, enter, switch) = (entries.len() + 1, entries.len() + 2, entries.len() + 3);
    if !entries.is_empty() {
        entries.push((0, "", MF_SEPARATOR));
    }
    entries.push((browse, i18n::get_ref("native.disk.browse"), MF_ENABLED));
    entries.push((enter, i18n::get_ref("native.disk.enter.path"), MF_ENABLED));
    if narrow {
        entries.push((0, "", MF_SEPARATOR));
        entries.push((switch, i18n::get_ref(if details { "native.disk.show.chart" } else { "native.disk.show.list" }), MF_ENABLED));
    }
    let Some(choice) = shell::popup(hwnd, button, &entries).and_then(|c| usize::try_from(c).ok()) else { return; };
    match choice {
        id if id == browse => if let Some(folder) = pick_folder(hwnd) { with_app(|app| app.set_disk_location(&folder, true)); },
        id if id == enter => { with_app(App::edit_disk_path); }
        id if id == switch && narrow => { with_app(App::toggle_disk_details); }
        id if id > 0 => if let Some((_, path)) = choices.get(id - 1) { with_app(|app| app.set_disk_location(path, true)); },
        _ => {}
    }
}

fn wm_command(hwnd: HWND, id: u16, note: u32) {
    if note == BN_CLICKED && (shell::PAGE_FIRST..=shell::CLOSE).contains(&id) { wm_shell_command(hwnd, id); return; }
    if note == BN_CLICKED {
        match id {
            DISK_ACTIONS => {
                let menu = with_app(|app| {
                    if !app.disk_idle() || app.model.tree().is_none() { return None; }
                    let kind = app.model.selected_kind();
                    let can_up = app.model.can_go_up();
                    let at_root = app.model.current() == 0;
                    let view = app.model.view;
                    let mut items: Vec<shell::MenuItem<'static>> = Vec::new();
                    if kind == Some(diskmap::Kind::Dir) {
                        items.push((1, i18n::get_ref("disk.open"), MF_ENABLED));
                    }
                    items.push((2, i18n::get_ref("disk.reveal"), MF_ENABLED));
                    items.push((5, i18n::get_ref("native.disk.copy.path"), MF_ENABLED));
                    items.push((0, "", MF_SEPARATOR));
                    if kind == Some(diskmap::Kind::File) {
                        items.push((3, i18n::get_ref("native.disk.show.copies"), MF_ENABLED));
                        items.push((4, i18n::get_ref("native.disk.show.owner"), MF_ENABLED));
                    } else if kind == Some(diskmap::Kind::Dir) {
                        items.push((4, i18n::get_ref("native.disk.show.owner"), MF_ENABLED));
                        items.push((6, i18n::get_ref("native.disk.view.copies"), MF_ENABLED));
                    } else {
                        let flag = |active| if active { MF_ENABLED | MF_CHECKED } else { MF_ENABLED };
                        items.push((10, i18n::get_ref("native.disk.view.largest"), flag(view == View::Largest)));
                        items.push((6, i18n::get_ref("native.disk.view.copies"), flag(view == View::Duplicates)));
                        items.push((11, i18n::get_ref("native.disk.view.apps"), flag(view == View::Programs)));
                    }
                    items.push((0, "", MF_SEPARATOR));
                    if can_up {
                        items.push((7, i18n::get_ref("native.disk.up"), MF_ENABLED));
                    }
                    if !at_root {
                        items.push((8, i18n::get_ref("native.disk.go.root"), MF_ENABLED));
                    }
                    items.push((9, i18n::get_ref("disk.rescan"), MF_ENABLED));
                    Some((app.controls.actions, items))
                }).flatten();
                if let Some((b, items)) = menu && let Some(act) = shell::popup(hwnd, b, &items) {
                    with_app(|app| app.disk_action(act));
                }
                return;
            }
            DISK_FOLDERS => {
                let Some((b, mut parents, current_name, mut children)) = with_app(|app| app.disk_idle().then(|| {
                    (app.controls.folders, app.model.breadcrumbs(), app.model.current_name.clone(), app.model.subfolders(12))
                })).flatten() else { return; };
                let (kept, shown) = model::folder_menu_limits(shell::popup_rows(hwnd, b), parents.len(), children.len());
                let hidden = parents.len() - kept;
                children.truncate(shown);
                if hidden > 0 { parents.drain(1..=hidden); }
                let mut entries: Vec<shell::MenuItem<'_>> = parents.iter().enumerate()
                    .map(|(i, (_, l))| (i + 1, l.as_str(), MF_ENABLED)).collect();
                if hidden > 0 { entries.insert(1, (0, "…", MF_GRAYED)); }
                if !parents.is_empty() && !current_name.is_empty() {
                    entries.push((0, current_name.as_str(), MF_ENABLED | MF_CHECKED));
                }
                if !parents.is_empty() && !children.is_empty() {
                    entries.push((0, "", MF_SEPARATOR));
                }
                entries.extend(children.iter().enumerate().map(|(i, (_, l))| (parents.len() + i + 1, l.as_str(), MF_ENABLED)));
                if entries.is_empty() { return; }
                if let Some(c) = shell::popup_left(hwnd, b, &entries)
                    && c > 0
                    && let Ok(index) = usize::try_from(c - 1)
                    && let Some((node, _)) = parents.get(index).or_else(|| index.checked_sub(parents.len()).and_then(|i| children.get(i)))
                {
                    with_app(|app| if app.disk_idle() { app.activate(Entry::Node(*node)); });
                }
                return;
            }
            DISK_LOCATIONS => { disk_popup_locations(hwnd); return; }
            BROWSE => {
                if with_app(|app| app.disk_idle()) != Some(true) { return; }
                if let Some(f) = pick_folder(hwnd) { with_app(|app| app.set_disk_location(&f, true)); }
                return;
            }
            clean::APPLY | CLEAN_NOW => {
                let src = if id == CLEAN_NOW { Page::Overview } else { Page::Clean };
                with_app(|app| {
                    if app.page != src || app.job.is_some() { return; }
                    app.finish_page_animation(false);
                    if src == Page::Overview {
                        if !app.overview.can_clean() { return; }
                        app.cleaner.close_details();
                        app.show_controls();
                    }
                    app.prepare_clean();
                });
                return;
            }
            _ => {}
        }
    }
    with_app(|app| app.wm_command(id, note));
}

impl App {
    fn wm_command(&mut self, id: u16, note: u32) {
        match id {
            backups::TAB_FIRST..=backups::TAB_LAST if note == BN_CLICKED && self.page == Page::Backups && self.followup.is_none() => {
                if let Some(&tab) = id.checked_sub(backups::TAB_FIRST).and_then(|index| Tab::ALL.get(usize::from(index)))
                    && self.backups.tab != tab
                {
                    self.backup_view.tabs.select(Some(tab as usize));
                    self.backups.tab = tab;
                    self.measure_page_header();
                    self.refresh_list_page(false, None);
                    self.animate_list_change();
                }
            }
            startup::TAB_FIRST..=startup::REFRESH if note == BN_CLICKED => self.startup_command(id),
            registry::BACKUPS..=registry::FIX if note == BN_CLICKED => self.registry_command(id),
            programs::SEARCH if note == EN_CHANGE => self.program_command(id),
            programs::SEARCH if matches!(note, EN_SETFOCUS | EN_KILLFOCUS) && self.page == Page::Programs => self.repaint_search_frame(),
            programs::LIST if note == LBN_SELCHANGE => self.invalidate_program_status(),
            programs::SORT_FIRST..=programs::CLEAR_SEARCH if note == BN_CLICKED => self.program_command(id),
            clean::DETAIL_LIST if note == LBN_SELCHANGE => self.cleaner.sync_controls(self.job.is_none()),
            clean::ANALYZE..=clean::REPORT if note == BN_CLICKED => self.clean_command(id),
            REFRESH_DRIVES if note == BN_CLICKED => self.refresh_drives(),
            OPEN_DRIVE if note == BN_CLICKED => self.open_drive(),
            SCAN_ALL if note == BN_CLICKED && self.page == Page::Overview => self.analyze_clean(ScanScope::Overview),
            CLEAN_CARD | REGISTRY_CARD | STARTUP_CARD if note == BN_CLICKED => {
                self.request_page([Page::Clean, Page::Registry, Page::Startup][usize::from(id - CLEAN_CARD)]);
            }
            TOP_ITEMS if note == BN_CLICKED && self.page == Page::Overview => self.request_page(Page::Clean),
            DISMISS_WARNING if note == BN_CLICKED && self.page == Page::Overview => {
                self.overview.dismiss_warning(true);
                self.sync_controls();
            }
            DRIVES if note == LBN_DBLCLK => self.open_drive(),
            DRIVES if note == LBN_SELCHANGE => self.sync_controls(),
            SCAN if note == BN_CLICKED => self.start(),
            UP if note == BN_CLICKED && self.disk_idle() => {
                if self.model.up() { self.reflow_map(); }
                self.sync_page();
                self.animate_list_change();
            }
            PATH if note == EN_CHANGE => self.controls.mark_location(&self.controls.path()),
            disk::OPEN..=disk::COPIES if note == BN_CLICKED => self.disk_action([1, 2, 4, 3][usize::from(id - disk::OPEN)]),
            disk::BACK if note == BN_CLICKED && self.disk_idle() && self.model.list_back().is_some() => {
                self.model.up();
                self.sync_page();
                self.animate_list_change();
            }
            disk::QUICK_LOCATION..=124 if note == BN_CLICKED => {
                if let Some((_, loc)) = self.controls.extras.places.get(usize::from(id - disk::QUICK_LOCATION)).cloned() {
                    self.set_disk_location(&loc, true);
                }
            }
            disk::CRUMB_FIRST..=disk::CRUMB_LAST if note == BN_CLICKED && self.disk_idle() => {
                if let Some(&(folder, _)) = self.controls.extras.crumbs.get(usize::from(id - disk::CRUMB_FIRST)) {
                    self.activate(Entry::Node(folder));
                    self.animate_list_change();
                }
            }
            ROWS if matches!(note, LBN_SELCHANGE | LBN_DBLCLK) => self.row(note == LBN_DBLCLK),
            _ if note == BN_CLICKED => {
                if let Some(view) = id.checked_sub(TABS).and_then(|i| View::ALL.get(usize::from(i))) {
                    self.show_view(*view, None);
                }
            }
            _ => {}
        }
    }
}

fn window_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if matches!(msg, WM_COMMAND | WM_CONTEXTMENU | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP
        | clean::ROW_CLICK | backups::ROW_CLICK | programs::ROW_CLICK | registry::ROW_CLICK | startup::ROW_CLICK | tools::ROW_CLICK)
        && with_app(|app| app.dialog.active() || app.followup.is_some() || app.pending_error.is_some() || app.pending_notice.is_some()) != Some(false)
    {
        return LRESULT(0);
    }
    match msg {
        WM_CREATE => match App::new(hwnd) {
            Ok(app) => { APP.with(|slot| *slot.borrow_mut() = Some(app)); LRESULT(0) }
            Err(error) => { WINDOW_ERROR.set(Some(error)); LRESULT(-1) }
        },
        WM_DESTROY => {
            with_app(|app| for job in [&app.job, &app.disk_job].into_iter().flatten() {
                if let Some(cancel) = job.kind.cancel_flag() { cancel.store(true, Ordering::Relaxed); }
            });
            unsafe { PostQuitMessage(0); }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let app = APP.with(|slot| slot.try_borrow_mut().ok().and_then(|mut s| s.take()));
            drop(app);
            motion::clear_controls();
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_ACTIVATE => {
            let active = low(wp.0) != WA_INACTIVE as u16;
            if !active { shell::keep_focus(hwnd); }
            let result = unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            if active { shell::restore_focus(hwnd); }
            result
        }
        WM_ENDSESSION if wp.0 != 0 => {
            with_app(|app| app.remember_window());
            engine::data::flush();
            LRESULT(0)
        }
        WM_CLOSE => {
            let state = APP.with(|slot| match slot.try_borrow_mut() {
                Err(_) => None,
                Ok(mut guard) => Some(guard.as_mut().is_some_and(|app| {
                    if app.dialog.active() { app.finish_dialog(dialog::Choice::Cancel); return true; }
                    app.job.as_ref().is_some_and(|job| matches!(job.kind, JobKind::CleanApply | JobKind::ManagedWrite | JobKind::ToolWrite(_)))
                })),
            });
            match state {
                Some(true) => LRESULT(0),
                None => {
                    unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, wp, lp); }
                    LRESULT(0)
                }
                Some(false) => {
                    with_app(|app| app.remember_window());
                    if let Err(error) = engine::data::flush_checked() {
                        with_app(|app| app.followup = Some(Followup::ExitUnsaved(action_error::error_text(&error))));
                        return LRESULT(0);
                    }
                    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
                }
            }
        }
        WM_NCCALCSIZE => {
            if unsafe { IsZoomed(hwnd) }.as_bool() && let Some(info) = monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
                && lp.0 != 0 && (lp.0 as usize).is_multiple_of(align_of::<RECT>())
                && let Some(bounds) = unsafe { (lp.0 as *mut RECT).as_mut() }
            {
                bounds.left = bounds.left.max(info.rcWork.left);
                bounds.top = bounds.top.max(info.rcWork.top);
                bounds.right = bounds.right.min(info.rcWork.right);
                bounds.bottom = bounds.bottom.min(info.rcWork.bottom);
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let (x, y) = lp_xy(lp);
            let hit = shell::hit_test(hwnd, POINT { x, y }, window_dpi(hwnd));
            if hit == Some(HTCAPTION as isize) && with_app(|app| app.clean_modal() || app.dialog.active()) == Some(true) {
                LRESULT(HTCLIENT as isize)
            } else { LRESULT(hit.unwrap_or(HTCLIENT as isize)) }
        }
        WM_GETMINMAXINFO => {
            if lp.0 == 0 || !(lp.0 as usize).is_multiple_of(align_of::<MINMAXINFO>()) {
                return LRESULT(0);
            }
            let Some(limits) = (unsafe { (lp.0 as *mut MINMAXINFO).as_mut() }) else {
                return LRESULT(0);
            };
            let dpi = window_dpi(hwnd);
            let mut least = POINT { x: scale(paint::APP_MIN_WIDTH, dpi), y: scale(paint::APP_MIN_HEIGHT, dpi) };
            if let Some(info) = monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }) {
                let (w, h) = size(info.rcWork);
                least = POINT { x: least.x.min(w), y: least.y.min(h) };
                limits.ptMaxPosition = POINT { x: info.rcWork.left - info.rcMonitor.left, y: info.rcWork.top - info.rcMonitor.top };
                limits.ptMaxSize = POINT { x: w, y: h };
            }
            limits.ptMinTrackSize = least;
            LRESULT(0)
        }
        WM_SIZE => {
            with_app(|app| {
                if wp.0 == SIZE_MINIMIZED as usize { app.rest_in(REST_AFTER); }
                app.navigation.refresh_caption();
                app.resize(window_dpi(hwnd));
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            if lp.0 == 0 {
                return LRESULT(0);
            }
            let suggested = unsafe { std::ptr::read_unaligned(lp.0 as *const RECT) };
            let (w, h) = size(suggested);
            let set_bounds = || unsafe { let _ = SetWindowPos(hwnd, None, suggested.left, suggested.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE); };
            if with_app(|app| { set_bounds(); app.resize(window_dpi(hwnd)); }).is_none() { set_bounds(); }
            LRESULT(0)
        }
        WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_DWMCOMPOSITIONCHANGED => {
            if msg == WM_THEMECHANGED { acrylic::reset_text_theme(); }
            with_app(|app| {
                if matches!(msg, WM_THEMECHANGED | WM_DWMCOMPOSITIONCHANGED) { app.acrylic_failed.set(false); }
                if msg != WM_SETTINGCHANGE || TEXT_SETTINGS.contains(&wp.0) || app.appearance_changed() { app.update_appearance(); }
                else { app.update_acrylic(); }
            });
            if msg == WM_SETTINGCHANGE { refit_window(hwnd); }
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            DRAGGING.set(true);
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_DISPLAYCHANGE | WM_EXITSIZEMOVE | WM_MOVE => {
            if msg == WM_EXITSIZEMOVE {
                DRAGGING.set(false);
                paint::release_scratch();
            }
            refit_window(hwnd);
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let brush = with_app(|app| {
                let control = HWND(lp.0 as *mut c_void);
                let enabled = unsafe { IsWindowEnabled(control) }.as_bool();
                let dc = HDC(wp.0 as *mut c_void);
                app.edit_brush(control, dc, enabled).or_else(|| app.brushes.color(dc, &app.palette, true, enabled))
            }).flatten();
            brush.map_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) }, |brush| LRESULT(brush.0 as isize))
        }
        WM_DRAWITEM => {
            let item = unsafe { (lp.0 as *const DRAWITEMSTRUCT).as_ref() };
            if item.is_some_and(shell::scrolled_draw) || item.and_then(|item| with_app(|app| app.paint_item(item))) == Some(true) {
                LRESULT(1)
            } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => if with_app(App::paint).is_some() { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } },
        WM_TIMER if wp.0 == TIMER => { with_app(App::tick); LRESULT(0) }
        WM_TIMER if wp.0 == REST_TIMER => {
            unsafe { let _ = KillTimer(Some(hwnd), REST_TIMER); }
            with_app(|app| app.rest());
            LRESULT(0)
        }
        WM_TIMER if wp.0 == OVERVIEW_STATUS_TIMER => {
            unsafe { let _ = KillTimer(Some(hwnd), OVERVIEW_STATUS_TIMER); }
            with_app(|app| {
                if !app.animates() || app.page != Page::Overview {
                    app.set_overview_status(overview::OverviewStatus::None);
                } else if app.overview.begin_status_fade(Instant::now())
                    && let Some(area) = app.overview.status_bounds()
                {
                    app.invalidate_page_area(area);
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == shell::NAV_SETTLE_TIMER => {
            unsafe { let _ = KillTimer(Some(hwnd), shell::NAV_SETTLE_TIMER); }
            with_app(|app| app.navigation.settle());
            LRESULT(0)
        }
        WM_TIMER if wp.0 == shell::BUSY_TIMER => {
            with_app(|app| if app.navigation.hold_elapsed() { app.sync_navigation(); });
            LRESULT(0)
        }
        WM_NCRBUTTONUP if wp.0 == HTCAPTION as usize => {
            let (x, y) = lp_xy(lp);
            shell::system_menu(hwnd, POINT { x, y });
            LRESULT(0)
        }
        WM_SYSCOMMAND if (wp.0 & 0xfff0) as u32 == SC_KEYMENU && lp.0 == 0x20 => {
            let mut origin = POINT::default();
            if unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() { shell::system_menu(hwnd, origin); }
            LRESULT(0)
        }
        WM_COMMAND => { wm_command(hwnd, low(wp.0), high(wp.0) as u32); LRESULT(0) }
        clean::ROW_CLICK => { with_app(|app| app.clean_row_click(low(lp.0 as usize), wp.0, high(lp.0 as usize) == 2)); LRESULT(0) }
        WM_CONTEXTMENU => {
            let point = (lp.0 != -1).then(|| { let (x, y) = lp_xy(lp); POINT { x, y } });
            let target = HWND(wp.0 as *mut c_void);
            let Some((title, detail)) = with_app(|app| app.list_details(target, point)).flatten() else {
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            };
            let items = [(1, i18n::get_ref("native.clean.details"), MF_ENABLED)];
            let picked = point.map_or_else(|| shell::popup(hwnd, target, &items), |p| shell::popup_at(hwnd, p, &items));
            if picked == Some(1) { with_app(|app| app.pending_notice = Some((title, detail))); }
            LRESULT(0)
        }
        backups::ROW_CLICK if low(lp.0 as usize) == backups::LIST => { activate_backup(hwnd, wp.0, high(lp.0 as usize) as u8); LRESULT(0) }
        tools::ROW_CLICK | registry::ROW_CLICK | startup::ROW_CLICK | programs::ROW_CLICK => {
            let (ctl, action) = (low(lp.0 as usize), high(lp.0 as usize) as u8);
            with_app(|app| match msg {
                tools::ROW_CLICK if ctl == tools::LIST => { if let Some(i) = app.tools_page.row_at(wp.0) { app.tool_action(i); } }
                registry::ROW_CLICK if ctl == registry::LIST => { if let Some(i) = app.registry_page.row_at(wp.0) { app.registry_action(i); } }
                startup::ROW_CLICK if ctl == startup::LIST => { if let Some(i) = app.startup_page.row_at(wp.0) { app.startup_action(i, action); } }
                programs::ROW_CLICK if ctl == programs::LIST => { if let Some(i) = app.program_page.row_at(wp.0) { app.program_action(i, action); } }
                _ => {}
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = lp_xy(lp);
            if with_app(|app| app.click(x, y, msg == WM_LBUTTONDBLCLK)) == Some(true) {
                unsafe { SetCapture(hwnd); }
                if unsafe { GetCapture() } != hwnd { with_app(App::cancel_tile_press); }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = lp_xy(lp);
            if with_app(|app| app.release_tile(x, y)) == Some(true) {
                shell::release_capture(hwnd);
                LRESULT(0)
            } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => { with_app(App::cancel_tile_press); unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
        WM_MOUSEMOVE => { let p = lp_xy(lp); with_app(|app| app.update_hover(Some(p))); unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
        WM_MOUSELEAVE => { with_app(|app| app.update_hover(None)); LRESULT(0) }
        WM_SETCURSOR if low(lp.0 as usize) == HTCLIENT as u16 => {
            let hand = with_app(|app| {
                let mut point = POINT::default();
                app.disk_idle()
                    && unsafe { GetCursorPos(&mut point) }.is_ok()
                    && unsafe { ScreenToClient(hwnd, &mut point) }.as_bool()
                    && app.disk_map.tile_at(&app.tiles, point.x, point.y - motion::offset()).is_some()
            }).unwrap_or(false);
            if hand && let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe { SetCursor(Some(cursor)); }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn start_notice(load_error: Option<io::Error>, copied: io::Result<Option<engine::data::KeptCopy>>) -> Option<(String, String)> {
    let copied = match copied {
        Ok(copied) => copied.map(|kept| {
            let text = if kept.reset { "data.copied.reset" } else { "data.copied.text" };
            (i18n::get("data.copied.title"), i18n::fmt(text, &[&kept.folder.display().to_string()]))
        }),
        Err(error) => return Some((i18n::get("data.copied.failed.title"), i18n::fmt("data.copied.failed.text", &[&action_error::error_text(&error)]))),
    };
    let Some(error) = load_error else { return copied };
    let mut text = i18n::fmt("settings.load.text", &[&action_error::error_text(&error)]);
    if let Some((_, kept)) = copied { text = format!("{text}\n\n{kept}"); }
    Some((i18n::get("settings.load.title"), text))
}

fn run(load_error: Option<io::Error>, copied: io::Result<Option<engine::data::KeptCopy>>) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        #[expect(clippy::disallowed_methods)]
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = Com;
        struct GraphicsShutdown;
        impl Drop for GraphicsShutdown {
            fn drop(&mut self) {
                let app = APP.with(|slot| slot.try_borrow_mut().ok().and_then(|mut s| s.take()));
                drop(app);
                registry::clear_caches();
                startup::clear_caches();
                paint::clear_caches();
                acrylic::shutdown();
                skin::shutdown();
            }
        }
        let _graphics = GraphicsShutdown;
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        dialog::register(instance);
        menu::register(instance);
        let class = w!("WispingMainWindow");
        let icon = LoadIconW(Some(instance), PCWSTR(std::ptr::without_provenance(1))).unwrap_or_default();
        let descriptor = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassW(&descriptor) == 0 { return Err(windows::core::Error::from_thread()); }
        let saved = engine::settings::load_state();
        let initial_page = Page::from_saved(saved.as_ref().map(|state| state.page));
        let logical = saved.as_ref().map_or((1080, 740), |state| (state.width, state.height));
        let mut cursor = POINT::default();
        let mut work_area = RECT::default();
        let work = if GetCursorPos(&mut cursor).is_ok()
            && let Some(info) = monitor_info(MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST))
        {
            Some(info.rcWork)
        } else {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&mut work_area as *mut RECT).cast()), Default::default()).ok().map(|()| work_area)
        };
        let system_dpi = fitted_dpi(GetDpiForSystem(), work);
        let bounds = startup_bounds(logical, system_dpi, work);
        let (w, h) = size(bounds);
        let (x, y) = if work.is_some() { (bounds.left, bounds.top) } else { (CW_USEDEFAULT, CW_USEDEFAULT) };
        let created = CreateWindowExW(EX_STYLE, class, w!("Wisping"), STYLE, x, y, w, h, None, None, Some(instance), None).map(MainWindow);
        if let Some(error) = WINDOW_ERROR.take() { return Err(error); }
        let window = created?;
        let hwnd = window.0;
        let dpi = window_dpi(hwnd);
        if dpi != system_dpi {
            let bounds = startup_bounds(logical, dpi, work);
            let (w, h) = size(bounds);
            let flags = SWP_NOZORDER | SWP_NOACTIVATE | if work.is_none() { SWP_NOMOVE } else { Default::default() };
            SetWindowPos(hwnd, None, bounds.left, bounds.top, w, h, flags)?;
        }
        engine::sys::set_rounded_frame(hwnd);
        let event = with_app(|app| {
            engine::sys::set_caption_dark(hwnd, app.dark);
            app.update_acrylic();
            app.navigation.sync(initial_page, true);
            app.startup_preload = app.worker_event.spawn(engine::startup::list_cached).ok();
            if app.page != initial_page { app.change_page(initial_page); }
            app.worker_event.clone()
        }).unwrap();
        let wake = event.clone();
        engine::data::on_save_error(move || wake.signal());
        let mut frame_clock = FrameClock::new();
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        with_app(|app| {
            if app.page == Page::Overview {
                let _ = SetFocus(Some(app.overview.scan));
                app.enter_overview();
            }
            app.pending_notice = start_notice(load_error, copied);
        });
        let mut msg = MSG::default();
        let mut dialog_frame = true;
        'main: loop {
            let now = Instant::now();
            let (page_motion, notice, dialog_motion, fallback) = with_app(|app| {
                let theme = app.theme();
                let (dialog_motion, fallback) = match app.present_dialog(theme, now, dialog_frame) {
                    Ok(updated) => {
                        if updated.raised { app.toast.raise(); }
                        (updated.frames, None)
                    }
                    Err(request) => (false, Some(*request)),
                };
                let notice = app.toast.present(hwnd, &app.layout, theme, app.animation_enabled, now);
                (app.motion_active(), notice, dialog_motion, fallback)
            }).unwrap_or_default();
            dialog_frame = false;
            if let Some(request) = fallback {
                fallback_dialog(hwnd, request);
                continue;
            }
            let active = page_motion || notice.frames || dialog_motion;
            let (frame_handle, frame_wait) = frame_clock.prepare(hwnd, active, now);
            let notice_wait = notice.deadline.map_or(INFINITE, |deadline| {
                deadline.saturating_duration_since(now).as_nanos().div_ceil(1_000_000) as u32
            });
            let timeout = frame_wait.min(notice_wait);
            let handles = [HANDLE(event.0.as_raw_handle()), frame_handle.unwrap_or_default()];
            let count = if frame_handle.is_some() { 2 } else { 1 };
            match wait_for_input(&handles[..count], timeout) {
                WAIT_FAILED => return Err(Error::from_thread()),
                WAIT_OBJECT_0 => { with_app(App::tick); }
                outcome if active && (frame_handle.is_some() && outcome.0 == WAIT_OBJECT_0.0 + 1
                    || outcome == WAIT_TIMEOUT && frame_handle.is_none() && frame_wait <= notice_wait) =>
                {
                    let now = Instant::now();
                    frame_clock.fired(now);
                    dialog_frame = dialog_motion;
                    if page_motion { with_app(|app| app.animate_frame(now)); }
                }
                WAIT_TIMEOUT => {}
                _ => {
                    for _ in 0..64 {
                        if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            break;
                        }
                        if msg.message == WM_QUIT {
                            break 'main;
                        }
                        if matches!(msg.message, WM_KEYDOWN | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_NCLBUTTONDOWN | WM_MOUSEWHEEL) { LAST_INPUT.set(Some(Instant::now())); }
                        if matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN) { shell::set_keyboard_cues(false); }
                        if msg.message == WM_KEYDOWN && [VK_TAB, VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END, VK_PRIOR, VK_NEXT].iter().any(|key| msg.wParam.0 == usize::from(key.0)) {
                            shell::set_keyboard_cues(true);
                        }
                        if with_app(|app| app.dialog_input(&msg)) == Some(true) { break; }
                        if matches!(msg.message, WM_KEYDOWN | WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
                            with_app(|app| app.settle_row_input(msg.hwnd));
                        }
                        if msg.message == WM_KEYDOWN && dispatch_key(hwnd, msg.hwnd, KeyPress { code: msg.wParam.0, repeated: msg.lParam.0 & (1 << 30) != 0 }) {
                            break;
                        }
                        let painted = msg.message == WM_PAINT;
                        if !IsDialogMessageW(hwnd, &msg).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if !painted { break; }
                    }
                }
            }
        }
        if let Some(error) = WINDOW_ERROR.take() { return Err(error); }
    }
    Ok(())
}

fn startup_bounds(logical: (i32, i32), dpi: u32, work: Option<RECT>) -> RECT {
    let bounds = rect(0, 0, scale(logical.0.max(paint::APP_MIN_WIDTH), dpi), scale(logical.1.max(paint::APP_MIN_HEIGHT), dpi));
    let (w, h) = size(bounds);
    if let Some(work) = work {
        let (available_w, available_h) = size(work);
        let (w, h) = (w.min(available_w), h.min(available_h));
        rect(work.left + (available_w - w) / 2, work.top + (available_h - h) / 2, w, h)
    } else {
        rect(0, 0, w, h)
    }
}

pub fn start(load_error: Option<io::Error>, copied: io::Result<Option<engine::data::KeptCopy>>) -> std::result::Result<(), String> {
    catch_unwind(AssertUnwindSafe(|| run(load_error, copied))).unwrap_or_else(|cause| Err(panic_error(cause.as_ref())))
        .map_err(|error| i18n::fmt("native.start.failed", &[&error.to_string()]))
}
