use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible};
use windows::core::{BOOL, w};

static INSTANCE: AtomicIsize = AtomicIsize::new(0);

pub fn claim_instance(wait_ms: u64) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        let created = unsafe { CreateMutexW(None, true, w!("Local\\Wisping.SingleInstance")) };
        let taken = match created {
            Ok(handle) => {
                if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                    let _ = unsafe { CloseHandle(handle) };
                    true
                } else {
                    INSTANCE.store(handle.0 as isize, Ordering::SeqCst);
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
