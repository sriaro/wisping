use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_COMMON_BUTTON_FLAGS, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0,
    TD_ERROR_ICON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_SIZE_TO_CONTENT, TDN_BUTTON_CLICKED, TaskDialog,
    TaskDialogIndirect,
};
use windows::core::{HSTRING, PCWSTR, w};

const BTN_COPY: i32 = 100;
const BTN_CLOSE: i32 = 101;
const CF_UNICODETEXT: u32 = 13;

struct DialogText<'a> {
    full: &'a str,
}

pub fn fatal(text: &str) {
    let heading = crate::i18n::get("fatal.title");
    let body = text.replace("\r\n", "\n").replace('\r', "\n").trim().to_string();
    let full = format!("{heading}\n\n{body}");
    let heading_w = HSTRING::from(heading.as_str());
    let body_w = HSTRING::from(body.as_str());
    let copy_w = HSTRING::from(crate::i18n::get("fatal.copy"));
    let close_w = HSTRING::from(crate::i18n::get("fatal.close"));
    let buttons = [
        TASKDIALOG_BUTTON { nButtonID: BTN_COPY, pszButtonText: PCWSTR(copy_w.as_ptr()) },
        TASKDIALOG_BUTTON { nButtonID: BTN_CLOSE, pszButtonText: PCWSTR(close_w.as_ptr()) },
    ];
    let mut state = DialogText { full: &full };
    let cfg = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT,
        pszWindowTitle: w!("Wisping"),
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: TD_ERROR_ICON },
        pszMainInstruction: PCWSTR(heading_w.as_ptr()),
        pszContent: PCWSTR(body_w.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: BTN_CLOSE,
        pfCallback: Some(callback),
        lpCallbackData: (&raw mut state) as isize,
        ..Default::default()
    };
    let mut pressed = 0;
    if unsafe { TaskDialogIndirect(&cfg, Some(&mut pressed), None, None) }.is_err() {
        unsafe {
            let _ = TaskDialog(None, None, w!("Wisping"), &heading_w, &body_w, TASKDIALOG_COMMON_BUTTON_FLAGS(1), TD_ERROR_ICON, None);
        }
    }
}

unsafe extern "system" fn callback(hwnd: HWND, msg: TASKDIALOG_NOTIFICATIONS, wp: WPARAM, _lp: LPARAM, data: isize) -> windows::core::HRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if msg == TDN_BUTTON_CLICKED && wp.0 as i32 == BTN_COPY && data != 0 {
            let text = unsafe { &*(data as *const DialogText<'_>) }.full;
            let _ = copy_to_clipboard(hwnd, text);
            return S_FALSE;
        }
        S_OK
    })).unwrap_or(S_OK)
}

pub(crate) fn copy_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let units: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2) else { return false; };
        let p = GlobalLock(h) as *mut u16;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
            let _ = GlobalUnlock(h);
            if OpenClipboard(Some(hwnd)).is_ok() {
                let ok = EmptyClipboard().is_ok() && SetClipboardData(CF_UNICODETEXT, Some(HANDLE(h.0))).is_ok();
                let _ = CloseClipboard();
                if ok { return true; }
            }
        }
        let _ = GlobalFree(Some(h));
        false
    }
}
