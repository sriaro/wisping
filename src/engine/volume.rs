use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::{E_ACCESSDENIED, E_NOINTERFACE, E_UNEXPECTED, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree,
};
use windows::Win32::System::Registry::HKEY;
use windows::Win32::UI::LegacyWindowsEnvironmentFeatures::{
    EMPTY_VOLUME_CACHE_FLAGS, IEmptyVolumeCache, IEmptyVolumeCache2, IEmptyVolumeCacheCallBack, IEmptyVolumeCacheCallBack_Impl,
};
use windows::core::{ComObject, GUID, HRESULT, HSTRING, Interface, PCWSTR, PWSTR, Result, implement};
use winreg::RegKey;
use winreg::enums::{KEY_READ, KEY_WOW64_64KEY};

use super::{fsx, registry, winenv};

const HANDLERS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\VolumeCaches";

const NAME: &str = "Thumbnail Cache";
const CLASS: GUID = GUID::from_u128(0x889900c3_59f3_4c2f_ae21_a409ea01e605);

fn checked_key() -> Result<RegKey> {
    let registry_error = |e: std::io::Error| e.raw_os_error().map_or(E_UNEXPECTED, |code| HRESULT::from_win32(code as u32));
    let key = registry::target::open(true, &format!(r"{HANDLERS}\{NAME}"), KEY_READ | KEY_WOW64_64KEY, false)
        .map_err(registry_error)?;
    let id: String = key.get_value("").map_err(registry_error)?;
    if !id.eq_ignore_ascii_case(&format!("{{{CLASS:?}}}")) { return Err(E_UNEXPECTED.into()); }
    Ok(key)
}

fn with_cache<T: Send>(empty: T, work: impl FnOnce(&Session) -> Result<T>) -> Result<T> {
    let key = checked_key()?;
    let windows = winenv::windows_dir().to_str().filter(|s| fsx::local_drive_path(s)).ok_or(E_UNEXPECTED)?;
    let drive = HSTRING::from(windows.get(..3).ok_or(E_UNEXPECTED)?);
    let name = HSTRING::from(NAME);
    super::sys::in_apartment(|| {
        let cache: IEmptyVolumeCache = unsafe { CoCreateInstance(&CLASS, None, CLSCTX_INPROC_SERVER)? };
        let mut flags = EMPTY_VOLUME_CACHE_FLAGS::default();
        let mut title = PWSTR::null();
        let mut description = PWSTR::null();
        let mut button = PWSTR::null();
        let handle = HKEY(key.raw_handle());
        let status = unsafe {
            match cache.cast::<IEmptyVolumeCache2>() {
                Ok(v2) => (v2.vtable().InitializeEx)(v2.as_raw(), handle, PCWSTR(drive.as_ptr()), PCWSTR(name.as_ptr()),
                    &mut title, &mut description, &mut button, &mut flags),
                Err(e) if e.code() == E_NOINTERFACE => (cache.vtable().Initialize)(cache.as_raw(), handle, PCWSTR(drive.as_ptr()),
                    &mut title, &mut description, &mut flags),
                Err(e) => return Err(e),
            }
        };
        for text in [title, description, button] {
            if !text.is_null() { unsafe { CoTaskMemFree(Some(text.0.cast())); } }
        }
        if status == S_FALSE { return Ok(empty); }
        completed(status)?;
        work(&Session::new(cache))
    })
}

pub(super) fn scan() -> Result<u64> { with_cache(0, Session::space_used) }

pub(super) fn clean(limit: u64) -> Result<Option<Receipt>> {
    if limit == 0 { return Ok(Some(Receipt::default())); }
    with_cache(Some(Receipt::default()), |session| session.purge(limit))
}

#[derive(Clone, Copy)]
pub(super) enum Issue {
    Estimate(HRESULT),
    Changed,
    Cleanup(HRESULT),
    Verify(HRESULT),
    Unchanged,
    Increased(u64),
}

impl Issue {
    pub fn failed(self) -> bool {
        !matches!(self, Self::Unchanged | Self::Increased(_))
    }

    pub fn message(self) -> String {
        let (stage, code) = match self {
            Self::Estimate(S_FALSE) => return "Windows could not calculate the initial size (0x00000001).".into(),
            Self::Verify(S_FALSE) => return "Windows could not verify the remaining size (0x00000001).".into(),
            Self::Estimate(code) => ("Estimate", code),
            Self::Cleanup(code) => ("Cleanup", code),
            Self::Verify(code) => ("Verification", code),
            Self::Changed => return "Skipped because the estimate grew. Review the new size and confirm again.".into(),
            Self::Unchanged => return "Estimate unchanged after cleanup.".into(),
            Self::Increased(bytes) => return format!("Estimate rose by {}. No space counted.", super::data::format_size(bytes)),
        };
        let reason = if code == E_ACCESSDENIED { "denied" } else { "failed" };
        format!("{stage} {reason} (0x{:08X}).", code.0)
    }
}

#[derive(Default)]
pub(super) struct Receipt {
    bytes: u64,
    reported: u64,
}

impl Receipt {
    pub fn verified(&self, remaining: u64) -> std::result::Result<u64, Issue> {
        if self.bytes == 0 && remaining > 0 { return Err(Issue::Changed); }
        if remaining > self.bytes { return Err(Issue::Increased(remaining - self.bytes)); }
        if remaining != 0 && remaining == self.bytes { return Err(Issue::Unchanged); }
        let reduction = self.bytes - remaining;
        Ok(if self.reported == 0 { reduction } else { reduction.min(self.reported) })
    }
}

fn completed(status: HRESULT) -> Result<()> {
    if status == S_OK { Ok(()) } else { Err(windows::core::Error::from_hresult(status)) }
}

struct Session {
    cache: IEmptyVolumeCache,
    callback: IEmptyVolumeCacheCallBack,
    progress: ComObject<Progress>,
}

impl Session {
    fn new(cache: IEmptyVolumeCache) -> Self {
        let progress = ComObject::new(Progress { freed: AtomicU64::new(0) });
        let callback = progress.to_interface::<IEmptyVolumeCacheCallBack>();
        Self { cache, callback, progress }
    }

    fn space_used(&self) -> Result<u64> {
        let mut bytes = u64::MAX;
        let status = unsafe { (self.cache.vtable().GetSpaceUsed)(self.cache.as_raw(), &mut bytes, self.callback.as_raw()) };
        completed(status)?;
        if bytes == u64::MAX { return Err(E_UNEXPECTED.into()); }
        Ok(bytes)
    }

    fn purge(&self, limit: u64) -> Result<Option<Receipt>> {
        let bytes = self.space_used()?;
        if bytes == 0 { return Ok(Some(Receipt::default())); }
        if bytes > limit { return Ok(None); }
        let status = unsafe { (self.cache.vtable().Purge)(self.cache.as_raw(), bytes, self.callback.as_raw()) };
        completed(status)?;
        Ok(Some(Receipt { bytes, reported: self.progress.freed.load(Ordering::Relaxed) }))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = unsafe { self.cache.Deactivate() };
    }
}

#[implement(IEmptyVolumeCacheCallBack)]
struct Progress {
    freed: AtomicU64,
}

impl IEmptyVolumeCacheCallBack_Impl for Progress_Impl {
    fn ScanProgress(&self, _: u64, _: u32, _: &PCWSTR) -> Result<()> { Ok(()) }

    fn PurgeProgress(&self, freed: u64, _: u64, _: u32, _: &PCWSTR) -> Result<()> {
        self.freed.store(freed, Ordering::Relaxed);
        Ok(())
    }
}
