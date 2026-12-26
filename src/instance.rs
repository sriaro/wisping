use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible};
use windows::core::{BOOL, HSTRING};

static SESSION: AtomicIsize = AtomicIsize::new(0);
static ACCOUNT: AtomicIsize = AtomicIsize::new(0);

fn names(silent: bool, user: Option<&str>) -> [Option<HSTRING>; 2] {
    let session = (!silent || user.is_none()).then(|| HSTRING::from("Local\\Wisping.SingleInstance"));
    [session, user.map(|user| HSTRING::from(format!("Global\\Wisping.SingleInstance.{user}")))]
}

pub fn claim_instance(silent: bool, wait_ms: u64) -> bool {
    claim_all([&SESSION, &ACCOUNT], &names(silent, crate::engine::sys::user_sid().ok().as_deref()), wait_ms)
}

fn claim_all(slots: [&AtomicIsize; 2], names: &[Option<HSTRING>; 2], wait_ms: u64) -> bool {
    let started = std::time::Instant::now();
    let claimed = slots.iter().zip(names).all(|(slot, name)| {
        let left = wait_ms.saturating_sub(started.elapsed().as_millis() as u64);
        name.as_ref().is_none_or(|name| claim(slot, name, left))
    });
    if !claimed { for slot in slots { release(slot); } }
    claimed
}

fn release(slot: &AtomicIsize) {
    let handle = slot.swap(0, Ordering::SeqCst);
    if handle != 0 { let _ = unsafe { windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(handle as *mut c_void)) }; }
}

#[expect(clippy::disallowed_methods)]
fn claim(slot: &AtomicIsize, name: &HSTRING, wait_ms: u64) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        let created = unsafe { CreateMutexW(None, true, name) };
        let taken = match created {
            Ok(handle) => {
                if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                    let _ = unsafe { CloseHandle(handle) };
                    true
                } else {
                    slot.store(handle.0 as isize, Ordering::SeqCst);
                    false
                }
            }
            Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0) => true,
            Err(_) => return false,
        };
        if !taken {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
#[test]
fn a_silent_clean_waits_only_for_its_own_account() {
    let claimed = |silent, user| names(silent, user).map(|name| name.map(|name| name.to_string()));
    let (session, account) = (Some(r"Local\Wisping.SingleInstance".into()), Some(r"Global\Wisping.SingleInstance.S-1-5-21".into()));
    assert_eq!(claimed(true, Some("S-1-5-21")), [None, account.clone()]);
    assert_eq!(claimed(false, Some("S-1-5-21")), [session.clone(), account]);
    for silent in [false, true] { assert_eq!(claimed(silent, None), [session.clone(), None]); }
}

#[cfg(test)]
#[test]
fn a_name_is_claimed_once_until_it_is_released() {
    let (first, second) = (AtomicIsize::new(0), AtomicIsize::new(0));
    for scope in ["Local", "Global"] {
        let name = HSTRING::from(format!("{scope}\\Wisping.Test.{}", std::process::id()));
        assert!(claim(&first, &name, 0));
        assert!(!claim(&second, &name, 0));
        release(&first);
        assert!(claim(&second, &name, 0));
        release(&second);
    }
}

#[cfg(test)]
#[test]
#[expect(clippy::disallowed_methods)]
fn a_name_that_may_not_be_opened_is_waited_for() {
    use windows::Win32::Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::CreateMutexW;
    let name = HSTRING::from(format!("Local\\Wisping.Test.Closed.{}", std::process::id()));
    let mut closed = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(windows::core::w!("D:P"), 1, &mut closed, None) }.unwrap();
    let access = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: closed.0, bInheritHandle: false.into() };
    let other = AtomicIsize::new(unsafe { CreateMutexW(Some(&access), true, &name) }.unwrap().0 as isize);
    let own = AtomicIsize::new(0);
    assert!(!claim(&own, &name, 0));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(150));
            release(&other);
        });
        assert!(claim(&own, &name, 60_000));
    });
    release(&own);
}

#[cfg(test)]
#[test]
fn a_failed_claim_keeps_no_name() {
    let slots: [_; 4] = std::array::from_fn(|_| AtomicIsize::new(0));
    let names = ["First", "Second"].map(|name| Some(HSTRING::from(format!("Local\\Wisping.Test.{name}.{}", std::process::id()))));
    for name in names.iter().flatten() {
        assert!(claim(&slots[3], name, 0));
        assert!(!claim_all([&slots[0], &slots[1]], &names, 0));
        release(&slots[3]);
        assert!(claim_all([&slots[2], &slots[3]], &names, 0));
        slots.iter().for_each(release);
    }
}

unsafe extern "system" fn find_other(hwnd: HWND, lparam: LPARAM) -> BOOL {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != unsafe { GetCurrentProcessId() } && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let mut title = [0u16; 16];
            let n = unsafe { GetWindowTextW(hwnd, &mut title) };
            if n > 0 && String::from_utf16_lossy(&title[..n as usize]) == "Wisping" && same_image(pid) {
                unsafe { *(lparam.0 as *mut isize) = hwnd.0 as isize };
                return BOOL(0);
            }
        }
        BOOL(1)
    })).unwrap_or(BOOL(0))
}

fn same_image(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    use windows::core::PWSTR;
    let Some(own) = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())) else { return false };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(process);
        ok
    };
    ok && std::path::Path::new(&String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])).file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(&own))
}

#[expect(clippy::disallowed_methods)]
pub fn activate_existing(wait_ms: u64) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, SetForegroundWindow, ShowWindow};
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    let mut found: isize = 0;
    loop {
        unsafe {
            let _ = EnumWindows(Some(find_other), LPARAM(&mut found as *mut isize as isize));
        }
        if found != 0 || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if found == 0 {
        return false;
    }
    let hwnd = HWND(found as *mut c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    true
}
