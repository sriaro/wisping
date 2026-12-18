use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

#[derive(Default)]
struct Parsed {
    command: String,
    author: String,
    enabled: Option<bool>,
}

fn parse(xml: &str, default: Option<bool>) -> Option<Parsed> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let task = doc.root_element();
    if !task.has_tag_name("Task") { return None; }
    let actions = child(task, "Actions");
    let exec = actions.and_then(|node| child(node, "Exec"));
    let mut command = exec.and_then(|node| text(node, "Command")).unwrap_or_default();
    if let Some(args) = exec.and_then(|node| text(node, "Arguments")) {
        command = format!("{} {}", command, args).trim().to_string();
    }
    if command.is_empty() && let Some(handler) = actions.and_then(|node| child(node, "ComHandler")) {
        command = text(handler, "ClassId").map(|c| format!("COM {}", c)).unwrap_or_default();
    }
    let author = child(task, "RegistrationInfo").and_then(|node| text(node, "Author")).unwrap_or_default();
    Some(Parsed { command, author, enabled: task_state(task, default) })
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

fn walk(dir: Arc<fsx::PinnedDir>, rel: &str, depth: usize, out: &mut Vec<TaskFile>) {
    let Ok(rd) = fs::read_dir(dir.path()) else { return };
    for e in rd.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        if fsx::attrs_reparse(meta.file_attributes()) {
            continue;
        }
        let name = e.file_name();
        let task = format!("{}\\{}", rel, name.to_string_lossy());
        if meta.is_dir() {
            if depth < MAX_DEPTH
                && let Ok(sub) = dir.child(&name, false) {
                    walk(Arc::new(sub), &task, depth + 1, out);
            }
        } else if meta.is_file() && meta.len() <= MAX_FILE {
            out.push(TaskFile { task, dir: dir.clone(), name });
        }
    }
}

fn is_system_path(task: &str) -> bool {
    task.to_lowercase().starts_with("\\microsoft\\windows\\")
}

const HOSTS: [&str; 14] = [
    "wmic.exe", "msiexec.exe", "explorer.exe", "cmstp.exe", "control.exe", "msdt.exe", "installutil.exe", "regasm.exe", "regsvcs.exe", "msbuild.exe", "dllhost.exe", "odbcconf.exe", "presentationhost.exe", "wuauclt.exe",
];

fn windows_component(exe: &str) -> bool {
    let path = Path::new(exe);
    let leaf = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    fsx::under_windir(exe) && fileinfo::admin_only(path) && !programs::SHELLS.contains(&leaf.as_str()) && !HOSTS.contains(&leaf.as_str())
}

fn entry(file: &TaskFile) -> Option<StartupEntry> {
    let bytes = read_pinned(&file.dir, &file.name).ok()?;
    let xml = decode_checked(&bytes);
    let parsed = match xml.as_deref().and_then(|xml| parse(xml, Some(true))) {
        Some(parsed) => parsed,
        None if xml.unwrap_or_else(|| decode_lossy(&bytes)).contains("<Task") => Parsed::default(),
        None => return None,
    };
    let task = file.task.as_str();
    let exe = registry::first_path(&parsed.command);
    let publisher = exe.as_deref().map(fileinfo::publisher).filter(|p| !p.is_empty()).unwrap_or(parsed.author);
    let leaf = task.rsplit('\\').next().unwrap_or(task).to_string();
    Some(StartupEntry {
        kind: StartupKind::Task,
        task_hash: Some(blake3::hash(&bytes)),
        name: leaf.clone(),
        command: parsed.command,
        enabled: parsed.enabled,
        missing: exe.as_deref().is_some_and(registry::missing),
        hive: Hive::Machine,
        key_path: task.to_string(),
        value_name: leaf,
        file_path: Some(file.dir.path().join(&file.name)),
        publisher,
        system: is_system_path(task) || exe.as_deref().is_some_and(windows_component),
        ..Default::default()
    })
}

pub fn list() -> Vec<StartupEntry> {
    let Ok(root) = fsx::PinnedDir::open(&tasks_root()) else { return Vec::new() };
    let mut files = Vec::new();
    walk(Arc::new(root), "", 0, &mut files);
    sys::par_map(&files, entry)
}

fn valid_path(p: &str) -> bool {
    p.strip_prefix('\\').is_some_and(|tail| tail.split('\\').all(|part| {
        !part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains(['"', '/', ':', '*', '?', '<', '>', '|'])
    })) && !p.chars().any(char::is_control)
}

pub(super) fn task_path(bytes: &[u8]) -> Option<String> {
    let xml = decode_checked(bytes)?;
    let doc = roxmltree::Document::parse(&xml).ok()?;
    let task = doc.root_element();
    if !task.has_tag_name("Task") { return None; }
    let path = text(child(task, "RegistrationInfo")?, "URI")?;
    (valid_path(&path) && !is_system_path(&path)).then_some(path)
}

fn valid_task(e: &StartupEntry) -> io::Result<PathBuf> {
    let p = e.key_path.as_str();
    if !valid_path(p) || is_system_path(p) {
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
    read_pinned(&fsx::PinnedDir::open(parent)?, name)
}

fn read_pinned(dir: &fsx::PinnedDir, name: &OsStr) -> io::Result<Vec<u8>> {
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
    Ok(bytes)
}

fn backup(file: &Path, entry: &StartupEntry, backup_dir: &data::BackupDir, name: &OsStr) -> io::Result<(fsx::PinnedDir, fsx::PendingCopy)> {
    let elevated = sys::elevation()?;
    if backup_dir.retained() && !elevated {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
    }
    let bytes = read_task(file)?;
    if Some(blake3::hash(&bytes)) != entry.task_hash { return Err(io::Error::other("itemchanged")); }
    let task = &entry.key_path;
    let target = fsx::PinnedDir::open(backup_dir)?;
    let path = target.path().join(name);
    if backup_dir.retained() && (path.to_str().is_none() || !task_path(&bytes).is_some_and(|uri| registry::target::same(&uri, task))) {
        return Err(bad_task());
    }
    let mut copy = target.pending_file(name, |copy| {
        copy.write_all(&bytes)?;
        copy.sync_all()?;
        if copy.metadata()?.len() != bytes.len() as u64 {
            return Err(io::Error::other("backup copy failed"));
        }
        if elevated { super::regbackup::integrity::record(&path, &bytes)?; }
        Ok(())
    })?;
    copy.commit();
    Ok((target, copy))
}

pub(super) fn check_restore(xml: &Path, task: &str) -> io::Result<()> {
    if !valid_path(task) || is_system_path(task) {
        return Err(bad_task());
    }
    if fsx::plain_exists(&tasks_root().join(task.trim_start_matches('\\'))) != Some(false) {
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
    let _held = backup(&file, e, backup_dir, name.as_ref())?;
    if Some(blake3::hash(&read_task(&file)?)) != e.task_hash { return Err(io::Error::other("itemchanged")); }
    schtasks(&["/Delete", "/TN", &e.key_path, "/F"])?;
    if fsx::plain_exists(&file) != Some(false) { return Err(io::Error::other("taskunverified")); }
    data::log(&format!("task deleted {}", e.key_path));
    Ok(())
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
}
