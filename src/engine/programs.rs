use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use windows::Win32::Foundation::{CloseHandle, ERROR_ELEVATION_REQUIRED};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW};
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::data;
use super::fileinfo;
use super::fsx;
use super::regbackup::{self, Hive};
use super::registry;
use super::sys;
use super::winenv;

const CV: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall";
const CV_WOW: &str = "SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall";

#[derive(Clone, PartialEq, Eq)]
pub struct Program {
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub size: u64,
    pub date: String,
    pub location: String,
    pub command: String,
    pub user: bool,
}

fn date_of(raw: &str) -> String {
    let r = raw.trim();
    if r.len() == 8 && sys::valid_stamp(&format!("{r}-000000")) {
        return format!("{}-{}-{}", &r[..4], &r[4..6], &r[6..8]);
    }
    String::new()
}

fn is_update(name: &str, release: &str) -> bool {
    let r = release.to_lowercase();
    if matches!(r.as_str(), "update" | "security update" | "hotfix" | "service pack" | "critical update") {
        return true;
    }
    let n = name.to_lowercase();
    n.starts_with("update for ") || n.starts_with("security update for ") || n.starts_with("hotfix for ")
}

pub fn list() -> Vec<Program> {
    collect(false)
}

pub(super) fn list_all() -> Vec<Program> {
    collect(true)
}

fn collect(include_components: bool) -> Vec<Program> {
    let sources = [(Hive::Machine, CV), (Hive::Machine, CV_WOW), (Hive::User, CV)];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (hive, path) in sources {
        let Ok(key) = hive.open(path) else { continue };
        for name in key.enum_keys().flatten() {
            let Ok(s) = registry::target::open_read(&key, &name) else { continue };
            if !include_components && (regbackup::read_dword(&s, "SystemComponent") == Some(1) || regbackup::has_value(&s, "ParentKeyName")) {
                continue;
            }
            let Some(display) = regbackup::read_string(&s, "DisplayName").map(|d| d.trim().to_string()).filter(|d| !d.is_empty()) else { continue };
            if is_update(&display, &regbackup::read_string(&s, "ReleaseType").unwrap_or_default()) {
                continue;
            }
            let location = regbackup::read_string(&s, "InstallLocation").unwrap_or_default().trim().trim_matches('"').replace('/', "\\");
            let command = regbackup::read_string(&s, "UninstallString").map(|c| c.trim().to_string()).unwrap_or_default();
            if command.is_empty() && (!include_components || location.is_empty()) {
                continue;
            }
            let version = regbackup::read_string(&s, "DisplayVersion").unwrap_or_default().trim().to_string();
            let publisher = regbackup::read_string(&s, "Publisher").unwrap_or_default().trim().to_string();
            if !include_components && !seen.insert((display.to_lowercase(), version.clone(), publisher.to_lowercase())) {
                continue;
            }
            out.push(Program {
                name: display,
                publisher,
                version,
                size: regbackup::read_dword(&s, "EstimatedSize").unwrap_or(0) as u64 * 1024,
                date: date_of(&regbackup::read_string(&s, "InstallDate").unwrap_or_default()),
                location,
                command,
                user: hive == Hive::User,
            });
        }
    }
    out
}

pub fn split_for(command: &str, per_user: bool) -> Option<(String, String)> {
    let c = command.trim();
    if c.is_empty() || c.contains(['\r', '\n', '\0']) {
        return None;
    }
    let (exe, args) = if let Some(rest) = c.strip_prefix('"') {
        let end = rest.find('"')?;
        (rest[..end].replace('/', "\\"), rest[end + 1..].trim().to_string())
    } else if let Some((name, rest)) = c.split_once(char::is_whitespace)
        && name.eq_ignore_ascii_case("msiexec")
    {
        (name.to_owned(), rest.trim().to_owned())
    } else {
        let cut = registry::cut_existing_ext(&c.replace('/', "\\"), &[".exe"])?;
        let args = c[cut.len()..].trim().to_string();
        (cut, args)
    };
    let leaf = exe.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase();
    let is_msi = leaf == "msiexec" || leaf == "msiexec.exe";
    if per_user && !is_msi && (SHELLS.contains(&leaf.as_str()) || super::tasks::HOSTS.contains(&leaf.as_str())) {
        return None;
    }
    let exe = if is_msi {
        if per_user {
            if !msi_args_ok(&args) { return None; }
        } else {
            let lower = args.to_lowercase();
            if lower.contains("http://") || lower.contains("https://") || lower.contains("ftp://") || lower.contains("\\\\") {
                return None;
            }
        }
        sys::system_tool("msiexec.exe").to_string_lossy().into_owned()
    } else {
        exe
    };
    let b = exe.as_bytes();
    let absolute = b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    (absolute && !exe.starts_with("\\\\") && fsx::local_drive_path(&exe) && exe.to_lowercase().ends_with(".exe") && !exe.contains(['<', '>', '|', '"', '*', '?', '%'])).then_some((exe, args))
}

pub(super) const SHELLS: [&str; 18] = [
    "cmd.exe", "cmd", "powershell.exe", "powershell", "pwsh.exe", "pwsh", "wscript.exe", "cscript.exe", "mshta.exe", "bash.exe", "wsl.exe", "conhost.exe", "rundll32.exe", "regsvr32.exe", "forfiles.exe", "schtasks.exe", "certutil.exe", "bitsadmin.exe",
];

fn msi_args_ok(args: &str) -> bool {
    let lower = args.to_lowercase();
    let mut words = lower.split_whitespace();
    let Some(first) = words.next() else { return false };
    let guid = match first.get(..2) {
        Some("/x") | Some("/i") if first.len() > 2 => first[2..].to_string(),
        Some("/x") | Some("/i") => words.next().unwrap_or("").to_string(),
        _ => return false,
    };
    super::regscan::is_guid(&guid) && words.all(|w| ["/qb", "/qb-", "/qb!", "/qn", "/qr", "/quiet", "/passive", "/norestart", "/promptrestart", "/forcerestart"].contains(&w))
}

pub const ELEVATED_USER_ENTRY: &str = "per-user uninstaller refused while elevated";

pub fn refused_elevated(p: &Program, elevated: bool) -> bool {
    p.user && elevated
}

pub fn startable(p: &Program) -> bool {
    split_for(&p.command, p.user).is_some()
}

fn spawn_direct(exe: &Path, args: &str, dir: &Path) -> io::Result<()> {
    let app = HSTRING::from(exe.as_os_str());
    let work = HSTRING::from(dir.as_os_str());
    let mut cmdline = sys::quoted(exe);
    if !args.is_empty() {
        cmdline.push(" ");
        cmdline.push(args);
    }
    use std::os::windows::ffi::OsStrExt;
    let mut line: Vec<u16> = cmdline.encode_wide().chain(Some(0)).collect();
    let startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(PCWSTR(app.as_ptr()), Some(PWSTR(line.as_mut_ptr())), None, None, false,
            PROCESS_CREATION_FLAGS(0), None, PCWSTR(work.as_ptr()), &startup, &mut info)
            .map_err(sys::os_error)?;
        let _ = CloseHandle(info.hThread);
        let _ = CloseHandle(info.hProcess);
    }
    Ok(())
}

fn start_error(error: io::Error) -> io::Error {
    if matches!(error.raw_os_error(), Some(225 | 226 | 1223)) { error } else { io::Error::other("nostart") }
}

#[cfg(test)]
#[test]
fn cancelled_and_blocked_uninstallers_keep_their_reason() {
    for code in [225, 226, 1223] { assert_eq!(start_error(io::Error::from_raw_os_error(code)).raw_os_error(), Some(code)); }
    for error in [io::Error::from_raw_os_error(193), io::Error::other("unknown")] { assert_eq!(start_error(error).to_string(), "nostart"); }
}

pub fn launch_uninstaller(p: &Program) -> io::Result<()> {
    if refused_elevated(p, sys::is_admin()) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, ELEVATED_USER_ENTRY));
    }
    if !list().iter().any(|current| current == p) { return Err(io::Error::other("itemchanged")); }
    let err = || io::Error::other("nouninstaller");
    let (exe, args) = split_for(&p.command, p.user).ok_or_else(|| io::Error::other("noplain"))?;
    let exe_path = Path::new(&exe);
    let (parent, name) = (exe_path.parent().ok_or_else(err)?, exe_path.file_name().ok_or_else(err)?);
    let dir_pin = fsx::PinnedDir::open(parent).map_err(|_| err())?;
    let file = dir_pin.read_file(name).map_err(|_| err())?;
    let canonical = fsx::dos_path(&file).ok_or_else(err)?;
    let canonical_parent = canonical.parent().ok_or_else(err)?;
    let elevated = sys::is_admin();
    if elevated {
        let shared = winenv::var("ProgramData").filter(|d| winenv::inside(&canonical, Path::new(d)));
        let guarded = match &shared {
            Some(root) => fsx::is_admin_only_below(&dir_pin, Path::new(root), &file),
            None => sys::shell_user_is_self() || fsx::is_admin_only_file(&dir_pin, &file),
        };
        let writable_dir = !guarded || data::cleaned_root(canonical_parent)
            || winenv::var("Public").is_some_and(|d| winenv::inside(&canonical, Path::new(&d)))
            || fileinfo::WRITABLE_UNDER_WINDOWS.iter().any(|d| winenv::inside(&canonical, &winenv::windows_dir().join(d)));
        if writable_dir {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"));
        }
    }
    let started = spawn_direct(&canonical, &args, canonical_parent);
    let result = match started {
        Ok(()) => Ok(()),
        Err(error) if !elevated && error.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED.0 as i32) => {
            let file_wide = HSTRING::from(canonical.as_os_str());
            let dir_wide = HSTRING::from(canonical_parent.as_os_str());
            let params = HSTRING::from(args.as_str());
            let mut info = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
                lpVerb: w!("open"),
                lpFile: PCWSTR(file_wide.as_ptr()),
                lpParameters: if args.is_empty() { PCWSTR::null() } else { PCWSTR(params.as_ptr()) },
                lpDirectory: PCWSTR(dir_wide.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            #[expect(clippy::disallowed_methods)]
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            let shell = unsafe { ShellExecuteExW(&mut info) };
            if com.is_ok() {
                unsafe { CoUninitialize() };
            }
            shell.map_err(|error| start_error(sys::os_error(error)))
        }
        Err(error) => Err(start_error(error)),
    };
    drop(file);
    drop(dir_pin);
    result
}

pub fn install_dirs() -> HashMap<String, String> {
    folder_names(list().into_iter().map(|program| (program.location, program.name)))
}

fn folder_names(found: impl IntoIterator<Item = (String, String)>) -> HashMap<String, String> {
    let mut names: HashMap<String, String> = HashMap::new();
    for (location, name) in found {
        if location.len() <= 5 || location.as_bytes()[1] != b':' { continue; }
        let path = location.trim_end_matches('\\');
        let folder = path.rsplit('\\').next().unwrap_or(path);
        names.entry(path.to_lowercase())
            .and_modify(|current| if !current.eq_ignore_ascii_case(&name) { *current = folder.to_owned(); }).or_insert(name);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::{folder_names, split_for};

    #[test]
    fn forward_slashes_in_uninstall_paths_are_accepted() -> std::io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("slash test {}", std::process::id()));
        std::fs::create_dir(&folder)?;
        let exe = folder.join("uninst.exe");
        std::fs::write(&exe, b"x")?;
        let (plain, slashed) = (exe.to_str().unwrap().to_owned(), exe.to_str().unwrap().replace('\\', "/"));
        for command in [format!("\"{slashed}\" /S http://a/b"), format!("{slashed} /S http://a/b"), format!("{plain} /S http://a/b")] {
            let (program, args) = split_for(&command, false).unwrap();
            assert_eq!((program.as_str(), args.as_str()), (plain.as_str(), "/S http://a/b"), "{command}");
        }
        assert!(split_for("\"//server/share/uninst.exe\" /S", false).is_none());
        std::fs::remove_dir_all(folder)
    }

    #[test]
    fn a_folder_shared_by_programs_keeps_its_own_name() {
        let found = [("C:\\Apps\\Adobe\\", "Encoder"), ("C:\\Apps\\Adobe", "Premiere"), ("C:\\Apps\\Adobe", "Photo"), ("C:\\Apps\\Steam", "Steam"), ("C:\\Apps\\STEAM", "steam"), ("D:\\", "Root")];
        let names = folder_names(found.map(|(path, name)| (path.to_owned(), name.to_owned())));
        assert_eq!((names.len(), names["c:\\apps\\adobe"].as_str(), names["c:\\apps\\steam"].as_str()), (2, "Adobe", "Steam"));
    }

    #[test]
    fn uninstaller_split_rejects_env_unc_hosts_and_remote_msi() {
        assert!(split_for("C:\\App\\%TEMP%\\uninst.exe", false).is_none());
        assert!(split_for("\\\\server\\share\\uninst.exe", false).is_none());
        assert!(split_for("C:\\Windows\\System32\\pcalua.exe -a C:\\x.exe", true).is_none());
        assert!(split_for("C:\\Windows\\System32\\wmic.exe product call uninstall", true).is_none());
        assert!(split_for("msiexec /i https://evil.example/a.msi", false).is_none());
        assert!(split_for("msiexec /i \\\\evil\\share\\a.msi", false).is_none());
        assert!(split_for("MsiExec.exe /X{12345678-1234-1234-1234-1234567890AB}", true).is_some());
        assert!(split_for("C:\\Windows\\System32\\msiexec.exe /X{12345678-1234-1234-1234-1234567890AB} /qn", true).is_some());
        assert!(split_for("MsiExec.exe /i C:\\evil.msi", true).is_none());
        assert!(split_for("\"C:\\App\\uninstall.exe\" /S", false).is_some());
    }
}
