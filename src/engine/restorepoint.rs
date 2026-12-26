use windows::Win32::System::Restore::{
    BEGIN_SYSTEM_CHANGE, END_SYSTEM_CHANGE, MODIFY_SETTINGS, RESTOREPOINTINFOW, SRSetRestorePointW, STATEMGRSTATUS,
};

use super::{data, sys};

const MAX_DESC: usize = 63;

pub fn description(text: &str) -> [u16; 256] {
    let mut out = [0u16; 256];
    let mut written = 0;
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if written + encoded.len() > MAX_DESC {
            break;
        }
        out[written..written + encoded.len()].copy_from_slice(encoded);
        written += encoded.len();
    }
    out
}

pub fn create(text: &str) -> bool {
    if !sys::is_admin() {
        return false;
    }
    let mut info = RESTOREPOINTINFOW { dwEventType: BEGIN_SYSTEM_CHANGE, dwRestorePtType: MODIFY_SETTINGS, ..Default::default() };
    info.szDescription = description(text);
    let mut status = STATEMGRSTATUS::default();
    let begun = unsafe { SRSetRestorePointW(&info, &mut status) }.as_bool();
    let (code, seq) = unsafe { (std::ptr::addr_of!(status.nStatus).read_unaligned().0, std::ptr::addr_of!(status.llSequenceNumber).read_unaligned()) };
    if !begun || code != 0 {
        data::log(&format!("restore point not created (status {})", code));
        return false;
    }
    let mut end = RESTOREPOINTINFOW { dwEventType: END_SYSTEM_CHANGE, dwRestorePtType: MODIFY_SETTINGS, llSequenceNumber: seq, ..Default::default() };
    end.szDescription = description(text);
    let closed = unsafe { SRSetRestorePointW(&end, &mut status) }.as_bool();
    data::log(if closed { "restore point created" } else { "restore point could not be closed" });
    closed
}

#[cfg(test)]
#[test]
fn description_never_splits_utf16_surrogate_pair() {
    let text = format!("{}{}", "a".repeat(62), "\u{1F600}");
    let wide = description(&text);
    let len = wide.iter().position(|&c| c == 0).unwrap();
    assert_eq!(len, 62);
    assert!(String::from_utf16(&wide[..len]).is_ok());
}
