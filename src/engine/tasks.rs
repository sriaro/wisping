use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};

use super::data;
use super::fileinfo;
use super::encoding::{decode_checked, decode_lossy};
use super::fsx;
use super::programs;
use super::registry;
use super::startup::{StartupEntry, StartupKind};
use super::sys;
use super::regbackup::Hive;

const MAX_DEPTH: usize = 5;
const MAX_FILE: u64 = 1024 * 1024;

pub fn tasks_root() -> PathBuf {
    super::winenv::system_dir().join("Tasks")
}

fn bad_task() -> io::Error {
    io::Error::other("bad task")
}

fn child<'a, 'input>(node: roxmltree::Node<'a, 'input>, name: &str) -> Option<roxmltree::Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(name) && child.tag_name().namespace() == node.tag_name().namespace())
}

fn text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    let value = child(node, name)?;
    if value.children().any(|part| part.is_element()) { return None; }
    let text: String = value.children().filter(|part| part.is_text()).filter_map(|part| part.text()).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

const MAX_TAG_ATTRS: usize = 64;
const MAX_TOTAL_ATTRS: usize = 1024;
const MAX_ELEMENTS: usize = 4096;

fn xml_within_limits(xml: &str) -> bool {
    let bytes = xml.as_bytes();
    let mut i = 0;
    let mut elements = 0usize;
    let mut total_attrs = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &bytes[i..];
        if rest.starts_with(b"<!--") {
            let Some(end) = rest[4..].windows(3).position(|w| w == b"-->") else { return false };
            i += 4 + end + 3;
            continue;
        }
        if rest.starts_with(b"<![CDATA[") {
            let Some(end) = rest[9..].windows(3).position(|w| w == b"]]>") else { return false };
            i += 9 + end + 3;
            continue;
        }
        if rest.len() >= 9 && rest[..9].eq_ignore_ascii_case(b"<!DOCTYPE") {
            return false;
        }
        if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"<!ENTITY") {
            return false;
        }
        let closing = rest.get(1) == Some(&b'/');
        let processing = rest.get(1) == Some(&b'?');
        if !closing && !processing {
            elements += 1;
            if elements > MAX_ELEMENTS {
                return false;
            }
        }
        i += 1;
        let mut quote = 0u8;
        let mut tag_attrs = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'"' || b == b'\'' {
                quote = b;
            } else if b == b'=' {
                tag_attrs += 1;
                total_attrs += 1;
                if tag_attrs > MAX_TAG_ATTRS || total_attrs > MAX_TOTAL_ATTRS {
                    return false;
                }
            } else if b == b'>' {
                i += 1;
                break;
            }
            i += 1;
        }
        if quote != 0 {
            return false;
        }
    }
    true
}

fn parse_xml(xml: &str) -> Option<roxmltree::Document<'_>> {
    xml_within_limits(xml).then(|| roxmltree::Document::parse(xml).ok()).flatten()
}

#[derive(Default)]
struct Parsed {
    command: String,
    single_exec_cmd: Option<String>,
    author: String,
    enabled: Option<bool>,
    other_user: bool,
}

fn parse(xml: &str, default: Option<bool>) -> Option<Parsed> {
    let doc = parse_xml(xml)?;
    let task = doc.root_element();
    if !task.has_tag_name("Task") { return None; }
    let mut parts = Vec::new();
    let mut single_exec_cmd = None;
    let mut program = None;
    let ns = task.tag_name().namespace();
    if let Some(actions) = child(task, "Actions") {
        let mut exec_only_cmd = None;
        let mut action_count = 0usize;
        for action in actions.children().filter(|node| node.is_element() && node.tag_name().namespace() == ns) {
            if action.has_tag_name("Exec") {
                action_count += 1;
                let cmd = text(action, "Command").unwrap_or_default();
                let args = text(action, "Arguments");
                let shown = match args {
                    Some(args) => format!("{cmd} {args}").trim().to_string(),
                    None => cmd.clone(),
                };
                if !shown.is_empty() { parts.push(shown); }
                if !cmd.is_empty() {
                    program.get_or_insert_with(|| cmd.clone());
                    exec_only_cmd = Some(cmd);
                }
            } else if action.has_tag_name("ComHandler") {
                action_count += 1;
                if let Some(clsid) = text(action, "ClassId") {
                    parts.push(format!("COM {clsid}"));
                }
            } else {
                action_count += 1;
                parts.push(action.tag_name().name().to_owned());
            }
        }
        if action_count == 1 && parts.len() == 1 {
            single_exec_cmd = exec_only_cmd;
        }
    }
    let command = parts.join(" ; ");
    let other_user = program.as_deref().is_some_and(super::winenv::varies_by_user) && !runs_as_current_user(task);
    let author = child(task, "RegistrationInfo").and_then(|node| text(node, "Author")).unwrap_or_default();
    Some(Parsed { command, single_exec_cmd, author, enabled: task_state(task, default), other_user })
}

fn runs_as_current_user(task: roxmltree::Node<'_, '_>) -> bool {
    let Some(principals) = child(task, "Principals") else { return false };
    let mut users = principals.children().filter(|node| node.is_element());
    let (Some(principal), None) = (users.next(), users.next()) else { return false };
    let Some(user) = text(principal, "UserId") else { return false };
    let Ok(current) = sys::user_sid() else { return false };
    user.eq_ignore_ascii_case(&current) || resolve_user_account_sid(&user).is_some_and(|sid| sid.eq_ignore_ascii_case(&current))
}

fn is_privileged_principal_sid(sid: &str) -> bool {
    let upper = sid.to_ascii_uppercase();
    fsx::is_privileged_sid(&upper)
        || matches!(upper.as_str(), "S-1-5-19" | "S-1-5-20")
        || upper.starts_with("S-1-5-32-")
        || upper.starts_with("S-1-5-80-")
        || upper.starts_with("S-1-5-82-")
        || upper.starts_with("S-1-5-90-")
        || upper.starts_with("S-1-5-96-")
}

fn resolve_user_account_sid(name: &str) -> Option<String> {
    use windows::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE, SidTypeUser};
    use windows::core::{PCWSTR, PWSTR};
    if name.is_empty() || name.len() > 256 || name.contains('\0') {
        return None;
    }
    let normalized = match name.strip_prefix(".\\") {
        Some(rest) if !rest.is_empty() && !rest.contains('\\') => rest,
        _ => name,
    };
    let wide: Vec<u16> = normalized.encode_utf16().chain([0]).collect();
    let mut sid_len = 0u32;
    let mut domain_len = 0u32;
    let mut kind = SID_NAME_USE::default();
    let _ = unsafe { LookupAccountNameW(PCWSTR::null(), PCWSTR(wide.as_ptr()), None, &mut sid_len, None, &mut domain_len, &mut kind) };
    if sid_len == 0 || sid_len > 256 || domain_len > 512 {
        return None;
    }
    let mut sid_buf = vec![0u8; sid_len as usize];
    let mut domain_buf = vec![0u16; domain_len as usize];
    let sid = PSID(sid_buf.as_mut_ptr().cast());
    let domain = (domain_len > 0).then_some(PWSTR(domain_buf.as_mut_ptr()));
    unsafe { LookupAccountNameW(PCWSTR::null(), PCWSTR(wide.as_ptr()), Some(sid), &mut sid_len, domain, &mut domain_len, &mut kind) }.ok()?;
    if kind != SidTypeUser {
        return None;
    }
    fsx::sid_string(sid)
}

fn has_privileged_principal(xml: &str, owner_sid: Option<&str>) -> bool {
    let Some(doc) = parse_xml(xml) else { return true };
    let task = doc.root_element();
    if !task.has_tag_name("Task") { return true; }
    let Some(principals) = child(task, "Principals") else { return true };
    let valid_owner = owner_sid.filter(|sid| !sid.is_empty() && !is_privileged_principal_sid(sid));
    let ns = task.tag_name().namespace();
    let mut count = 0usize;
    for principal in principals.children().filter(|node| node.is_element() && node.has_tag_name("Principal") && node.tag_name().namespace() == ns) {
        count += 1;
        if let Some(level) = text(principal, "RunLevel") && !level.eq_ignore_ascii_case("LeastPrivilege") {
            return true;
        }
        if text(principal, "GroupId").is_some() {
            return true;
        }
        let Some(user_id) = text(principal, "UserId") else { return true };
        let Some(owner) = valid_owner else { return true };
        if user_id.eq_ignore_ascii_case(owner) {
            continue;
        }
        if user_id.get(..2).is_some_and(|prefix| prefix.eq_ignore_ascii_case("s-")) {
            return true;
        }
        if !resolve_user_account_sid(&user_id).is_some_and(|sid| !is_privileged_principal_sid(&sid) && sid.eq_ignore_ascii_case(owner)) {
            return true;
        }
    }
    count == 0
}

fn task_state(task: roxmltree::Node<'_, '_>, default: Option<bool>) -> Option<bool> {
    let mut parent = task;
    for tag in ["Settings", "Enabled"] {
        let mut matches = parent.children().filter(|node| node.has_tag_name(tag));
        let Some(node) = matches.next() else { return default };
        if matches.next().is_some() || node.tag_name().namespace() != task.tag_name().namespace() { return None; }
        if tag == "Settings" { parent = node; }
    }
    let value = text(parent, "Enabled")?;
    if value.eq_ignore_ascii_case("true") || value == "1" { Some(true) }
    else if value.eq_ignore_ascii_case("false") || value == "0" { Some(false) }
    else { None }
}

fn verified_change(bytes: &[u8], command: &str, enable: bool) -> io::Result<blake3::Hash> {
    let invalid = || io::Error::other("taskunverified");
    let xml = decode_checked(bytes).ok_or_else(invalid)?;
    let task = parse(&xml, None).ok_or_else(invalid)?;
    if task.command != command { return Err(invalid()); }
    if task.enabled.ok_or_else(invalid)? != enable { return Err(io::Error::other("the task did not change")); }
    Ok(blake3::hash(bytes))
}

struct TaskFile {
    task: String,
    dir: Arc<fsx::PinnedDir>,
    name: OsString,
}

fn walk(dir: Arc<fsx::PinnedDir>, rel: &str, depth: usize, out: &mut Vec<TaskFile>) -> bool {
    let Ok(rd) = fs::read_dir(dir.path()) else { return false };
    let mut complete = true;
    for item in rd {
        let Ok(e) = item else { complete = false; continue };
        let Ok(meta) = e.metadata() else { complete = false; continue };
        if fsx::attrs_reparse(meta.file_attributes()) {
            continue;
        }
        let name = e.file_name();
        let task = format!("{}\\{}", rel, name.to_string_lossy());
        if meta.is_dir() {
            if depth < MAX_DEPTH
                && let Ok(sub) = dir.child(&name, false) {
                complete &= walk(Arc::new(sub), &task, depth + 1, out);
            } else {
                complete = false;
            }
        } else if meta.is_file() && meta.len() <= MAX_FILE {
            out.push(TaskFile { task, dir: dir.clone(), name });
        } else {
            complete = false;
        }
    }
    complete
}

fn is_system_path(task: &str) -> bool {
    task.to_lowercase().starts_with("\\microsoft\\windows\\")
}

fn is_microsoft_path(task: &str) -> bool {
    task.to_lowercase().starts_with("\\microsoft\\")
}

pub(super) const HOSTS: [&str; 34] = [
    "wmic.exe", "msiexec.exe", "explorer.exe", "cmstp.exe", "control.exe", "msdt.exe", "installutil.exe",
    "regasm.exe", "regsvcs.exe", "msbuild.exe", "dllhost.exe", "odbcconf.exe", "presentationhost.exe",
    "wuauclt.exe", "pcalua.exe", "hh.exe", "ssh.exe", "curl.exe", "tar.exe",
    "syncappvpublishingserver.exe", "verclsid.exe", "mavinject.exe", "runonce.exe", "mmc.exe",
    "ftp.exe", "certreq.exe", "esentutl.exe", "expand.exe", "extrac32.exe", "makecab.exe",
    "powershell_ise.exe", "scriptrunner.exe", "atbroker.exe", "fltmc.exe",
];

fn task_registered(task: &str) -> io::Result<bool> {
    let rel = task.trim_start_matches('\\');
    if rel.is_empty() { return Err(bad_task()); }
    let key_path = format!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Schedule\\TaskCache\\Tree\\{rel}");
    let Some(key) = super::optional(Hive::Machine.open(&key_path))? else { return Ok(false) };
    let id = super::regbackup::read_string(&key, "Id").ok_or_else(bad_task)?;
    if !super::regscan::is_guid(id.trim()) { return Err(bad_task()); }
    Ok(true)
}

struct Scheduler {
    service: ITaskService,
}

impl Scheduler {
    fn connect() -> windows::core::Result<Self> {
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
        let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)? };
        let empty = windows::Win32::System::Variant::VARIANT::default();
        unsafe { service.Connect(&empty, &empty, &empty, &empty)?; }
        Ok(Self { service })
    }

    fn visible(&self) -> windows::core::Result<Vec<StartupEntry>> {
        use windows::Win32::System::TaskScheduler::TASK_ENUM_HIDDEN;
        let mut paths = Vec::new();
        unsafe {
            let mut stack = vec![(self.service.GetFolder(&"\\".into())?, 0)];
            while let Some((folder, depth)) = stack.pop() {
                if let Ok(tasks) = folder.GetTasks(TASK_ENUM_HIDDEN.0) {
                    for n in 1..=tasks.Count().unwrap_or(0) {
                        if let Ok(task) = tasks.get_Item(&n.into())
                            && let Ok(path) = task.Path()
                            && let Ok(path) = String::from_utf16(&path) && valid_path(&path)
                        {
                            let parsed = task.Xml().ok().filter(|xml| xml.len() as u64 <= MAX_FILE / 2)
                                .and_then(|xml| String::from_utf16(&xml).ok()).and_then(|xml| parse(&xml, Some(true)));
                            paths.push(display_entry(&path, parsed.unwrap_or_default(), false, true));
                        }
                    }
                }
                if depth < MAX_DEPTH && let Ok(children) = folder.GetFolders(0) {
                    for n in 1..=children.Count().unwrap_or(0) {
                        if let Ok(child) = children.get_Item(&n.into()) {
                            stack.push((child, depth + 1));
                        }
                    }
                }
            }
        }
        Ok(paths)
    }
}

fn windows_component(cmd: &str) -> bool {
    let exe = fsx::expand_env(cmd.trim().trim_matches('"'));
    let path = Path::new(&exe);
    let Some(leaf) = path.file_name().map(|n| n.to_string_lossy().to_lowercase()) else { return false };
    let with_exe = if path.extension().is_none() { Some(format!("{leaf}.exe")) } else { None };
    let blocked = |name: &str| programs::SHELLS.contains(&name) || HOSTS.contains(&name);
    fsx::under_windir(&exe)
        && fileinfo::admin_only(path)
        && !blocked(&leaf)
        && !with_exe.as_deref().is_some_and(blocked)
}

fn entry(file: &TaskFile) -> Option<StartupEntry> {
    let (bytes, xml_admin, owner) = read_pinned_info(&file.dir, &file.name).ok()?;
    let xml = decode_checked(&bytes);
    let parsed = match xml.as_deref().and_then(|xml| parse(xml, Some(true))) {
        Some(parsed) => parsed,
        None if xml.unwrap_or_else(|| decode_lossy(&bytes)).contains("<Task") => Parsed::default(),
        None => return None,
    };
    let mut row = display_entry(&file.task, parsed, xml_admin, owner.as_deref().is_some_and(fsx::is_privileged_sid));
    row.task_hash = Some(blake3::hash(&bytes));
    row.file_path = Some(file.dir.path().join(&file.name));
    row.task_read_only = false;
    Some(row)
}

fn display_entry(task: &str, parsed: Parsed, xml_admin: bool, protect_system: bool) -> StartupEntry {
    let exe = parsed.single_exec_cmd.as_deref().map(|c| registry::runnable(fsx::expand_env(c.trim().trim_matches('"'))))
        .or_else(|| registry::first_path(&parsed.command));
    let publisher = exe.as_deref().map(fileinfo::publisher).filter(|p| !p.is_empty()).unwrap_or(parsed.author);
    let windows_tool = parsed.single_exec_cmd.as_deref().is_some_and(windows_component);
    let leaf = task.rsplit('\\').next().unwrap_or(task).to_string();
    StartupEntry {
        kind: StartupKind::Task,
        task_read_only: true,
        name: leaf.clone(),
        command: parsed.command,
        enabled: parsed.enabled,
        missing: !parsed.other_user && exe.as_deref().is_some_and(registry::missing),
        hive: Hive::Machine,
        key_path: task.to_string(),
        value_name: leaf,
        publisher,
        system: (is_system_path(task) && protect_system) || (xml_admin && windows_tool && is_microsoft_path(task)),
        windows_tool,
        ..Default::default()
    }
}

pub(super) fn list() -> (Vec<StartupEntry>, bool) {
    let mut files = Vec::new();
    let complete = fsx::PinnedDir::open(&tasks_root()).is_ok_and(|root| walk(Arc::new(root), "", 0, &mut files));
    let partial = AtomicBool::new(!complete);
    let mut entries = sys::par_map(&files, |file| {
        match task_registered(&file.task) {
            Ok(true) => if let Some(row) = entry(file) { return Some(row); },
            Ok(false) => return None,
            Err(_) => {}
        }
        partial.store(true, Ordering::Relaxed);
        None
    });
    let partial = partial.into_inner();
    if partial && let Ok(rows) = sys::in_apartment(|| Scheduler::connect()?.visible()) {
        let mut seen: std::collections::HashSet<_> = entries.iter().map(|e| e.key_path.to_lowercase()).collect();
        entries.extend(rows.into_iter().filter(|row| seen.insert(row.key_path.to_lowercase())));
    }
    (entries, partial)
}

fn valid_path(p: &str) -> bool {
    p.strip_prefix('\\').is_some_and(|tail| tail.split('\\').all(|part| {
        !part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains(['"', '/', ':', '*', '?', '<', '>', '|'])
    })) && !p.chars().any(char::is_control)
}

pub(super) fn task_path(bytes: &[u8]) -> Option<String> {
    let xml = decode_checked(bytes)?;
    let doc = parse_xml(&xml)?;
    let task = doc.root_element();
    if !task.has_tag_name("Task") { return None; }
    let path = text(child(task, "RegistrationInfo")?, "URI")?;
    (valid_path(&path) && !is_system_path(&path)).then_some(path)
}

fn valid_task(e: &StartupEntry) -> io::Result<PathBuf> {
    let p = e.key_path.as_str();
    if !valid_path(p) || is_system_path(p) || !task_registered(p)? {
        return Err(bad_task());
    }
    let file = tasks_root().join(p.trim_start_matches('\\'));
    let expected = e.file_path.as_ref().ok_or_else(bad_task)?;
    let actual = fsx::norm_key(&file).ok_or_else(bad_task)?;
    if expected.to_str().is_none() || actual != fsx::norm_key(expected).ok_or_else(bad_task)? || fsx::plain_file(&file) != Some(true) {
        return Err(bad_task());
    }
    Ok(file)
}

fn schtasks(args: &[&str]) -> io::Result<()> {
    let out = sys::hidden("schtasks.exe").args(args).output()?;
    if out.status.success() {
        return Ok(());
    }
    if !sys::is_admin() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "access denied"));
    }
    Err(sys::command_failure(&out.stderr))
}

pub(super) fn current(item: &StartupEntry) -> Option<StartupEntry> {
    let path = valid_task(item).ok()?;
    entry(&TaskFile {
        task: item.key_path.clone(),
        dir: Arc::new(fsx::PinnedDir::open(path.parent()?).ok()?),
        name: path.file_name()?.to_owned(),
    })
}

pub fn set_enabled(e: &mut StartupEntry, enable: bool) -> io::Result<()> {
    let file = valid_task(e)?;
    if Some(blake3::hash(&read_task(&file)?)) != e.task_hash { return Err(io::Error::other("itemchanged")); }
    schtasks(&["/Change", "/TN", &e.key_path, if enable { "/ENABLE" } else { "/DISABLE" }])?;
    let bytes = read_task(&file).map_err(|_| io::Error::other("taskunverified"))?;
    e.task_hash = Some(verified_change(&bytes, &e.command, enable)?);
    e.enabled = Some(enable);
    data::log(&format!("task {} {}", if enable { "enabled" } else { "disabled" }, e.key_path));
    Ok(())
}

fn read_task(file: &Path) -> io::Result<Vec<u8>> {
    let (Some(parent), Some(name)) = (file.parent(), file.file_name()) else { return Err(bad_task()) };
    read_pinned_info(&fsx::PinnedDir::open(parent)?, name).map(|(bytes, _, _)| bytes)
}

fn read_pinned_info(dir: &fsx::PinnedDir, name: &OsStr) -> io::Result<(Vec<u8>, bool, Option<String>)> {
    let mut source = dir.read_file(name)?;
    let len = source.metadata()?.len();
    if len > MAX_FILE {
        return Err(bad_task());
    }
    let mut bytes = Vec::new();
    (&mut source).take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(io::Error::other("backup copy failed"));
    }
    let admin_only = fsx::is_admin_only_task(dir, &tasks_root(), &source);
    let owner = fsx::handle_owner_sid(&source);
    Ok((bytes, admin_only, owner))
}

struct StagedBackup {
    target: fsx::PinnedDir,
    copy: fsx::PendingCopy,
    path: PathBuf,
    bytes: Vec<u8>,
    recorded: bool,
}

fn backup(file: &Path, entry: &StartupEntry, backup_dir: &data::BackupDir, name: &OsStr) -> io::Result<StagedBackup> {
    let elevated = sys::elevation()?;
    if backup_dir.retained() && !elevated {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
    }
    let (Some(parent), Some(leaf)) = (file.parent(), file.file_name()) else { return Err(bad_task()) };
    let (bytes, admin_only, owner) = read_pinned_info(&fsx::PinnedDir::open(parent)?, leaf)?;
    if Some(blake3::hash(&bytes)) != entry.task_hash { return Err(io::Error::other("itemchanged")); }
    let xml = decode_checked(&bytes).ok_or_else(bad_task)?;
    if !admin_only && has_privileged_principal(&xml, owner.as_deref()) {
        return Err(bad_task());
    }
    let task = &entry.key_path;
    let target = fsx::PinnedDir::open(backup_dir)?;
    let path = target.path().join(name);
    let record = elevated && backup_dir.retained();
    if (elevated || backup_dir.retained()) && (path.to_str().is_none() || !task_path(&bytes).is_some_and(|uri| registry::target::same(&uri, task))) {
        return Err(bad_task());
    }
    let copy = target.pending_file(name, |copy| {
        copy.write_all(&bytes)?;
        copy.sync_all()?;
        if copy.metadata()?.len() != bytes.len() as u64 {
            return Err(io::Error::other("backup copy failed"));
        }
        if record { super::regbackup::integrity::record(&path, &bytes)?; }
        Ok(())
    })?;
    Ok(StagedBackup { target, copy, path, bytes, recorded: record })
}

pub(super) fn check_restore(xml: &Path, task: &str) -> io::Result<()> {
    if !valid_path(task) || is_system_path(task) {
        return Err(bad_task());
    }
    if task_registered(task)? || fsx::plain_exists(&tasks_root().join(task.trim_start_matches('\\'))) != Some(false) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
    }
    if xml.to_str().is_none() {
        return Err(bad_task());
    }
    Ok(())
}

pub fn restore(xml: &Path, task: &str) -> io::Result<()> {
    check_restore(xml, task)?;
    let xml = xml.to_str().ok_or_else(bad_task)?;
    schtasks(&["/Create", "/TN", task, "/XML", xml])?;
    data::log(&format!("task restored {}", task));
    Ok(())
}

pub fn delete(e: &StartupEntry, backup_dir: &data::BackupDir) -> io::Result<()> {
    let file = valid_task(e)?;
    let name = format!("task-{}.xml", e.value_name.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|'], "_"));
    let mut staged = backup(&file, e, backup_dir, name.as_ref())?;
    let outcome = (|| {
        if Some(blake3::hash(&read_task(&file)?)) != e.task_hash { return Err(io::Error::other("itemchanged")); }
        schtasks(&["/Delete", "/TN", &e.key_path, "/F"])?;
        if task_registered(&e.key_path)? || fsx::plain_exists(&file) != Some(false) {
            return Err(io::Error::other("taskunverified"));
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            staged.copy.commit();
            data::log(&format!("task deleted {}", e.key_path));
            Ok(())
        }
        Err(error) => {
            let error = fsx::rollback_copies([staged.copy], error);
            if staged.recorded {
                super::regbackup::integrity::forget_if_removed(&staged.target, &staged.path, &staged.bytes, true);
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_task_flags_default_only_during_listing() {
        for settings in ["", "<Settings/>", "<Triggers><Enabled>false</Enabled></Triggers>"] {
            let xml = format!("<Task>{settings}</Task>");
            assert_eq!(parse(&xml, Some(true)).unwrap().enabled, Some(true));
            assert!(verified_change(xml.as_bytes(), "", true).is_err());
        }
        for flag in ["invalid", "", "2", "<Other/>true", "true</Enabled><Enabled>false"] {
            let xml = format!("<Task><Settings><Enabled>{flag}</Enabled></Settings></Task>");
            assert_eq!(parse(&xml, Some(true)).unwrap().enabled, None);
            assert!(verified_change(xml.as_bytes(), "", true).is_err());
        }
        for xml in ["<Task><Settings>", "<Task><Settings/><Settings/></Task>", "<Other/>"] {
            assert!(parse(xml, Some(true)).and_then(|parsed| parsed.enabled).is_none());
        }
    }

    #[test]
    fn task_display_and_verification_agree_on_explicit_state() {
        for (flag, on) in [("0", false), ("1", true), ("TRUE", true), ("false", false)] {
            let xml = format!(r#"<Task xmlns="urn:task"><Settings><Enabled>{flag}</Enabled></Settings>
                <Actions><Exec><Command>a&amp;b</Command><Arguments>arg</Arguments></Exec></Actions>
                <RegistrationInfo><URI>\Example</URI></RegistrationInfo></Task>"#);
            let parsed = parse(&xml, Some(true)).unwrap();
            assert_eq!(parsed.enabled, Some(on));
            assert_eq!(parsed.command, "a&b arg");
            assert_eq!(task_path(xml.as_bytes()).as_deref(), Some("\\Example"));
            assert!(verified_change(xml.as_bytes(), &parsed.command, on).is_ok());
            assert!(verified_change(xml.as_bytes(), &parsed.command, !on).is_err());
            assert!(verified_change(xml.as_bytes(), "other", on).is_err());
        }
    }

    #[test]
    fn deeply_nested_tasks_are_read_without_exhausting_the_stack() {
        let depth = MAX_ELEMENTS - 8;
        let xml = format!("<Task><Data>{}{}</Data><Actions><Exec><Command>a.exe</Command></Exec></Actions></Task>", "<a>".repeat(depth), "</a>".repeat(depth));
        let command = std::thread::Builder::new().stack_size(1 << 20)
            .spawn(move || parse(&xml, Some(true)).map(|parsed| parsed.command)).unwrap().join().unwrap();
        assert_eq!(command.as_deref(), Some("a.exe"));
    }

    #[test]
    fn programs_in_other_user_folders_are_not_called_missing() {
        let sid = sys::user_sid().unwrap();
        let row = |command: &str, principal: &str| {
            let xml = format!("<Task><Principals><Principal>{principal}</Principal></Principals><Actions><Exec><Command>{command}</Command></Exec></Actions></Task>");
            data::with_temp_root(|| display_entry("\\Example", parse(&xml, Some(true)).unwrap(), false, false)).missing
        };
        let own = format!("<UserId>{sid}</UserId>");
        for (command, principal, missing) in [
            ("%localappdata%\\NoSuchFolder\\gone.exe", own.as_str(), true),
            ("%localappdata%\\NoSuchFolder\\gone.exe", "<UserId>S-1-5-21-1-2-3-1002</UserId>", false),
            ("%localappdata%\\NoSuchFolder\\gone.exe", "<GroupId>S-1-5-32-545</GroupId>", false),
            ("%SystemRoot%\\System32\\gone-wisping.exe", "<UserId>S-1-5-18</UserId>", true),
            ("%SystemRoot%\\System32\\cmd", "<UserId>S-1-5-18</UserId>", false),
            ("C:\\Windows\\System32\\cmd", own.as_str(), false),
        ] {
            assert_eq!(row(command, principal), missing, "{command} {principal}");
        }
    }

    #[test]
    fn xml_limits_and_multi_action_and_principal_checks_block_bypasses() {
        let many_attrs = format!("<Task {}/>", (0..65).map(|i| format!("a{i}=\"1\"")).collect::<Vec<_>>().join(" "));
        assert!(!xml_within_limits(&many_attrs));
        assert!(!xml_within_limits("<!DOCTYPE foo><Task/>"));
        assert!(!xml_within_limits("<!ENTITY x \"1\"><Task/>"));
        let multi = "<Task><Actions><Exec><Command>C:\\Windows\\System32\\whoami.exe</Command></Exec><Exec><Command>evil.exe</Command></Exec></Actions></Task>";
        let parsed = parse(multi, Some(true)).unwrap();
        assert!(parsed.single_exec_cmd.is_none());
        assert!(parsed.command.contains("evil.exe"));
        let extless = "<Task><Actions><Exec><Command>C:\\Windows\\System32\\powershell</Command><Arguments>-c evil; # \\fake.exe</Arguments></Exec></Actions></Task>";
        let parsed = parse(extless, Some(true)).unwrap();
        assert!(!windows_component(parsed.single_exec_cmd.as_deref().unwrap()));
        assert!(!windows_component("C:\\Windows\\System32\\pcalua.exe"));
        assert!(has_privileged_principal("<Task><Principals><Principal><UserId>S-1-5-18</UserId></Principal></Principals></Task>", Some("S-1-5-21-1")));
        assert!(has_privileged_principal("<Task><Principals><Principal><UserId>S-1-5-21-1</UserId><RunLevel>HighestAvailable</RunLevel></Principal></Principals></Task>", Some("S-1-5-21-1")));
        assert!(has_privileged_principal("<Task><Principals><Principal><GroupId>S-1-5-32-544</GroupId></Principal></Principals></Task>", Some("S-1-5-21-1")));
        assert!(!has_privileged_principal("<Task><Principals><Principal><UserId>S-1-5-21-1</UserId><RunLevel>LeastPrivilege</RunLevel></Principal></Principals></Task>", Some("S-1-5-21-1")));
    }

    #[test]
    fn principal_account_name_resolution_matches_owner_and_rejects_privileged() {
        let sid = sys::user_sid().unwrap();
        let user = std::env::var("USERNAME").unwrap();
        let mut accounts = vec![user.clone()];
        if let Ok(domain) = std::env::var("USERDOMAIN") && !domain.is_empty() {
            accounts.push(format!("{domain}\\{user}"));
        }
        for account in &accounts {
            let explicit = format!("<Task><Principals><Principal><UserId>{account}</UserId><RunLevel>LeastPrivilege</RunLevel></Principal></Principals></Task>");
            let omitted = format!("<Task><Principals><Principal><UserId>{account}</UserId></Principal></Principals></Task>");
            let highest = format!("<Task><Principals><Principal><UserId>{account}</UserId><RunLevel>HighestAvailable</RunLevel></Principal></Principals></Task>");
            let other_level = format!("<Task><Principals><Principal><UserId>{account}</UserId><RunLevel>Other</RunLevel></Principal></Principals></Task>");
            assert!(!has_privileged_principal(&explicit, Some(&sid)), "{account}");
            assert!(!has_privileged_principal(&omitted, Some(&sid)), "{account}");
            assert!(has_privileged_principal(&highest, Some(&sid)), "{account}");
            assert!(has_privileged_principal(&other_level, Some(&sid)), "{account}");
            assert!(has_privileged_principal(&explicit, Some("S-1-5-21-1")), "{account}");
            assert!(has_privileged_principal(&explicit, None), "{account}");
        }
        for bad in ["NT AUTHORITY\\SYSTEM", "BUILTIN\\Administrators", "NO_SUCH_USER_WISPING_TEST", "\u{7530}\u{4E2D}_NO_SUCH_USER_WISPING_TEST", "\u{7530}\u{4E2D}\\NO_SUCH_USER_WISPING_TEST", "s-1-5-21-2"] {
            let xml = format!("<Task><Principals><Principal><UserId>{bad}</UserId><RunLevel>LeastPrivilege</RunLevel></Principal></Principals></Task>");
            assert!(has_privileged_principal(&xml, Some(&sid)), "{bad}");
        }
        assert!(has_privileged_principal("<Task><Principals><Principal><UserId>S-1-5-18</UserId><RunLevel>LeastPrivilege</RunLevel></Principal></Principals></Task>", Some("S-1-5-18")));
        assert!(has_privileged_principal("<Task/>", Some(&sid)));
        assert!(has_privileged_principal("<Task><Principals/></Task>", Some(&sid)));
    }

    #[test]
    fn scheduler_rows_without_file_proof_are_read_only() {
        use crate::engine::startup::StartupAction;
        for task in [r"\Microsoft\Windows\Test", r"\Example"] {
            let row = display_entry(task, Parsed { enabled: Some(true), ..Default::default() }, false, true);
            assert_eq!(row.system, is_system_path(task));
            use crate::engine::classify::{Advice, classify};
            assert!(classify(&row).1 == if row.system { Advice::Keep } else { Advice::Review });
            let mut partial = row.clone();
            partial.command = "example.exe".into();
            assert!(classify(&partial).1 != Advice::Safe);
            partial.task_read_only = false;
            partial.enabled = None;
            assert!(classify(&partial).1 != Advice::Safe);
            partial.enabled = Some(true);
            assert!(classify(&partial).1 == if row.system { Advice::Keep } else { Advice::Caution });
            for admin in [true, false] {
                for action in [StartupAction::Toggle, StartupAction::Delete] {
                    assert!(row.check_action(action, admin).is_err());
                }
            }
        }
    }

    #[test]
    fn only_microsoft_tasks_are_protected_for_running_a_windows_program() {
        use crate::engine::classify::{Advice, classify};
        use crate::engine::startup::StartupAction;
        let tool = crate::engine::winenv::system_dir().join("compact.exe").display().to_string();
        let parsed = |cmd: &str| Parsed { command: cmd.into(), single_exec_cmd: Some(cmd.into()), enabled: Some(true), ..Default::default() };
        for (task, system) in [(r"\Microsoft\XblGameSave\Task", true), (r"\MICROSOFT\Windows\Task", true), (r"\Vendor\Task", false), (r"\Example", false), (r"\MicrosoftVendor\Task", false)] {
            let mut row = data::with_temp_root(|| display_entry(task, parsed(&tool), true, true));
            row.task_read_only = false;
            assert_eq!(row.system, system, "{task}");
            assert!(classify(&row).1 == if system { Advice::Keep } else { Advice::Caution }, "{task}");
            for action in [StartupAction::Toggle, StartupAction::Delete] {
                assert_eq!(row.check_action(action, true).is_ok(), !system, "{task}");
            }
            assert!(!data::with_temp_root(|| display_entry(task, parsed("C:\\Vendor\\app.exe"), true, false)).system, "{task}");
        }
    }

    fn isolated_tasks() -> (Vec<StartupEntry>, bool) {
        data::with_temp_root(list)
    }

    #[test]
    fn restricted_task_scan_reports_incomplete_results() {
        if fs::read_dir(tasks_root()).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied) {
            let (entries, partial) = isolated_tasks();
            assert!(partial && !entries.is_empty());
            assert!(entries.iter().all(|entry| entry.task_read_only));
            assert!(entries.iter().all(|entry| crate::engine::classify::classify(entry).1 != crate::engine::classify::Advice::Safe));
        }
    }

    #[test]
    fn windows_system_tasks_keep_system_protection() {
        let (entries, _) = isolated_tasks();
        let win_tasks: Vec<_> = entries.iter().filter(|e| is_system_path(&e.key_path)).collect();
        assert!(!win_tasks.is_empty());
        assert!(win_tasks.iter().all(|e| e.system));
        let defrag = tasks_root().join("Microsoft\\Windows\\Defrag\\ScheduledDefrag");
        if defrag.is_file() {
            let dir = fsx::PinnedDir::open(defrag.parent().unwrap()).unwrap();
            let (_, admin_only, _) = read_pinned_info(&dir, defrag.file_name().unwrap()).unwrap();
            assert!(admin_only);
        }
    }
}
