use std::ffi::{OsStr, OsString};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, WaitForSingleObject};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct Apartment(std::marker::PhantomData<*mut ()>);

impl Apartment {
    fn open() -> windows::core::Result<Self> {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
        #[expect(clippy::disallowed_methods)]
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?; }
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Com::CoUninitialize(); }
    }
}

pub(super) fn in_apartment<T: Send>(work: impl FnOnce() -> windows::core::Result<T>) -> windows::core::Result<T> {
    let _apartment = Apartment::open()?;
    work().map_err(|error| windows::core::Error::from_hresult(error.code()))
}

#[cfg(test)]
#[test]
fn an_error_loses_its_objects_before_its_apartment_closes() {
    use std::{cell::Cell, rc::Rc};
    use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL};
    use windows::Win32::System::Com::{APTTYPE, APTTYPE_MAINSTA, APTTYPE_STA, APTTYPEQUALIFIER, CoGetApartmentType, IErrorInfo, IErrorInfo_Impl, SetErrorInfo};
    use windows::core::{BSTR, GUID, Result, implement};

    fn open() -> bool {
        let mut kind = APTTYPE::default();
        unsafe { CoGetApartmentType(&mut kind, &mut APTTYPEQUALIFIER::default()) }.is_ok() && [APTTYPE_STA, APTTYPE_MAINSTA].contains(&kind)
    }

    #[implement(IErrorInfo)]
    struct Kept(Rc<Cell<Option<bool>>>);

    impl Drop for Kept {
        fn drop(&mut self) { self.0.set(Some(open())); }
    }

    impl IErrorInfo_Impl for Kept_Impl {
        fn GetGUID(&self) -> Result<GUID> { Err(E_NOTIMPL.into()) }
        fn GetSource(&self) -> Result<BSTR> { Err(E_NOTIMPL.into()) }
        fn GetDescription(&self) -> Result<BSTR> { Err(E_NOTIMPL.into()) }
        fn GetHelpFile(&self) -> Result<BSTR> { Err(E_NOTIMPL.into()) }
        fn GetHelpContext(&self) -> Result<u32> { Err(E_NOTIMPL.into()) }
    }

    let released = Rc::new(Cell::new(None));
    let failed = in_apartment(|| {
        unsafe { SetErrorInfo(0, &IErrorInfo::from(Kept(released.clone())))?; }
        Err::<(), _>(E_FAIL.into())
    });
    assert_eq!((failed.map_err(|error| error.code()), released.get()), (Err(E_FAIL), Some(true)));
    assert!(!open());
}

pub fn set_caption_dark(hwnd: windows::Win32::Foundation::HWND, dark: bool) {
    dwm_attr(hwnd, windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(dark));
}

pub fn set_rounded_frame(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Graphics::Dwm::*;
    dwm_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
    dwm_attr(hwnd, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
}

fn dwm_attr<T>(hwnd: windows::Win32::Foundation::HWND, attr: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE, value: T) {
    let _ = unsafe { windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(hwnd, attr, (&raw const value).cast(), std::mem::size_of::<T>() as u32) };
}

pub fn restart_elevated(owner: Option<windows::Win32::Foundation::HWND>) -> std::io::Result<()> {
    use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};

    let path = std::env::current_exe()?;
    if !super::fsx::local_drive_path(&path.to_string_lossy()) {
        return Err(std::io::Error::other("refused"));
    }
    let exe = HSTRING::from(path.as_os_str());
    let dir = HSTRING::from(super::winenv::system_dir().as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        hwnd: owner.unwrap_or_default(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: w!("--relaunch"),
        lpDirectory: PCWSTR(dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(os_error)
}

pub(super) fn os_error(error: windows::core::Error) -> std::io::Error {
    let code = error.code().0 as u32;
    if code & 0xFFFF_0000 == 0x8007_0000 { std::io::Error::from_raw_os_error((code & 0xFFFF) as i32) } else { std::io::Error::other(error) }
}

pub fn system_tool(program: &str) -> PathBuf {
    if program.contains(['\\', '/', ':']) {
        return PathBuf::from(program);
    }
    let system = super::winenv::system_dir();
    [system, super::winenv::windows_dir()].into_iter().map(|d| d.join(program)).find(|p| p.is_file()).unwrap_or_else(|| system.join(program))
}

#[derive(Debug)]
pub struct Reported(pub String);

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for Reported {}

pub fn hidden(program: &str) -> Command {
    let mut c = Command::new(system_tool(program));
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

pub fn command_failure(bytes: &[u8]) -> std::io::Error {
    use windows::Win32::Globalization::{CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
    let text = if bytes.is_empty() {
        String::new()
    } else {
        let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
        let need = unsafe { MultiByteToWideChar(CP_OEMCP, flags, bytes, None) };
        if need <= 0 {
            String::from_utf8_lossy(bytes).trim().to_string()
        } else {
            let mut wide = vec![0u16; need as usize];
            let got = unsafe { MultiByteToWideChar(CP_OEMCP, flags, bytes, Some(&mut wide)) };
            String::from_utf16_lossy(&wide[..(got.max(0) as usize).min(wide.len())]).trim().to_string()
        }
    };
    let text = text.strip_prefix("ERROR:").map_or(text.as_str(), str::trim_start);
    if text.is_empty() { std::io::Error::other("toolfailed") } else { std::io::Error::other(Reported(text.to_string())) }
}

fn token_dword(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> std::io::Result<u32> {
    let (mut value, mut len) = (0u32, 0u32);
    unsafe { GetTokenInformation(token, class, Some((&raw mut value).cast()), 4, &mut len) }.map_err(|_| std::io::Error::last_os_error())?;
    Ok(value)
}

pub(super) fn with_current_token<T>(f: impl FnOnce(HANDLE) -> std::io::Result<T>) -> std::io::Result<T> {
    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|_| std::io::Error::last_os_error())?;
    let guard = TokenGuard(token);
    f(guard.0)
}

pub fn elevation() -> std::io::Result<bool> {
    with_current_token(|t| token_dword(t, TokenElevation).map(|v| v != 0))
}

pub struct ShellToken {
    handle: HANDLE,
    direct: bool,
}

impl Drop for ShellToken {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

fn process_image(process: HANDLE) -> Option<PathBuf> {
    use windows::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    use windows::core::PWSTR;
    let mut buf = vec![0u16; 260];
    loop {
        let mut len = buf.len() as u32;
        if unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.is_ok() {
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(122) || buf.len() >= 32768 {
            return None;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

fn is_explorer(process: HANDLE) -> bool {
    let expected = super::winenv::windows_dir().join("explorer.exe");
    match (process_image(process).and_then(|p| super::fsx::norm_key(&p)), super::fsx::norm_key(&expected)) {
        (Some(actual), Some(expected)) => actual == expected,
        _ => false,
    }
}

fn same_user_default_elevated(token: HANDLE) -> bool {
    use windows::Win32::Security::{TokenElevationType, TokenElevationTypeDefault};
    token_dword(token, TokenElevationType).is_ok_and(|kind| kind == TokenElevationTypeDefault.0 as u32)
        && matches!((user_sid(), token_sid(token)), (Ok(own), Ok(shell)) if own == shell)
}

pub fn shell_token() -> Option<ShellToken> {
    use windows::Win32::Security::{DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TokenPrimary};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let explorer = is_explorer(process);
        if !explorer {
            let _ = CloseHandle(process);
            return None;
        }
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY | TOKEN_DUPLICATE, &mut token);
        let _ = CloseHandle(process);
        opened.ok()?;
        let mut token = ShellToken { handle: token, direct: false };
        if token_dword(token.handle, TokenElevation).unwrap_or(1) != 0 {
            if same_user_default_elevated(token.handle) {
                token.direct = true;
                return Some(token);
            }
            return None;
        }
        let mut primary = HANDLE::default();
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        DuplicateTokenEx(token.handle, access, None, SecurityImpersonation, TokenPrimary, &mut primary).ok()?;
        Some(ShellToken { handle: primary, direct: false })
    }
}

pub(super) fn safe_quote(path: &Path) -> Option<OsString> {
    let raw = path.as_os_str();
    let bytes = raw.as_encoded_bytes();
    if bytes.is_empty() || bytes.iter().any(|&b| matches!(b, b'"' | b'\r' | b'\n' | 0)) {
        return None;
    }
    let text = raw.to_string_lossy();
    let drive_root = text.len() == 3 && text.as_bytes()[0].is_ascii_alphabetic() && text.as_bytes()[1] == b':' && matches!(text.as_bytes()[2], b'\\' | b'/');
    if drive_root {
        return Some(OsString::from(format!("{}:\\", text.as_bytes()[0] as char)));
    }
    let trimmed = text.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }
    Some(OsString::from(format!("\"{trimmed}\"")))
}

pub fn quoted(path: &Path) -> OsString {
    if let Some(q) = safe_quote(path) {
        return q;
    }
    let cleaned: String = path.to_string_lossy().chars().filter(|c| !matches!(c, '"' | '\r' | '\n' | '\0')).collect();
    let trimmed = cleaned.trim_end_matches(['\\', '/']);
    OsString::from(format!("\"{trimmed}\""))
}

struct ProcessHandle(HANDLE);
unsafe impl Send for ProcessHandle {}
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[link(name = "userenv")]
unsafe extern "system" {
    fn CreateEnvironmentBlock(env: *mut *mut std::ffi::c_void, token: HANDLE, inherit: i32) -> i32;
    fn DestroyEnvironmentBlock(env: *mut std::ffi::c_void) -> i32;
}

struct EnvBlock(*mut std::ffi::c_void);
impl Drop for EnvBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DestroyEnvironmentBlock(self.0); }
        }
    }
}

fn spawn_with_handle(token: &ShellToken, program: &Path, args: &OsStr) -> std::io::Result<Option<ProcessHandle>> {
    let cwd = super::winenv::system_dir();
    if token.direct {
        let mut cmd = Command::new(program);
        cmd.current_dir(cwd);
        if !args.is_empty() {
            cmd.raw_arg(args);
        }
        return cmd.spawn().map(|_| None);
    }
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Threading::{CREATE_PROCESS_LOGON_FLAGS, CreateProcessWithTokenW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW};
    use windows::core::{PCWSTR, PWSTR};
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    let mut env = std::ptr::null_mut();
    if unsafe { CreateEnvironmentBlock(&mut env, token.handle, 0) } == 0 || env.is_null() {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "unable to build user environment"));
    }
    let _env_guard = EnvBlock(env);
    let app: Vec<u16> = program.as_os_str().encode_wide().chain(Some(0)).collect();
    let dir: Vec<u16> = cwd.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut command_line = quoted(program);
    command_line.push(" ");
    command_line.push(args);
    let mut line: Vec<u16> = command_line.encode_wide().chain(Some(0)).collect();
    let startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessWithTokenW(token.handle, CREATE_PROCESS_LOGON_FLAGS(0), PCWSTR(app.as_ptr()), Some(PWSTR(line.as_mut_ptr())),
            PROCESS_CREATION_FLAGS(CREATE_UNICODE_ENVIRONMENT), Some(env), PCWSTR(dir.as_ptr()), &startup, &mut info)
            .map_err(os_error)?;
        let _ = CloseHandle(info.hThread);
    }
    Ok(Some(ProcessHandle(info.hProcess)))
}

pub fn spawn_with(token: &ShellToken, program: &Path, args: &OsStr) -> std::io::Result<()> {
    spawn_with_handle(token, program, args).map(drop)
}

pub fn launch(program: &str, args: &OsStr) -> std::io::Result<()> {
    if args.as_encoded_bytes().iter().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
        return Err(std::io::Error::other("refused"));
    }
    let exe = system_tool(program);
    if !is_admin() {
        return Command::new(exe).current_dir(super::winenv::system_dir()).raw_arg(args).spawn().map(drop);
    }
    let token = shell_token().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::PermissionDenied, "the desktop shell is unavailable"))?;
    spawn_with(&token, &exe, args)
}

type Pinned = (Option<super::fsx::PinnedDir>, Option<std::fs::File>, std::path::PathBuf);

fn pin_plain(path: &std::path::Path, is_dir: bool) -> Option<Pinned> {
    if is_dir {
        let pin = super::fsx::PinnedDir::open(path).ok()?;
        let canonical = super::fsx::dos_path(pin.handle())?;
        return Some((Some(pin), None, canonical));
    }
    let pin = super::fsx::PinnedDir::open(path.parent()?).ok()?;
    let file = pin.read_file(path.file_name()?).ok()?;
    let canonical = super::fsx::dos_path(&file)?;
    Some((Some(pin), Some(file), canonical))
}

#[expect(clippy::disallowed_methods)]
pub fn reveal(path: &std::path::Path, is_dir: bool) {
    let pinned = pin_plain(path, is_dir)
        .or_else(|| super::fsx::open_unlinked(path, is_dir).map(|(file, canonical)| (None, Some(file), canonical)));
    let Some((pin, file, canonical)) = pinned else { return };
    let Some(arg) = safe_quote(&canonical) else { return };
    let args = if is_dir {
        arg
    } else {
        let mut args = OsString::from("/select,");
        args.push(arg);
        args
    };
    let exe = system_tool("explorer.exe");
    let hold = if !is_admin() {
        Command::new(exe).current_dir(super::winenv::system_dir()).raw_arg(&args).spawn().ok().map(|child| {
            let _ = super::pool::spawn(move || {
                let _keep = (pin, file);
                unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 2000); }
            });
        })
    } else if let Some(token) = shell_token() {
        spawn_with_handle(&token, &exe, &args).ok().map(|proc_handle| {
            let _ = super::pool::spawn(move || {
                let _keep = (pin, file);
                if let Some(handle) = proc_handle {
                    unsafe { WaitForSingleObject(handle.0, 2000); }
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
            });
        })
    } else {
        None
    };
    let _ = hold;
}

pub fn user_sid() -> std::io::Result<String> { with_current_token(token_sid) }

pub fn shell_user_sid() -> Option<String> {
    let token = shell_token()?;
    token_sid(token.handle).ok()
}

fn token_sid(token: HANDLE) -> std::io::Result<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{TOKEN_USER, TokenUser};
    unsafe {
        let mut buf = [0u64; 64];
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), std::mem::size_of_val(&buf) as u32, &mut len).map_err(std::io::Error::other)?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut text = windows::core::PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(std::io::Error::other)?;
        let sid = text.to_string().map_err(std::io::Error::other);
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        sid
    }
}

pub fn is_admin() -> bool {
    static ADMIN: OnceLock<bool> = OnceLock::new();
    *ADMIN.get_or_init(|| elevation().unwrap_or(false))
}

pub fn shell_user_is_self() -> bool {
    static SAME: OnceLock<bool> = OnceLock::new();
    *SAME.get_or_init(|| !is_admin() || matches!((user_sid(), shell_user_sid()), (Ok(own), Some(shell)) if own == shell))
}

pub fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> Option<R> + Sync) -> Vec<R> {
    par_map_with(items, super::cpu::io_threads(), || Some(()), |_, item| f(item))
}

pub fn par_map_with<T: Sync, R: Send, S>(items: &[T], threads: usize, open: impl Fn() -> Option<S> + Sync, f: impl Fn(&S, &T) -> Option<R> + Sync) -> Vec<R> {
    let threads = threads.min(items.len() / 8 + 1);
    if threads <= 1 {
        let Some(state) = open() else { return Vec::new() };
        return items.iter().filter_map(|item| f(&state, item)).collect();
    }
    let next = AtomicUsize::new(0);
    let chunk = (items.len() / (threads * 4)).max(1);
    let mut parts: Vec<(usize, Vec<R>)> = super::pool::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    let Some(state) = open() else { return done };
                    loop {
                        let start = next.fetch_add(chunk, Ordering::Relaxed);
                        if start >= items.len() {
                            break done;
                        }
                        let end = (start + chunk).min(items.len());
                        done.push((start, items[start..end].iter().filter_map(|item| f(&state, item)).collect::<Vec<R>>()));
                    }
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    parts.sort_unstable_by_key(|p| p.0);
    parts.into_iter().flat_map(|p| p.1).collect()
}

pub struct Stamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

pub fn now_local() -> Stamp {
    let t = unsafe { GetLocalTime() };
    Stamp { year: t.wYear, month: t.wMonth, day: t.wDay, hour: t.wHour, minute: t.wMinute, second: t.wSecond }
}

fn valid_date(year: u16, month: u16, day: u16) -> bool {
    let days = match month {
        2 if year.is_multiple_of(400) || (year.is_multiple_of(4) && !year.is_multiple_of(100)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    year > 0 && day > 0 && day <= days
}

pub(super) fn valid_stamp(stamp: &str) -> bool {
    if stamp.len() != 15 || !stamp.bytes().enumerate().all(|(i, b)| if i == 8 { b == b'-' } else { b.is_ascii_digit() }) {
        return false;
    }
    let number = |start, end| stamp[start..end].parse::<u16>().unwrap_or(u16::MAX);
    valid_date(number(0, 4), number(4, 6), number(6, 8)) && number(9, 11) < 24 && number(11, 13) < 60 && number(13, 15) < 60
}

pub(super) fn split_stamp(stem: &str) -> Option<(&str, &str)> {
    let (stamp, suffix) = stem.split_at_checked(15)?;
    valid_stamp(stamp).then_some((stamp, suffix))
}

#[test]
fn backup_and_report_names_share_dates_but_keep_distinct_sequences() {
    use super::{backups::backup_order, report::report_id};
    for (stamp, valid) in [
        ("20000229-235959", true), ("19000229-000000", false), ("20240229-000000", true),
        ("20261231-240000", false), ("20261301-000000", false), ("20261231-235960", false),
        ("20261231-236000", false), ("20261231-2359\u{ff11}", false), ("", false),
    ] {
        assert_eq!(backup_order(stamp).is_some(), valid);
        assert_eq!(report_id(&format!("clean-{stamp}.txt")).is_some(), valid);
    }
    let stamp = "20261231-235959";
    for seq in 1..=100 {
        let backup = format!("{stamp}-{seq}");
        let report = format!("{stamp}_{seq:010}");
        assert_eq!(backup_order(&backup).is_some(), seq <= 99);
        assert_eq!(report_id(&format!("clean-{report}.txt")), Some((stamp, seq)));
        assert!(backup_order(&report).is_none());
        assert!(report_id(&format!("clean-{backup}.txt")).is_none());
    }
}

pub fn stamp_name() -> String {
    let s = now_local();
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", s.year, s.month, s.day, s.hour, s.minute, s.second)
}

pub fn filetime_now() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    since.saturating_add(11_644_473_600).saturating_mul(10_000_000)
}

#[cfg(test)]
#[test]
fn safe_quote_normalizes_trailing_slashes_and_rejects_injection() {
    assert_eq!(safe_quote(Path::new("C:\\")).as_deref(), Some(OsStr::new("C:\\")));
    assert_eq!(safe_quote(Path::new("C:\\Program Files\\App\\")).as_deref(), Some(OsStr::new("\"C:\\Program Files\\App\"")));
    assert!(safe_quote(Path::new("C:\\bad\"path")).is_none());
    assert!(safe_quote(Path::new("C:\\bad\npath")).is_none());
}
