use std::alloc::{self, GlobalAlloc, System};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{File, FileTimes};
use std::io::{BufRead, BufReader, Error, Read, Write};
use std::os::windows::fs::FileTimesExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::{FILETIME, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BitBlt, DCX_CACHE, GetDCEx, ReleaseDC, SRCCOPY};
use windows::Win32::System::Memory::{GetProcessHeaps, HeapLock, HeapUnlock, HeapWalk, PROCESS_HEAP_ENTRY};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentThread, GetGuiResources, GetProcessHandleCount, GetSystemTimes, SetThreadAffinityMask};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VIRTUAL_KEY, VK_ESCAPE, VK_HOME, VK_NEXT, VK_RETURN, VK_SPACE};
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, FindWindowExW, GetClientRect, GetDlgCtrlID, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    LB_GETCOUNT, LB_SETCURSEL, LBN_SELCHANGE, PostMessageW, SHOW_WINDOW_CMD, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SetWindowPos, ShowWindowAsync, WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WM_KEYDOWN, WM_MOUSEMOVE, WM_SETTEXT, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WS_POPUP, WS_VISIBLE};
use windows::core::{PCWSTR, w};

use crate::engine::{data, fsx, lock::LockExt, settings};
use super::dialog::{self, Choice, Dialog, Prompt, Request};
use super::paint::{Layout, PICTURE_BYTES, Palette, Surface};
use super::{MainWindow, PATH, Page, REST_AFTER, ROWS, SCAN, TABS, acrylic, backups, clean, motion, overview, programs, registry, send, shell, skin::Theme, startup, toast::Toast, tools, wide};

const DESKTOP: &str = "WISPING_TEST_DESKTOP";
const FOLDER: &str = "WISPING_TEST_FOLDER";
const LOOK: &str = "look ";
const STILL: &str = "still";
const PLAIN: &str = "plain";
const SCALE: &str = "scale ";
const HOLD: &str = "hold";
const GO: &str = "go";
const BLOCKS: &str = "blocks";
const BUSY_BLOCK: u16 = 4;
const PATIENCE: Duration = Duration::from_secs(120);
const LONGEST_SILENCE: Duration = Duration::from_secs(600);
const IDLE: Duration = Duration::from_secs(3);
const LONG_IDLE: Duration = Duration::from_secs(25);
const CURSOR_BLINKS: Duration = Duration::from_secs(3);
const HEAP_AT_REST: usize = 8 << 20;
const OLD: Duration = Duration::from_secs(100 * 24 * 60 * 60);
const _: () = assert!(IDLE.as_secs() > REST_AFTER.as_secs());

const ALL_ACCESS: u32 = 0x1000_0000;

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateDesktopW(name: *const u16, device: *const u16, mode: *const c_void, flags: u32, access: u32, security: *const c_void) -> isize;
    fn OpenDesktopW(name: *const u16, flags: u32, inherit: i32, access: u32) -> isize;
    fn SetThreadDesktop(desktop: isize) -> i32;
    fn CloseDesktop(desktop: isize) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryProcessCycleTime(process: HANDLE, cycles: *mut u64) -> i32;
    fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut [usize; 10], size: u32) -> i32;
}

struct CountedHeap;

#[global_allocator]
static HEAP: CountedHeap = CountedHeap;
static HEAP_BYTES: AtomicUsize = AtomicUsize::new(0);
pub(super) static PAINTS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
pub(super) static DPI: AtomicU32 = AtomicU32::new(0);
pub(super) static WORK: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for CountedHeap {
    unsafe fn alloc(&self, layout: alloc::Layout) -> *mut u8 {
        HEAP_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: alloc::Layout) -> *mut u8 {
        HEAP_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: alloc::Layout, size: usize) -> *mut u8 {
        HEAP_BYTES.fetch_add(size.wrapping_sub(layout.size()), Ordering::Relaxed);
        unsafe { System.realloc(block, layout, size) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: alloc::Layout) {
        HEAP_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(block, layout) }
    }
}

fn blocks_in_use() -> BTreeMap<u32, usize> {
    let (mut heaps, mut sizes, mut blocks) = ([HANDLE::default(); 256], Vec::with_capacity(1 << 18), BTreeMap::new());
    let count = unsafe { GetProcessHeaps(&mut heaps) } as usize;
    for &heap in &heaps[..count] {
        let mut block = PROCESS_HEAP_ENTRY::default();
        unsafe {
            HeapLock(heap).unwrap();
            while sizes.len() < sizes.capacity() && HeapWalk(heap, &mut block).is_ok() {
                if block.wFlags & BUSY_BLOCK != 0 { sizes.push(block.cbData); }
            }
            HeapUnlock(heap).unwrap();
        }
    }
    for size in sizes { *blocks.entry(size).or_default() += 1; }
    blocks
}

struct Free(Instant, u64);

impl Free {
    fn now() -> Self { Self(Instant::now(), Self::processors()) }

    fn processors() -> u64 {
        let mut free = FILETIME::default();
        unsafe { GetSystemTimes(Some(&mut free), None, None) }.unwrap();
        u64::from(free.dwHighDateTime) << 32 | u64::from(free.dwLowDateTime)
    }

    fn elapsed(&self) -> Duration { self.0.elapsed().min(Duration::from_nanos((Self::processors() - self.1) * 100)) }
}

pub(super) fn hidden_window() -> MainWindow {
    MainWindow(unsafe { CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), None, WS_POPUP, 0, 0, 800, 600, None, None, None, None) }.unwrap())
}

struct Desktop(isize);

impl Desktop {
    fn create(name: &str) -> Self {
        Self::checked(unsafe { CreateDesktopW(wide(name).as_ptr(), std::ptr::null(), std::ptr::null(), 0, ALL_ACCESS, std::ptr::null()) })
    }

    fn open(name: &str) -> Self { Self::checked(unsafe { OpenDesktopW(wide(name).as_ptr(), 0, 0, ALL_ACCESS) }) }

    fn checked(desktop: isize) -> Self {
        assert_ne!(desktop, 0, "{}", Error::last_os_error());
        Self(desktop)
    }

    fn enter(&self) { assert_ne!(unsafe { SetThreadDesktop(self.0) }, 0, "{}", Error::last_os_error()); }
}

impl Drop for Desktop {
    fn drop(&mut self) { unsafe { CloseDesktop(self.0); } }
}

fn windows_in(parent: Option<HWND>, class: PCWSTR) -> impl Iterator<Item = HWND> {
    let next = move |last| unsafe { FindWindowExW(parent, last, class, None) }.ok();
    std::iter::successors(next(None), move |&last| next(Some(last)))
}

fn visible(window: &HWND) -> bool { unsafe { IsWindowVisible(*window) }.as_bool() }

fn id_of(control: HWND) -> i32 { unsafe { GetDlgCtrlID(control) } }

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

struct Program {
    child: Child,
    output: BufReader<ChildStdout>,
    folder: Folder,
    window: HWND,
    full: usize,
}

impl Program {
    fn start(test: &str, desktop: &str, page: Page) -> Self {
        let own = std::env::temp_dir().join(format!("wisping-idle-{}-{:?}", std::process::id(), std::thread::current().id()));
        let folder = Folder((0..100).map(|copy| own.with_extension(copy.to_string())).find(|path| fsx::PinnedDir::create_private(path).is_ok()).unwrap());
        let (temp, saved) = (folder.0.join("Temp"), Page::SAVED_ORDER.iter().position(|&known| known == page).unwrap());
        std::fs::write(folder.0.join("settings.ini"), format!("format=wisping-settings-1\nremember=1\npage={saved}\nwidth=1080\nheight=764\ncomplete=1\n")).unwrap();
        std::fs::create_dir(&temp).unwrap();
        for name in ["one.bin", "two.bin"] { std::fs::write(folder.0.join(name), vec![7; 1_200_000]).unwrap(); }
        for name in ["one.tmp", "two.tmp"] {
            let (file, old) = (File::create(temp.join(name)).unwrap(), SystemTime::now() - OLD);
            file.set_len(5000).unwrap();
            file.set_times(FileTimes::new().set_created(old).set_accessed(old).set_modified(old)).unwrap();
        }
        let page = page.label();
        let mut child = Command::new(std::env::current_exe().unwrap()).args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(DESKTOP, desktop).env(FOLDER, &folder.0).envs(["LOCALAPPDATA", "APPDATA"].map(|name| (name, &folder.0)))
            .envs(["TEMP", "TMP"].map(|name| (name, &temp))).creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut program = Self { child, output, folder, window: HWND::default(), full: 0 };
        let start = Free::now();
        while program.window.is_invalid() {
            assert!(program.child.try_wait().unwrap().is_none() && start.elapsed() < PATIENCE, "no window on page {page}");
            std::thread::sleep(Duration::from_millis(50));
            program.window = windows_in(None, w!("WispingMainWindow")).filter(visible).find(|&window| {
                let mut owner = 0;
                unsafe { GetWindowThreadProcessId(window, Some(&mut owner)); }
                owner == program.child.id()
            }).unwrap_or_default();
        }
        let mut area = RECT::default();
        unsafe { GetClientRect(program.window, &mut area) }.unwrap();
        program.full = area.right as usize * area.bottom as usize * 4;
        program
    }

    fn process(&self) -> HANDLE { HANDLE(self.child.as_raw_handle()) }

    fn cycles(&self) -> u64 {
        let mut cycles = 0;
        assert_ne!(unsafe { QueryProcessCycleTime(self.process(), &mut cycles) }, 0);
        cycles
    }

    fn wait_until_idle(&self, time: Duration, state: &str) { self.wait_for_rest(time, state, Free::elapsed); }

    fn wait_for_rest(&self, time: Duration, state: &str, passed: fn(&Free) -> Duration) {
        let (start, mut cycles, mut since) = (Free::now(), self.cycles(), Free::now());
        while passed(&since) < time {
            assert!(start.elapsed() < PATIENCE, "the processor is used without a pause: {state}");
            std::thread::sleep(Duration::from_millis(20));
            let now = self.cycles();
            if now != cycles { (cycles, since) = (now, Free::now()); }
        }
    }

    fn settle(&self, state: &str) { self.wait_until_idle(Duration::from_millis(100), state); }

    fn wait_until_rested(&mut self, state: &str, most: usize) {
        let start = Free::now();
        loop {
            self.wait_until_idle(IDLE, state);
            let kept = self.pictures();
            if kept <= most { return; }
            assert!(start.elapsed() < PATIENCE, "{kept} bytes of pictures are kept instead of {most}: {state}");
        }
    }

    fn ask(&mut self, wish: &str) -> String {
        let _ = writeln!(self.child.stdin.as_mut().unwrap(), "{wish}");
        let mut output = String::new();
        loop {
            let read = self.output.read_line(&mut output).unwrap();
            assert_ne!(read, 0, "the program ended early: {output}");
            if let Some((_, answer)) = output.trim_end().rsplit_once("answer ") { return answer.into(); }
        }
    }

    fn counts(&mut self) -> [usize; 4] {
        let answer = self.ask("");
        let mut counts = answer.split(' ').map(|count| count.parse().unwrap());
        std::array::from_fn(|_| counts.next().unwrap())
    }

    fn blocks(&mut self) -> BTreeMap<u32, usize> {
        self.ask(BLOCKS).split(' ').map(|block| block.split_once(':').unwrap()).map(|(size, count)| (size.parse().unwrap(), count.parse().unwrap())).collect()
    }

    fn pictures(&mut self) -> usize { self.counts()[0] }

    fn open_page(&self, page: Page) {
        self.post(WM_COMMAND, usize::from(shell::PAGE_FIRST) + Page::ALL.iter().position(|&known| known == page).unwrap());
    }

    fn picture(&self) -> Vec<u32> {
        let mut area = RECT::default();
        unsafe { GetClientRect(self.window, &mut area) }.unwrap();
        let (mut copy, mut picture) = (Surface::new(area.right, area.bottom).unwrap(), Vec::new());
        unsafe {
            let window = GetDCEx(Some(self.window), None, DCX_CACHE);
            BitBlt(copy.dc, 0, 0, area.right, area.bottom, Some(window), 0, 0, SRCCOPY).unwrap();
            ReleaseDC(Some(self.window), window);
        }
        copy.write_pixels(|pixels| picture.extend(pixels.iter().map(|pixel| pixel & 0xffffff)));
        picture
    }

    fn settle_and_rest(&self, state: &str) {
        self.settle(state);
        std::thread::sleep(REST_AFTER + Duration::from_millis(300));
        self.settle(state);
    }

    fn draw_again(&self, state: &str) {
        send(self.window, WM_SYSCOLORCHANGE, 0, 0);
        self.settle(state);
    }

    fn check_picture(&mut self, state: &str, show: impl Fn(&mut Self)) {
        for _ in 0..3 {
            show(self);
            self.settle_and_rest(state);
            let shown = self.picture();
            self.draw_again(state);
            let start = Instant::now();
            while start.elapsed() < CURSOR_BLINKS {
                if self.picture() == shown { return; }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        panic!("the window does not show what it draws: {state}");
    }

    fn in_use(&mut self) -> [usize; 6] {
        let (mut handles, mut counters) = (0, [0; 10]);
        let size = std::mem::size_of_val(&counters) as u32;
        let (user, gdi) = unsafe {
            GetProcessHandleCount(self.process(), &mut handles).unwrap();
            assert_ne!(K32GetProcessMemoryInfo(self.process(), &mut counters, size), 0);
            (GetGuiResources(self.process(), GR_USEROBJECTS), GetGuiResources(self.process(), GR_GDIOBJECTS))
        };
        let [pictures, heap, ..] = self.counts();
        [user as usize, gdi as usize, handles as usize, pictures, heap, counters[9]]
    }

    fn controls(&self) -> impl Iterator<Item = HWND> { windows_in(Some(self.window), PCWSTR::null()).filter(visible) }

    fn shows(&self, control: u16) -> bool { self.controls().any(|known| id_of(known) == i32::from(control)) }

    fn press(&self, button: u16) {
        assert!(self.shows(button) || (TABS..TABS + 4).contains(&button), "no button {button}");
        self.post(WM_COMMAND, usize::from(button));
    }

    fn control(&self, id: u16) -> HWND { windows_in(Some(self.window), PCWSTR::null()).find(|&control| id_of(control) == i32::from(id)).unwrap() }

    fn post(&self, message: u32, value: usize) { unsafe { PostMessageW(Some(self.window), message, WPARAM(value), LPARAM(0)) }.unwrap(); }

    fn type_key(&self, window: HWND, key: VIRTUAL_KEY) {
        unsafe { PostMessageW(Some(window), WM_KEYDOWN, WPARAM(usize::from(key.0)), LPARAM(1)) }.unwrap();
        self.settle("after a key");
    }

    fn show(&self, state: SHOW_WINDOW_CMD) { unsafe { let _ = ShowWindowAsync(self.window, state); } }

    fn paints_after(&mut self, message: u32) -> [usize; 2] {
        let before = self.counts();
        send(self.window, message, 0, 0);
        let mut paints = [0; 2];
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(10));
            let now = self.counts();
            paints = [now[2] - before[2], now[3] - before[3]];
            if paints[0] > 0 { break; }
        }
        paints
    }

    fn wait_for_paints(&mut self, state: &str) {
        let (start, before) = (Free::now(), self.counts()[2]);
        while self.counts()[2] < before + 8 {
            assert!(start.elapsed() < PATIENCE, "the window is not painted any more: {state}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn close(mut self) {
        self.post(WM_CLOSE, 0);
        let mut output = String::new();
        self.output.read_to_string(&mut output).unwrap();
        assert!(self.child.wait().unwrap().success() && output.contains("1 passed"), "{output}");
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn give_up(folder: &Path) {
    for _ in 0..50 {
        if std::fs::remove_dir_all(folder).is_ok() { break; }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(1);
}

fn start_random_numbers() {
    for processor in 0..std::thread::available_parallelism().map_or(1, |count| count.get()) {
        std::thread::spawn(move || {
            unsafe { SetThreadAffinityMask(GetCurrentThread(), 1 << processor); }
            std::hint::black_box(std::hash::RandomState::new());
        }).join().unwrap();
    }
}

fn run_program(desktop: &str) {
    let folder = PathBuf::from(std::env::var_os(FOLDER).unwrap());
    let (late, alone) = (folder.clone(), folder.clone());
    let heard = Arc::new(Mutex::new(Free::now()));
    let last = heard.clone();
    std::thread::spawn(move || {
        let left = || LONGEST_SILENCE.saturating_sub(last.locked().elapsed()).as_secs();
        while let left @ 1.. = left() { std::thread::sleep(Duration::from_secs(left)); }
        let _ = writeln!(std::io::stdout(), "the program is not asked any more");
        give_up(&late);
    });
    std::thread::spawn(move || {
        let (mut output, mut held) = (std::io::stdout(), None);
        for wish in std::io::stdin().lines().map_while(Result::ok) {
            *heard.locked() = Free::now();
            if let Some(look) = wish.strip_prefix(LOOK) {
                motion::STILL.store(look.contains(STILL), Ordering::Relaxed);
                acrylic::MISSING.store(look.contains(PLAIN), Ordering::Relaxed);
            }
            if let Some(dpi) = wish.strip_prefix(SCALE) { DPI.store(dpi.parse().unwrap(), Ordering::Relaxed); }
            if wish == GO { held = None; }
            if wish == HOLD { held = held.or_else(|| Some(WORK.locked())); }
            let answer = if wish == BLOCKS { blocks_in_use().iter().map(|(size, count)| format!("{size}:{count}")).collect::<Vec<_>>() }
                else { [&PICTURE_BYTES, &HEAP_BYTES, &PAINTS[0], &PAINTS[1]].map(|count| count.load(Ordering::Relaxed).to_string()).into() };
            if writeln!(output, "answer {}", answer.join(" ")).and_then(|()| output.flush()).is_err() { break; }
        }
        give_up(&alone);
    });
    start_random_numbers();
    let desktop = Desktop::open(desktop);
    std::thread::scope(|scope| scope.spawn(|| {
        desktop.enter();
        data::with_test_root(&folder, || {
            settings::load()?;
            super::start(None, Ok(None)).map_err(Error::other)
        }).unwrap();
    }).join().unwrap());
}

fn visit(program: &Program, page: Page) {
    let shown = [overview::SCAN_ALL, clean::ANALYZE, SCAN, startup::REFRESH, registry::SCAN, programs::REFRESH, tools::LIST, backups::TAB_FIRST][page as usize];
    let start = Free::now();
    while !program.shows(shown) {
        assert!(start.elapsed() < PATIENCE, "page {} does not open", page.label());
        program.open_page(page);
        program.settle("after a page change");
    }
}

fn buttons(page: Page) -> &'static [u16] {
    match page {
        Page::Overview => &[overview::SCAN_ALL, overview::REFRESH_DRIVES],
        Page::Clean => &[clean::ANALYZE],
        Page::Disk => &[TABS, TABS + 1, TABS + 2, TABS + 3],
        Page::Programs => &[programs::REFRESH, programs::SORT_FIRST, programs::SORT_LAST],
        Page::Startup => &[startup::REFRESH, startup::TAB_FIRST, startup::TAB_LAST],
        Page::Registry => &[registry::SCAN, registry::STANDARD],
        Page::Tools => &[shell::THEME],
        Page::Backups => &[backups::TAB_FIRST, backups::TAB_LAST],
    }
}

fn scan(program: &Program, folder: &Path) {
    send(program.control(PATH), WM_SETTEXT, 0, wide(&folder.to_string_lossy()).as_ptr() as isize);
    program.press(SCAN);
    program.settle("after a disk scan");
}

fn use_page(program: &Program, page: Page) {
    let press = |button| {
        program.press(button);
        program.settle("after a button");
    };
    if page == Page::Disk {
        for folder in [&program.folder.0.join("missing"), &program.folder.0] { scan(program, folder); }
    }
    for &button in buttons(page) {
        if button != overview::REFRESH_DRIVES || program.shows(button) { press(button); }
    }
    if page == Page::Clean { program.type_key(program.control(clean::LIST), VK_SPACE); }
    if page == Page::Programs {
        send(program.control(programs::SEARCH), WM_SETTEXT, 0, wide("a").as_ptr() as isize);
        program.settle("after a search");
        press(programs::CLEAR_SEARCH);
    }
}

fn open_and_close(program: &Program, list: u16) {
    let (list, closed, start) = (program.control(list), program.controls().count(), Free::now());
    let open = || {
        assert!(start.elapsed() < PATIENCE, "a row does not open or close");
        program.controls().count() != closed
    };
    let mut row = 0;
    while !open() {
        send(list, LB_SETCURSEL, row % send(list, LB_GETCOUNT, 0, 0).max(1) as usize, 0);
        program.type_key(list, VK_RETURN);
        row += 1;
    }
    while open() { program.type_key(program.window, VK_ESCAPE); }
}

#[derive(Clone, Copy)]
enum Act {
    Visit([Page; 2]),
    Use(Page),
    Inspect,
    Scan,
    Point,
}

impl Act {
    fn page(self) -> Page {
        match self {
            Self::Visit([page, _]) | Self::Use(page) => page,
            Self::Inspect => Page::Clean,
            Self::Scan => Page::Disk,
            Self::Point => Page::Startup,
        }
    }

    fn name(self) -> String {
        match self {
            Self::Visit(pages) => format!("visits to {}", pages.map(Page::label).join(" and ")),
            Self::Use(page) => format!("uses of {}", page.label()),
            Self::Inspect => "opened details".into(),
            Self::Scan => "disk scans in new sizes".into(),
            Self::Point => "new colours, opened rows and mouse moves".into(),
        }
    }

    fn run(self, program: &mut Program, round: usize) {
        match self {
            Self::Visit(pages) => {
                for page in pages { visit(program, page); }
                for state in [SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE] {
                    program.show(state);
                    program.settle("after minimizing or restoring");
                }
            }
            Self::Use(page) => use_page(program, page),
            Self::Inspect => {
                if round == 0 { use_page(program, Page::Clean); }
                open_and_close(program, clean::LIST);
            }
            Self::Scan => {
                let mut area = RECT::default();
                unsafe { GetWindowRect(program.window, &mut area) }.unwrap();
                for (grown, dpi) in [(150, 120), (0, 0)] {
                    program.ask(&format!("{SCALE}{dpi}"));
                    let (width, height) = (area.right - area.left + grown, area.bottom - area.top + grown);
                    unsafe { SetWindowPos(program.window, None, 0, 0, width, height, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS) }.unwrap();
                    program.settle("after a new size");
                }
                std::fs::write(program.folder.0.join("scanned"), vec![0; round % 2]).unwrap();
                scan(program, &program.folder.0);
                program.ask(HOLD);
                for _ in 0..2 { program.press(SCAN); }
                program.ask(GO);
                program.settle("after a cancelled scan");
                for row in 0..2 {
                    send(program.control(ROWS), LB_SETCURSEL, row, 0);
                    program.post(WM_COMMAND, (LBN_SELCHANGE as usize) << 16 | usize::from(ROWS));
                    program.settle("after another row was chosen");
                }
            }
            Self::Point => {
                if send(program.control(startup::LIST), LB_GETCOUNT, 0, 0) > 0 { open_and_close(program, startup::LIST); }
                program.post(WM_SYSCOLORCHANGE, 0);
                program.settle("after new colours");
                let list = program.control(startup::LIST);
                for row in 0..5 { send(list, WM_MOUSEMOVE, 0, (10 + 40 * row) << 16 | 60); }
                program.settle("while the mouse is on a row");
                send(list, WM_MOUSELEAVE, 0, 0);
                program.settle("after the mouse left");
            }
        }
    }
}

fn repeat(mut program: Program, act: Act) {
    const TIMES: usize = 3;
    const LIMITS: [usize; 6] = [1, 1, 1, TIMES << 9, TIMES << 9, TIMES << 16];
    let (name, most) = (act.name(), program.full * if act.page() == Page::Disk { 7 } else { 5 } / 2);
    let (mut used, mut blocks, mut rounds) = (Vec::new(), BTreeMap::<u32, Vec<usize>>::new(), 0..);
    program.wait_until_idle(IDLE, "after the start");
    for times in [2, TIMES, TIMES, TIMES, TIMES, TIMES] {
        for round in rounds.by_ref().take(times) { act.run(&mut program, round); }
        program.wait_until_rested(&format!("after {name}"), most);
        used.push(program.in_use());
        for (size, count) in program.blocks() { blocks.entry(size).or_default().resize(used.len(), count); }
        blocks.retain(|&size, counts| {
            let limit = TIMES.max((TIMES << 6) / size.max(1) as usize + 1);
            counts.resize(used.len(), 0);
            counts.windows(3).all(|counts| counts[2] >= counts[0] + limit)
        });
        let steady = |kind: usize| used.windows(2).filter(|used| used[1][kind] < used[0][kind] + LIMITS[kind]).count() >= 2;
        if blocks.is_empty() && (0..LIMITS.len()).all(steady) {
            program.check_picture(&format!("after {name}"), |program| act.run(program, rounds.start));
            return program.close();
        }
    }
    panic!("{name} leave something behind: {used:?} {blocks:?}");
}

fn hurry_through_pages(mut program: Program) {
    let pages = Page::ALL.len();
    let used: Vec<_> = (0..4).map(|tour| {
        for page in Page::ALL {
            if tour == 0 { visit(&program, page); continue; }
            program.open_page(page);
            std::thread::sleep(Duration::from_millis(160));
        }
        program.wait_until_idle(Duration::from_millis(300), "after a tour through the pages");
        program.in_use()
    }).collect();
    for (kind, limit) in [pages / 2, pages / 2, pages / 2, program.full / 50, pages << 10, pages << 16].into_iter().enumerate() {
        assert!(used.windows(2).any(|tours| tours[1][kind] < tours[0][kind] + limit), "every tour through the pages leaves something behind: {used:?}");
    }
    let long_rest = |state| program.wait_for_rest(LONG_IDLE, state, |since| since.0.elapsed());
    long_rest("long after a tour through the pages");
    program.show(SW_SHOWMINNOACTIVE);
    long_rest("long after the window was minimized");
    program.close();
}

fn stay_on_page(mut program: Program, place: Page) -> Vec<i32> {
    let (page, open, minimized) = (place.label(), program.full * 5 / 2, program.full / 10);
    program.wait_until_rested(&format!("page {page}"), open);
    let controls: Vec<_> = program.controls().collect();
    assert_eq!(program.paints_after(WM_SETTINGCHANGE), [0; 2], "page {page} is painted although no setting changed");
    let start = Free::now();
    while program.paints_after(WM_SYSCOLORCHANGE)[0] == 0 { assert!(start.elapsed() < PATIENCE, "page {page} ignores new colours"); }
    program.show(SW_SHOWMINNOACTIVE);
    program.wait_until_rested(&format!("page {page} minimized"), minimized);
    program.show(SW_SHOWNOACTIVATE);
    program.wait_until_rested(&format!("page {page} restored"), open);
    let [_, _, _, pictures, heap, ..] = program.in_use();
    assert!(pictures > minimized, "page {page} is not painted again");
    assert!(heap < HEAP_AT_REST, "page {page} keeps {heap} bytes at rest");
    let controls = controls.into_iter().map(|control| {
        let id = id_of(control);
        if id == i32::from(clean::LIST) {
            for _ in 0..=send(control, LB_GETCOUNT, 0, 0) / 5 {
                send(control, WM_KEYDOWN, usize::from(VK_NEXT.0), 1);
                std::thread::sleep(Duration::from_millis(120));
            }
            assert!(program.pictures() < program.full * 11 / 2, "scrolling keeps a picture of every row");
            program.wait_until_rested(&format!("page {page} scrolled"), open);
            send(control, WM_KEYDOWN, usize::from(VK_HOME.0), 1);
        }
        id
    }).collect();
    for look in ["".into(), format!("{STILL} {PLAIN}")] {
        program.ask(&format!("{LOOK}{look}"));
        program.draw_again("after a new look");
        program.check_picture(&format!("page {page} {look}"), |program| {
            visit(program, if place == Page::Tools { Page::Backups } else { Page::Tools });
            visit(program, place);
            use_page(program, place);
        });
    }
    program.ask(&format!("{LOOK}{STILL}"));
    program.draw_again("after a new look");
    if place == Page::Disk {
        let [real, missing] = [program.folder.0.clone(), program.folder.0.join("missing")];
        program.check_picture("after a failed scan", |program| for folder in [&real, &missing] { scan(program, folder); });
        program.check_picture("equal files", |program| {
            scan(program, &real);
            for view in [0, 2] {
                program.press(TABS + view);
                program.settle("after another view was chosen");
            }
        });
        program.ask(HOLD);
        program.press(SCAN);
        program.wait_for_paints("during a disk scan");
        let shown = program.picture();
        send(program.window, WM_SYSCOLORCHANGE, 0, 0);
        program.wait_for_paints("during a disk scan");
        assert!(program.picture() == shown, "the window does not show what it draws: during a disk scan");
        program.ask(GO);
        program.settle("after a held scan");
    }
    let work = |program: &mut Program| {
        program.ask(GO);
        program.settle("before the work");
        program.ask(HOLD);
        program.press(buttons(place)[0]);
    };
    program.check_picture(&format!("page {page} at work"), work);
    program.check_picture(&format!("page {page} after the work"), |program| {
        work(program);
        program.settle("at work");
        program.draw_again("at work");
        program.ask(GO);
    });
    program.close();
    controls
}

enum Check {
    Hurry,
    Repeat(Act),
    Stay(Page),
}

#[test]
fn the_program_is_idle_on_every_page_and_leaves_nothing_behind() {
    if let Ok(desktop) = std::env::var(DESKTOP) { return run_program(&desktop); }
    let test = format!("{}::the_program_is_idle_on_every_page_and_leaves_nothing_behind", module_path!().split_once("::").unwrap().1);
    let name = format!("WispingTest{}", std::process::id());
    let desktop = Desktop::create(&name);
    let acts = [Act::Inspect, Act::Scan, Act::Point].into_iter().chain(Page::ALL.as_chunks().0.iter().copied().map(Act::Visit)).chain(Page::ALL.map(Act::Use));
    let checks: Vec<_> = [Check::Hurry].into_iter().chain(acts.map(Check::Repeat)).chain(Page::ALL.map(Check::Stay)).collect();
    let (next, pages) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|scope| scope.spawn(|| {
        desktop.enter();
        let first = unsafe { CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), None, WS_POPUP | WS_VISIBLE, 0, 0, 1, 1, None, None, None, None) }.unwrap();
        unsafe { SetFocus(Some(first)) }.unwrap();
        std::thread::scope(|scope| for _ in 0..std::thread::available_parallelism().map_or(4, |count| (2 * count.get()).min(checks.len())) {
            scope.spawn(|| {
                desktop.enter();
                while let Some(check) = checks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    match *check {
                        Check::Hurry => hurry_through_pages(Program::start(&test, &name, Page::Overview)),
                        Check::Repeat(act) => repeat(Program::start(&test, &name, act.page()), act),
                        Check::Stay(page) => {
                            let controls = stay_on_page(Program::start(&test, &name, page), page);
                            pages.locked().push(controls);
                        }
                    }
                }
            });
        });
        unsafe { DestroyWindow(first) }.unwrap();
    }).join().unwrap());
    let mut pages = pages.into_inner().unwrap();
    pages.sort();
    pages.dedup();
    assert_eq!(pages.len(), Page::ALL.len(), "two pages show the same controls");
    assert!(pages.concat().contains(&i32::from(clean::LIST)));
}

#[test]
fn dialogs_and_messages_end_and_leave_no_window_behind() {
    let desktop = Desktop::create(&format!("WispingDialogs{}", std::process::id()));
    std::thread::scope(|scope| scope.spawn(|| {
        desktop.enter();
        dialog::register(Default::default());
        let window = hidden_window();
        let (layout, theme) = (Layout::new(800, 600, 96), Theme::new(&Palette::at_night(0.0, false), false));
        let (mut dialog, mut toast, mut now) = (Dialog::default(), Toast::default(), Instant::now());
        let run = |dialog: &mut Dialog<()>, toast: &mut Toast, now: &mut Instant| {
            let start = *now;
            for step in 0..500 {
                let frames = dialog.present(&layout, theme, true, *now, false).ok().unwrap().frames;
                let wake = toast.present(window.0, &layout, theme, true, *now);
                match (frames || wake.frames, wake.deadline) {
                    (true, _) => *now += Duration::from_millis(16),
                    (false, Some(deadline)) => *now = deadline,
                    (false, None) => return (step, *now - start),
                }
            }
            panic!("a dialog or message never ends");
        };
        for round in 0..3 {
            let prompt = Prompt::confirmation("Title".into(), "Text".into(), "dialog.ok", round == 1);
            assert!(dialog.start(window.0, Request { prompt, action: Some(()) }, now).is_ok());
            for text in ["One", "Two"] { toast.push(text.into(), round == 2, now); }
            let (steps, time) = run(&mut dialog, &mut toast, &mut now);
            assert!(steps > 20 && time < Duration::from_secs(10), "{steps} {time:?}");
            assert_eq!((dialog.active(), windows_in(Some(window.0), PCWSTR::null()).count()), (true, 3));
            assert!(dialog.finish(Choice::Accept, now).is_some());
            run(&mut dialog, &mut toast, &mut now);
            assert_eq!((dialog.active(), windows_in(Some(window.0), PCWSTR::null()).count()), (false, 1));
        }
    }).join().unwrap());
}
