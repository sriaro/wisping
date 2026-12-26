use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::num::NonZeroU128;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::ERROR_HANDLE_EOF;
use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileNameW, FindNextFileNameW};
use windows::core::{PCWSTR, PWSTR};

use super::super::{fsx, lock::LockExt};
use super::{DirFiles, Kind, ListedFile, Listing, Progress, ScanBuffer, Snapshot, blank, large_file_info, list_dir, visit_dirs};

const DRIVE_FIXED: u32 = 3;
const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_SHARE_ALL: u32 = 7;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const WATCH_FILTER: u32 = 0x1F;
const ERROR_IO_PENDING: i32 = 997;
const NOTIFY_BYTES: usize = 2 * 1024 * 1024;
const LARGE_FILES: usize = 4;
const SMALL_FILES: u64 = 80;
const SEARCH_EFFORT: usize = 4;
const LEAST_NAMES: usize = 2;
const ANY_READER: u32 = i32::MAX as u32;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const EXTERNAL_BUSES: [i32; 4] = [4, 7, 12, 13];
const SEP: u16 = b'\\' as u16;
const VERBATIM: [u16; 4] = [SEP, SEP, b'?' as u16, SEP];

#[repr(C)]
#[derive(Default)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: isize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateIoCompletionPort(file: isize, port: isize, key: usize, threads: u32) -> isize;
    fn GetQueuedCompletionStatus(port: isize, bytes: *mut u32, key: *mut usize, ov: *mut *mut Overlapped, ms: u32) -> i32;
    fn CancelIoEx(h: isize, ov: *const Overlapped) -> i32;
    fn ReadDirectoryChangesW(h: isize, buf: *mut u8, len: u32, subtree: i32, filter: u32, ret: *mut u32, ov: *mut Overlapped, comp: *const core::ffi::c_void) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn DeviceIoControl(h: isize, code: u32, input: *const core::ffi::c_void, input_len: u32, output: *mut core::ffi::c_void, output_len: u32, returned: *mut u32, ov: *mut Overlapped) -> i32;
}

fn fold_utf16(raw: &[u16]) -> Vec<u16> {
    let Some(start) = raw.iter().position(|&c| c != SEP) else { return Vec::new(); };
    let end = raw.iter().rposition(|&c| c != SEP).unwrap_or(start) + 1;
    let slice = &raw[start..end];
    let mut out = Vec::with_capacity(slice.len());
    for res in char::decode_utf16(slice.iter().copied()) {
        match res {
            Ok(ch) => for lc in ch.to_lowercase() {
                let mut buf = [0u16; 2];
                out.extend_from_slice(lc.encode_utf16(&mut buf));
            },
            Err(u) => out.push(u.unpaired_surrogate()),
        }
    }
    out
}

fn fold_os(s: &OsStr) -> Vec<u16> { fold_utf16(&s.encode_wide().collect::<Vec<_>>()) }
fn norm_abs(root: &Path) -> PathBuf { std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf()) }

fn open_folder(path: &Path) -> io::Result<File> {
    File::options().access_mode(FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_ALL).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
}

fn weight(files: &DirFiles) -> usize { 1 + files.big.len() / LARGE_FILES + (files.small_files / SMALL_FILES) as usize }

type Partners = HashMap<NonZeroU128, (u64, bool)>;

fn names_of(file: &Path, most: usize) -> Option<Vec<Vec<u16>>> {
    #[cfg(test)]
    tests::before_search(file)?;
    let mut path: Vec<_> = norm_abs(file).as_os_str().encode_wide().chain([0]).collect();
    if !path.starts_with(&VERBATIM) { path.splice(..0, VERBATIM); }
    let mut name = vec![0; 1 << 15];
    let (mut names, mut length) = (Vec::new(), name.len() as u32);
    let search = unsafe { FindFirstFileNameW(PCWSTR(path.as_ptr()), 0, &mut length, PWSTR(name.as_mut_ptr())) }.ok()?;
    let complete = loop {
        names.push(fold_utf16(name[..length as usize].split(|&c| c == 0).next().unwrap()));
        if names.len() > most { break false; }
        length = name.len() as u32;
        if let Err(end) = unsafe { FindNextFileNameW(search, &mut length, PWSTR(name.as_mut_ptr())) } { break end.code() == ERROR_HANDLE_EOF.to_hresult(); }
    };
    unsafe { let _ = FindClose(search); }
    complete.then_some(names)
}

fn below<'a>(root: &[u16], path: &'a [u16]) -> Option<&'a [u16]> {
    if root.is_empty() { Some(path) } else { path.strip_prefix(root)?.strip_prefix(&[SEP]) }
}

fn cacheable(root: &Path) -> bool {
    let abs = norm_abs(root);
    if abs.file_name() != root.file_name() || !on_fixed_drive(&abs) { return false; }
    let target = open_folder(&abs).ok().and_then(|folder| fsx::final_path(&folder));
    target.is_some_and(|path| on_fixed_drive(Path::new(&OsString::from_wide(&path))))
}

fn on_fixed_drive(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    let (Prefix::Disk(d) | Prefix::VerbatimDisk(d)) = prefix.kind() else { return false };
    let fixed = unsafe { GetDriveTypeW([d as u16, b':' as u16, b'\\' as u16, 0].as_ptr()) == DRIVE_FIXED };
    fixed && !external_bus(d)
}

fn external_bus(letter: u8) -> bool {
    let device = format!("\\\\.\\{}:", letter as char);
    let Ok(volume) = std::fs::OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_ALL).open(&device) else { return false };
    let query = [0u32; 3];
    let mut output = [0u32; 256];
    let mut returned = 0u32;
    let ok = unsafe { DeviceIoControl(volume.as_raw_handle() as isize, IOCTL_STORAGE_QUERY_PROPERTY, query.as_ptr().cast(), std::mem::size_of_val(&query) as u32,
        output.as_mut_ptr().cast(), std::mem::size_of_val(&output) as u32, &mut returned, std::ptr::null_mut()) };
    ok != 0 && returned >= 32 && EXTERNAL_BUSES.contains(&(output[7] as i32))
}

fn short_name(name: &[u16]) -> bool {
    let (base, extension) = match name.iter().rposition(|&c| c == b'.' as u16) {
        Some(dot) => (&name[..dot], &name[dot + 1..]),
        None => (name, &[][..]),
    };
    let Some(tilde) = base.iter().rposition(|&c| c == b'~' as u16) else { return false };
    let digits = &base[tilde + 1..];
    tilde > 0 && base.len() <= 8 && extension.len() <= 3 && !base.contains(&(b'.' as u16)) && !digits.is_empty() && digits.iter().all(|&c| (b'0' as u16..=b'9' as u16).contains(&c))
}

fn notification(bytes: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let (header, body) = bytes.split_first_chunk::<12>()?;
    let next = u32::from_le_bytes(header[..4].try_into().ok()?) as usize;
    let length = u32::from_le_bytes(header[8..].try_into().ok()?) as usize;
    if length == 0 || !length.is_multiple_of(2) { return None; }
    let name = body.get(..length)?;
    if next == 0 { return Some((name, None)); }
    if !next.is_multiple_of(4) || next < header.len() + length { return None; }
    let rest = bytes.get(next..)?;
    (rest.len() >= header.len()).then_some((name, Some(rest)))
}

#[derive(PartialEq, Eq, Hash)]
struct Change {
    path: Vec<u16>,
    structural: bool,
}

fn record(changes: &mut HashSet<Change>, mut bytes: &[u8]) -> bool {
    loop {
        let Some((name, rest)) = notification(bytes) else { return false };
        let units: Vec<_> = name.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
        let action = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let structural = action != windows::Win32::Storage::FileSystem::FILE_ACTION_MODIFIED.0;
        changes.insert(Change { path: fold_utf16(&units), structural });
        let Some(next) = rest else { return true };
        bytes = next;
    }
}

struct Watcher {
    directory: File,
    port: OwnedHandle,
    read: Box<Overlapped>,
    buffer: Vec<u32>,
    listening: bool,
    changes: HashSet<Change>,
    root_id: fsx::FileIdentity,
}

impl Watcher {
    fn start(root: &Path, bytes: usize) -> io::Result<Self> {
        let directory = File::options().access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED).open(root)?;
        let root_id = fsx::file_identity(&directory)?;
        let port = unsafe { CreateIoCompletionPort(directory.as_raw_handle() as isize, 0, 0, ANY_READER) };
        if port == 0 { return Err(io::Error::last_os_error()); }
        let port = unsafe { OwnedHandle::from_raw_handle(port as _) };
        let mut watcher = Self { directory, port, read: Box::default(), buffer: vec![0; bytes / size_of::<u32>()],
            listening: false, changes: HashSet::new(), root_id };
        watcher.listen()?;
        Ok(watcher)
    }

    fn listen(&mut self) -> io::Result<()> {
        *self.read = Overlapped::default();
        let started = unsafe { ReadDirectoryChangesW(self.directory.as_raw_handle() as isize, self.buffer.as_mut_ptr().cast(),
            size_of_val(self.buffer.as_slice()) as u32, 1, WATCH_FILTER, core::ptr::null_mut(), &mut *self.read, core::ptr::null()) };
        if started == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING) { return Err(error); }
        }
        self.listening = true;
        Ok(())
    }

    fn finished(&self, wait: u32) -> Option<(bool, u32)> {
        let (mut bytes, mut key, mut read) = (0, 0, core::ptr::null_mut());
        let ok = unsafe { GetQueuedCompletionStatus(self.port.as_raw_handle() as isize, &mut bytes, &mut key, &mut read, wait) };
        (!read.is_null()).then_some((ok != 0, bytes))
    }

    fn collect(&mut self) -> bool {
        while self.listening {
            let Some((ok, bytes)) = self.finished(0) else { return true };
            self.listening = false;
            let records = unsafe { core::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), bytes as usize) };
            if !ok || !record(&mut self.changes, records) || self.listen().is_err() { break; }
        }
        self.changes = HashSet::new();
        false
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        if !self.listening { return; }
        unsafe { CancelIoEx(self.directory.as_raw_handle() as isize, &*self.read); }
        self.finished(u32::MAX);
    }
}

struct DirRec {
    name: Box<OsStr>,
    files: DirFiles,
    subdirs: Box<[u32]>,
    parent: u32,
    alive: bool,
}

const _: () = assert!(size_of::<DirRec>() <= 88);

impl DirRec {
    fn empty(name: OsString, parent: u32) -> Self {
        Self { name: name.into_boxed_os_str(), files: DirFiles::default(), subdirs: Box::default(), parent, alive: true }
    }

    fn fill(&mut self, files: DirFiles, subdirs: impl IntoIterator<Item = u32>) {
        self.files = files;
        self.subdirs = subdirs.into_iter().collect();
    }
}

fn add(slots: &mut Vec<DirRec>, record: DirRec) -> u32 {
    if slots.len() == slots.capacity() { slots.reserve_exact((slots.len() / 16).max(1024)); }
    slots.push(record);
    slots.len() as u32 - 1
}

#[derive(Default)]
struct Lookup(HashMap<u32, HashMap<Vec<u16>, u32>>);

impl Lookup {
    fn child(&mut self, slots: &[DirRec], parent: u32, name: &[u16]) -> Option<Option<u32>> {
        let children = match self.0.entry(parent) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let alive = || slots[parent as usize].subdirs.iter().filter(|&&id| slots[id as usize].alive);
                let children: HashMap<_, _> = alive().map(|&id| (fold_os(&slots[id as usize].name), id)).collect();
                if children.len() != alive().count() { return None; }
                new.insert(children)
            }
        };
        Some(children.get(name).copied())
    }
}

struct SlabCache {
    root: PathBuf,
    slots: Vec<DirRec>,
    dead: usize,
    watcher: Watcher,
    last_snap: Option<(usize, Snapshot)>,
    force_full: bool,
    budget: usize,
}

impl SlabCache {
    fn cold_build(watcher: Watcher, root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<(Self, Snapshot)>> {
        let state = Mutex::new(vec![DirRec::empty(root.as_os_str().to_owned(), 0)]);
        visit_dirs(root, (), progress, |(id, path, ()), listing, next| {
            next.extend(listing.dirs.iter().map(|name| (0, path.join(name), ())));
            let children: Vec<_> = listing.dirs.into_iter().map(|name| DirRec::empty(name, id)).collect();
            let mut slots = state.locked();
            let first = slots.len() as u32;
            slots.extend(children);
            let last = slots.len() as u32;
            slots[id as usize].fill(listing.files, first..last);
            drop(slots);
            for (task, child) in next.iter_mut().zip(first..last) { task.0 = child; }
        })?;
        if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
        let mut slots = state.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.shrink_to_fit();
        let mut cache = Self { root: root.to_path_buf(), slots, dead: 0, watcher, last_snap: None, force_full: false, budget: 0 };
        let Some(snap) = cache.build_snapshot(progress, limit, false) else { return Ok(None) };
        cache.last_snap = Some((limit, snap.clone()));
        Ok(Some((cache, snap)))
    }

    fn slot_abs_path(&self, mut sid: u32) -> PathBuf {
        let mut parts = Vec::new();
        while sid != 0 {
            let s = &self.slots[sid as usize];
            parts.push(&*s.name);
            sid = s.parent;
        }
        let mut p = self.root.clone();
        for part in parts.iter().rev() { p.push(part); }
        p
    }

    fn depth(&self, mut sid: u32) -> usize {
        let mut depth = 0;
        while sid != 0 {
            sid = self.slots[sid as usize].parent;
            depth += 1;
        }
        depth
    }

    fn alive(&self) -> usize { self.slots.len() - self.dead }

    fn too_much(&mut self, effort: usize) -> bool {
        self.budget = self.budget.saturating_sub(effort);
        self.force_full |= self.budget == 0;
        self.force_full
    }

    fn build_snapshot(&self, progress: &Progress, limit: usize, sync_progress: bool) -> Option<Snapshot> {
        let mut buffer = ScanBuffer::new(&self.root, self.alive().saturating_mul(2).max(16));
        let count_prog = Progress::default();
        let acct_prog = if sync_progress { &count_prog } else { progress };
        let mut queue = VecDeque::from([(0u32, 0u32)]);
        while let Some((sid, nidx)) = queue.pop_front() {
            if progress.cancel.load(Ordering::Relaxed) { return None; }
            let rec = &self.slots[sid as usize];
            if rec.files.incomplete { progress.incomplete.store(true, Ordering::Relaxed); }
            let Some(first) = buffer.reserve_children(rec.subdirs.len(), &rec.files, progress) else { continue };
            for &cid in &rec.subdirs {
                let sub = &self.slots[cid as usize];
                if !sub.alive { continue; }
                let Some((off, n)) = buffer.names.push_os(&sub.name) else { progress.incomplete.store(true, Ordering::Relaxed); break; };
                let cidx = buffer.nodes.len() as u32;
                buffer.nodes.push(blank(off, n, nidx, Kind::Dir));
                queue.push_back((cid, cidx));
            }
            buffer.append_files(nidx, first, &rec.files, progress, acct_prog);
        }
        let tree = Arc::new(buffer.into_tree(&self.root, progress)?);
        if sync_progress {
            progress.files.store(u64::from(tree.nodes[0].files), Ordering::Relaxed);
            progress.bytes.store(tree.nodes[0].size, Ordering::Relaxed);
        }
        let largest = tree.largest_files(limit, &progress.cancel);
        (!progress.cancel.load(Ordering::Relaxed)).then_some(Snapshot { tree, largest })
    }

    fn place(&self, lookup: &mut Lookup, path: &[u16]) -> Option<(u32, Option<u32>)> {
        let mut folder = 0;
        let mut parts = path.split(|&c| c == SEP).peekable();
        while let Some(name) = parts.next() {
            let last = parts.peek().is_none();
            match lookup.child(&self.slots, folder, name)? {
                Some(id) if last => return Some((folder, Some(id))),
                Some(id) => folder = id,
                None if !last && short_name(name) => return None,
                None => break,
            }
        }
        Some((folder, None))
    }

    fn measure_again(&mut self, sid: u32, progress: &Progress) -> bool {
        self.slots[sid as usize].files = match list_dir(&self.slot_abs_path(sid), progress, false) {
            Ok(Some(listed)) => listed.files,
            Ok(None) => return false,
            Err(_) => DirFiles::unreadable(),
        };
        true
    }

    fn unchanged(&self, sid: u32, listed: &Listing, replaced: &HashSet<u32>) -> bool {
        let slot = &self.slots[sid as usize];
        slot.files == listed.files && slot.subdirs.len() == listed.dirs.len()
            && slot.subdirs.iter().zip(&listed.dirs).all(|(&id, name)| {
                let sub = &self.slots[id as usize];
                sub.alive && !replaced.contains(&id) && *sub.name == **name
            })
    }

    fn warm_scan(&mut self, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
        if self.force_full { return Ok(None); }
        let current = open_folder(&self.root)?;
        if fsx::file_identity(&current)? != self.watcher.root_id || self.dead > self.alive() {
            self.force_full = true;
            return Ok(None);
        }
        if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
        if !self.watcher.collect() {
            self.force_full = true;
            return Ok(None);
        }
        if let Some((_, snap)) = &self.last_snap {
            for &index in &snap.largest {
                let (file, size) = (snap.tree.path_of(index), snap.tree.nodes[index as usize].size);
                if large_file_info(&file, size, 0).0 != size && let Ok(path) = file.strip_prefix(&self.root) {
                    self.watcher.changes.insert(Change { path: fold_os(path.as_os_str()), structural: false });
                }
            }
        }
        let mut visited = HashSet::new();
        let mut replaced = HashSet::new();
        let mut reported = HashSet::new();
        let mut lookup = Lookup::default();
        for Change { path, structural } in core::mem::take(&mut self.watcher.changes) {
            let Some((folder, itself)) = self.place(&mut lookup, &path) else {
                self.force_full = true;
                return Ok(None);
            };
            visited.insert(folder);
            if let Some(id) = itself { if structural { replaced.insert(id); } else { visited.insert(id); } }
            if structural || itself.is_none() {
                let name = path.rsplit(|&c| c == SEP).next().unwrap_or_default();
                reported.insert((folder, if short_name(name) { Vec::new() } else { name.to_vec() }));
            }
        }
        let mut whole = 0;
        for (id, slot) in (0..).zip(&self.slots).filter(|(_, slot)| slot.alive) {
            whole += weight(&slot.files);
            if slot.files.unsettled { visited.insert(id); }
        }
        self.budget = whole.div_ceil(4).max(128);
        if self.too_much(visited.difference(&replaced).map(|&id| weight(&self.slots[id as usize].files)).sum()) { return Ok(None); }
        let mut queue: Vec<u32> = visited.iter().copied().collect();
        queue.sort_by_cached_key(|&id| self.depth(id));
        let (mut affected_ids, mut check_partners) = (HashSet::new(), Partners::new());
        let known = self.slots.len() as u32;
        let mut changed = false;
        for sid in queue {
            if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
            if !self.slots[sid as usize].alive { continue; }
            let abs = self.slot_abs_path(sid);
            let listed = match list_dir(&abs, progress, false) {
                Ok(Some(listed)) => listed,
                Ok(None) => { self.force_full = true; return Ok(None); }
                Err(error) if sid == 0 => return Err(error),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    changed = true;
                    self.mark_dead_subtree(sid, &mut affected_ids);
                    continue;
                }
                Err(_) => Listing { dirs: Vec::new(), files: DirFiles::unreadable() },
            };
            let known_links: HashSet<_> = self.slots[sid as usize].files.big.iter().filter_map(|f| f.identity).collect();
            let any_name = reported.contains(&(sid, Vec::new()));
            for f in &listed.files.big {
                let Some(id) = f.identity else { continue };
                let new = any_name || !known_links.contains(&id) || reported.contains(&(sid, fold_os(&f.name)));
                check_partners.entry(id).or_insert((f.size, false)).1 |= new;
            }
            if self.unchanged(sid, &listed, &replaced) { continue; }
            changed = true;
            let mut existing_subs: HashMap<Box<OsStr>, u32> = self.slots[sid as usize].subdirs.iter()
                .filter(|&&cid| self.slots[cid as usize].alive).map(|&cid| (self.slots[cid as usize].name.clone(), cid)).collect();
            let new_set: HashSet<&OsStr> = listed.dirs.iter().map(|s| s.as_os_str()).collect();
            existing_subs.retain(|name, &mut cid| {
                let reuse = new_set.contains(&**name) && !replaced.contains(&cid);
                if !reuse { self.mark_dead_subtree(cid, &mut affected_ids); }
                reuse
            });
            let more = weight(&listed.files).saturating_sub(weight(&self.slots[sid as usize].files));
            if self.too_much(more + listed.dirs.len() - existing_subs.len()) { return Ok(None); }
            let mut new_children = Vec::with_capacity(listed.dirs.len());
            for sname in listed.dirs {
                let cid = if let Some(&cid) = existing_subs.get(sname.as_os_str()) { cid }
                else {
                    let cid = self.insert_subtree(sid, &sname, &abs.join(&sname), progress, &mut check_partners);
                    if self.force_full || progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                    cid
                };
                new_children.push(cid);
            }
            let preserved: HashSet<_> = listed.files.big.iter().filter_map(|f| Some((f.identity?, f.size))).collect();
            let slot = &mut self.slots[sid as usize];
            for f in &slot.files.big {
                if let Some(id) = f.identity && !preserved.contains(&(id, f.size)) { affected_ids.insert(id); }
            }
            slot.fill(listed.files, new_children);
        }
        if !affected_ids.is_empty() || !check_partners.is_empty() {
            let outdated = |f: &ListedFile| f.identity.is_some_and(|id| affected_ids.contains(&id) || check_partners.get(&id).is_some_and(|&(size, _)| size != f.size));
            let again: Vec<u32> = (0..).zip(&self.slots).filter(|(sid, slot)| slot.alive && slot.files.big.iter().any(outdated) && !visited.contains(sid)).map(|(sid, _)| sid).collect();
            if self.too_much(again.iter().map(|&sid| weight(&self.slots[sid as usize].files)).sum()) { return Ok(None); }
            for sid in again {
                if progress.cancel.load(Ordering::Relaxed) || !self.measure_again(sid, progress) { self.force_full = true; return Ok(None); }
                visited.insert(sid);
                changed = true;
            }
        }
        check_partners.retain(|_, &mut (_, new)| new);
        let mut listed_names = Vec::new();
        if !check_partners.is_empty() {
            for (sid, slot) in (0..).zip(&self.slots) {
                if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                if !slot.alive { continue; }
                let settled = sid < known && !visited.contains(&sid);
                for (index, id) in slot.files.big.iter().enumerate().filter_map(|(index, file)| Some((index, file.identity?))) {
                    if settled { check_partners.remove(&id); } else if check_partners.contains_key(&id) { listed_names.push((sid, index)); }
                }
                if check_partners.is_empty() { break; }
            }
        }
        if self.too_much(check_partners.len() * SEARCH_EFFORT) { return Ok(None); }
        if !check_partners.is_empty() {
            let Some(root) = fsx::path_on_volume(&current).map(|path| fold_utf16(&path)) else { self.force_full = true; return Ok(None); };
            let mut lookup = Lookup::default();
            for (sid, index) in listed_names {
                if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                let file = &self.slots[sid as usize].files.big[index];
                let Some(id) = file.identity.filter(|id| check_partners.contains_key(id)) else { continue };
                let path = self.slot_abs_path(sid).join(&*file.name);
                let names = names_of(&path, self.budget + LEAST_NAMES);
                let same = large_file_info(&path, 0, 0).1 == Some(id);
                if names.is_none() && !same { continue; }
                let Some(names) = names else { self.force_full = true; return Ok(None); };
                if same { check_partners.remove(&id); }
                if self.too_much(names.len().saturating_sub(LEAST_NAMES)) { return Ok(None); }
                for name in names {
                    let Some(path) = below(&root, &name) else { continue };
                    let Some((folder, _)) = self.place(&mut lookup, path) else { self.force_full = true; return Ok(None); };
                    if folder < known && visited.insert(folder) {
                        let more = weight(&self.slots[folder as usize].files);
                        if self.too_much(more) || !self.measure_again(folder, progress) { self.force_full = true; return Ok(None); }
                        changed = true;
                    }
                }
            }
        }
        if !changed && let Some((cached_limit, ref snap)) = self.last_snap {
            if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
            if snap.tree.incomplete { progress.incomplete.store(true, Ordering::Relaxed); }
            progress.files.store(u64::from(snap.tree.nodes[0].files), Ordering::Relaxed);
            progress.bytes.store(snap.tree.nodes[0].size, Ordering::Relaxed);
            if limit == cached_limit { return Ok(Some(snap.clone())); }
            let largest = snap.tree.largest_files(limit, &progress.cancel);
            if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
            let next = Snapshot { tree: snap.tree.clone(), largest };
            self.last_snap = Some((limit, next.clone()));
            return Ok(Some(next));
        }
        let Some(snap) = self.build_snapshot(progress, limit, true) else { self.force_full = true; return Ok(None); };
        self.last_snap = Some((limit, snap.clone()));
        Ok(Some(snap))
    }

    fn mark_dead_subtree(&mut self, sid: u32, affected_ids: &mut HashSet<NonZeroU128>) {
        let mut stack = vec![sid];
        while let Some(id) = stack.pop() {
            let slot = &mut self.slots[id as usize];
            if !slot.alive { continue; }
            slot.alive = false;
            self.dead += 1;
            for f in core::mem::take(&mut slot.files.big) { if let Some(fid) = f.identity { affected_ids.insert(fid); } }
            slot.name = Box::default();
            stack.extend(core::mem::take(&mut slot.subdirs));
        }
    }

    fn insert_subtree(&mut self, parent: u32, name: &OsStr, abs: &Path, progress: &Progress, check_partners: &mut Partners) -> u32 {
        let root_id = add(&mut self.slots, DirRec::empty(name.to_os_string(), parent));
        let mut stack = vec![(root_id, abs.to_path_buf())];
        while let Some((sid, cur_abs)) = stack.pop() {
            if progress.cancel.load(Ordering::Relaxed) { break; }
            match list_dir(&cur_abs, progress, false) {
                Ok(Some(listed)) => {
                    if self.too_much(listed.dirs.len() + weight(&listed.files) - 1) { break; }
                    let mut cids = Vec::with_capacity(listed.dirs.len());
                    for sname in listed.dirs {
                        let path = cur_abs.join(&sname);
                        let cid = add(&mut self.slots, DirRec::empty(sname, sid));
                        stack.push((cid, path));
                        cids.push(cid);
                    }
                    for f in &listed.files.big { if let Some(id) = f.identity { check_partners.entry(id).or_insert((f.size, false)).1 = true; } }
                    self.slots[sid as usize].fill(listed.files, cids);
                }
                Ok(None) => break,
                Err(_) => self.slots[sid as usize].files = DirFiles::unreadable(),
            }
        }
        root_id
    }
}

static CACHE: OnceLock<Mutex<Option<SlabCache>>> = OnceLock::new();

pub(super) fn scan_snapshot(root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
    if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
    if !cacheable(root) { return cold_uncached(root, progress, limit); }
    let mut guard = CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh(&mut guard, root, progress, limit)
}

fn refresh(slot: &mut Option<SlabCache>, root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
    if let Some(cache) = slot.as_mut() {
        if cache.root == root {
            match cache.warm_scan(progress, limit) {
                Ok(Some(snap)) => return Ok(Some(snap)),
                Ok(None) if !cache.force_full => return Ok(None),
                Ok(None) => {
                    *slot = None;
                    progress.incomplete.store(false, Ordering::Relaxed);
                }
                Err(e) => { *slot = None; return Err(e); }
            }
        } else { *slot = None; }
    }
    if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
    let Ok(watcher) = Watcher::start(root, NOTIFY_BYTES) else { return cold_uncached(root, progress, limit); };
    let Some((mut cache, snap)) = SlabCache::cold_build(watcher, root, progress, limit)? else { return Ok(None) };
    if cache.watcher.collect() { *slot = Some(cache); }
    Ok(Some(snap))
}

pub(super) fn release() {
    let Some(cache) = CACHE.get() else { return };
    let unused = match cache.try_lock() {
        Ok(mut guard) => guard.take(),
        Err(std::sync::TryLockError::Poisoned(guard)) => guard.into_inner().take(),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    drop(unused);
}

fn cold_uncached(root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
    Ok(super::scan(root, progress)?.and_then(|tree| {
        let largest = tree.largest_files(limit, &progress.cancel);
        (!progress.cancel.load(Ordering::Relaxed)).then(|| Snapshot { tree: Arc::new(tree), largest })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{BIG_FILE, CATS};
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;

    type Meanwhile = fn(&Path) -> Option<()>;
    type Step<'a> = (&'a str, usize, bool, &'a dyn Fn(usize, &mut [DirRec]));

    thread_local! {
        static SEARCHES: Cell<usize> = const { Cell::new(0) };
        static MEANWHILE: Cell<Option<Meanwhile>> = const { Cell::new(None) };
    }

    pub(super) fn before_search(file: &Path) -> Option<()> {
        SEARCHES.set(SEARCHES.get() + 1);
        MEANWHILE.take().map_or(Some(()), |act| act(file))
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let own = std::env::current_exe().unwrap().with_file_name(format!("{name}-{}", std::process::id()));
            Self((0..100).map(|copy| own.with_extension(copy.to_string())).find(|path| fs::create_dir(path).is_ok()).unwrap())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn pick<'a>(&mut self, from: &'a [PathBuf]) -> Option<&'a PathBuf> { (!from.is_empty()).then(|| &from[self.below(from.len())]) }

        fn size(&mut self) -> u64 {
            if self.below(3) > 0 { BIG_FILE + self.below(5000) as u64 } else { self.below(900) as u64 }
        }
    }

    fn contents(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (mut folders, mut files, mut next) = (vec![root.to_path_buf()], Vec::new(), 0);
        while let Some(folder) = folders.get(next).cloned() {
            for entry in fs::read_dir(folder).unwrap().map(Result::unwrap) {
                if entry.file_type().unwrap().is_dir() { folders.push(entry.path()); } else { files.push(entry.path()); }
            }
            next += 1;
        }
        (folders, files)
    }

    fn write(path: &Path, size: u64) { File::create(path).unwrap().set_len(size).unwrap(); }

    fn linked(path: &Path, files: &[PathBuf]) -> bool {
        let identity = |path: &Path| fsx::file_identity(&File::open(path).unwrap()).unwrap();
        let own = identity(path);
        files.iter().filter(|other| identity(other) == own).count() > 1
    }

    fn resize(random: &mut Random, path: &Path, files: &[PathBuf], shrink: bool) -> String {
        let mut size = random.size();
        if path.exists() && linked(path, files) && (!shrink || fs::metadata(path).unwrap().len() < BIG_FILE) { size = size.max(BIG_FILE); }
        write(path, size);
        format!("write {path:?} {size}")
    }

    fn change(random: &mut Random, root: &Path, linking: bool, shrink: bool) -> String {
        let (folders, files) = contents(root);
        let folder = random.pick(&folders).unwrap();
        let name = ["alpha", "Beta", "GAMMA", "long folder name", "x.y", "data~1"][random.below(6)];
        let target = folder.join(name);
        let (kind, moved) = (random.below(11), random.pick(&folders[1..]));
        match (kind, moved, random.pick(&files)) {
            (0 | 1, ..) if !target.is_dir() => resize(random, &target, &files, shrink),
            (2 | 3, ..) if !target.exists() => { fs::create_dir(&target).unwrap(); format!("folder {target:?}") }
            (4, _, Some(file)) => { fs::remove_file(file).unwrap(); format!("delete {file:?}") }
            (5, Some(moved), _) if folders.len() > 12 => { fs::remove_dir_all(moved).unwrap(); format!("delete {moved:?}") }
            (6, Some(moved), _) if !folder.starts_with(moved) && (!target.exists() || target == *moved) => {
                fs::rename(moved, &target).unwrap();
                format!("move {moved:?} {target:?}")
            }
            (7, _, Some(file)) if linking && !target.exists() && (shrink || fs::metadata(file).unwrap().len() >= BIG_FILE) => { fs::hard_link(file, &target).unwrap(); format!("link {file:?} {target:?}") }
            (8, Some(moved), _) => {
                fs::remove_dir_all(moved).unwrap();
                fs::create_dir(moved).unwrap();
                write(&moved.join("again"), random.size());
                format!("replace {moved:?}")
            }
            (9 | 10, Some(moved), _) if !folder.starts_with(moved) && !moved.starts_with(folder) => {
                let aside = root.join("aside");
                for (from, to) in [(moved, &aside), (folder, moved), (&aside, folder)] { fs::rename(from, to).unwrap(); }
                format!("exchange {moved:?} {folder:?}")
            }
            (_, _, Some(file)) => resize(random, file, &files, shrink),
            _ => "nothing".into(),
        }
    }

    fn grow_unnoticed(random: &mut Random, files: &[PathBuf]) -> Option<(File, String)> {
        let path = random.pick(files).filter(|path| fs::metadata(path).unwrap().len() >= BIG_FILE)?;
        let mut file = File::options().append(true).open(path).unwrap();
        file.write_all(&vec![0; 1 + random.below(9000)]).unwrap();
        Some((file, format!("grow {path:?}")))
    }

    fn lock(folder: &Path) -> (File, String) {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        write(&folder.join("lock"), 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match File::options().access_mode(FILE_LIST_DIRECTORY).share_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(folder) {
                Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) && std::time::Instant::now() < deadline => std::thread::yield_now(),
                file => return (file.unwrap(), format!("lock {folder:?}")),
            }
        }
    }

    type Row = (PathBuf, String, u8, u64, u32, [u64; CATS]);

    fn listed(snapshot: &Snapshot) -> (Vec<Row>, Vec<PathBuf>, bool) {
        let tree = &snapshot.tree;
        let mut rows: Vec<Row> = (0..).zip(&tree.nodes)
            .map(|(index, node)| (tree.path_of(index), tree.name(node).to_owned(), node.kind as u8, node.size, node.files, tree.cats(index))).collect();
        rows.sort();
        (rows, snapshot.largest.iter().map(|&index| tree.path_of(index)).collect(), tree.incomplete)
    }

    fn compare(seed: u64, rounds: usize, limit: usize) -> usize {
        let folder = Folder::new(&format!("rescan-{seed}-{limit}"));
        let (mut random, mut cache, mut log, mut quick) = (Random(seed), None::<SlabCache>, Vec::new(), 0);
        let all_measured = limit > 100;
        for _ in 0..30 { log.push(change(&mut random, &folder.0, true, true)); }
        for round in 0..rounds {
            let (folders, files) = contents(&folder.0);
            let growing = if all_measured && random.below(2) == 0 { grow_unnoticed(&mut random, &files) } else { None };
            let lockable = |folder: &&PathBuf| all_measured || !files.iter().any(|file| file.starts_with(folder) && linked(file, &files));
            let locked = if random.below(3) == 0 { random.pick(&folders[1..]).filter(lockable).map(|folder| lock(folder)) } else { None };
            log.extend([&growing, &locked].into_iter().flatten().map(|(_, text)| text.clone()));
            let known = cache.as_mut().and_then(|cache| cache.warm_scan(&Progress::default(), limit).unwrap());
            quick += usize::from(known.is_some());
            let cached = known.unwrap_or_else(|| refresh(&mut cache, &folder.0, &Progress::default(), limit).unwrap().unwrap());
            let fresh = cold_uncached(&folder.0, &Progress::default(), limit).unwrap().unwrap();
            assert!(listed(&cached) == listed(&fresh), "seed {seed} limit {limit} round {round}\n{}\n{:#?}\n{:#?}", log.join("\n"), listed(&cached), listed(&fresh));
            drop((growing, locked));
            log.push(format!("scan {round}"));
            for _ in 0..random.below(6) { log.push(change(&mut random, &folder.0, round % 2 == 0, all_measured)); }
        }
        quick
    }

    #[test]
    fn a_rescan_with_the_cache_finds_the_same_as_a_new_scan() {
        let quick: usize = [(5, 500), (20, 2), (1447, 500), (1447, 2)].map(|(seed, limit)| compare(seed, 20, limit)).iter().sum();
        assert!(quick > 40, "{quick}");
    }

    fn rescan(cache: &mut Option<SlabCache>, folder: &Folder, limit: usize) {
        let cached = cache.as_mut().unwrap().warm_scan(&Progress::default(), limit).unwrap().unwrap();
        let fresh = cold_uncached(&folder.0, &Progress::default(), limit).unwrap().unwrap();
        assert!(listed(&cached) == listed(&fresh), "{:#?}\n{:#?}", listed(&cached), listed(&fresh));
    }

    #[test]
    fn a_new_folder_does_not_double_the_table() {
        let mut slots: Vec<_> = (0..40_000).map(|_| DirRec::empty(OsString::new(), 0)).collect();
        slots.shrink_to_fit();
        assert_eq!(add(&mut slots, DirRec::empty("new".into(), 0)), 40_000);
        assert!(slots.capacity() < 43_000);
    }

    #[test]
    fn repeated_scans_keep_only_the_last_result() {
        let folder = Folder::new("repeated");
        let (mut cache, mut trees) = (None, Vec::new());
        for round in 0..40 {
            for name in ["a", "b"] {
                let _ = fs::remove_dir_all(folder.0.join(name));
                fs::create_dir(folder.0.join(name)).unwrap();
                write(&folder.0.join(name).join("file"), BIG_FILE + round);
            }
            let snapshot = refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
            trees.push(Arc::downgrade(&snapshot.tree));
            drop(snapshot);
            assert_eq!(trees.iter().filter(|tree| tree.strong_count() > 0).count(), 1);
            assert!(cache.as_ref().unwrap().slots.len() < 10);
        }
        drop(cache);
        assert!(trees.iter().all(|tree| tree.strong_count() == 0));
    }

    #[test]
    fn every_name_of_a_file_is_measured_again() {
        let folder = Folder::new("names");
        let [first, second, third] = ["a", "b", "c"].map(|name| folder.0.join(name).join("file"));
        for file in [&first, &third] { fs::create_dir(file.parent().unwrap()).unwrap(); }
        write(&first, BIG_FILE);
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        rescan(&mut cache, &folder, 0);
        for (file, size) in [(&second, BIG_FILE + 1), (&first, 10), (&first, BIG_FILE + 2), (&second, BIG_FILE + 3), (&third, BIG_FILE + 4)] {
            if !file.exists() {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::hard_link(&first, file).unwrap();
            }
            write(file, size);
            rescan(&mut cache, &folder, 0);
        }
    }

    #[test]
    fn a_link_made_during_the_first_scan_is_found_by_the_next() {
        let folder = Folder::new("race");
        let [first, second] = ["a", "b"].map(|name| folder.0.join(name));
        for path in [&first, &second] { fs::create_dir(path).unwrap(); }
        write(&first.join("file"), BIG_FILE);
        fs::hard_link(first.join("file"), second.join("link")).unwrap();
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        rescan(&mut cache, &folder, 0);
        for reported in ["b\\link", "b\\link~1"] {
            let known = cache.as_mut().unwrap();
            known.slots.iter_mut().find(|slot| *slot.name == *"a").unwrap().files.big[0].identity = None;
            known.last_snap = known.build_snapshot(&Progress::default(), 0, false).map(|snap| (0, snap));
            known.watcher.changes.insert(Change { path: reported.encode_utf16().collect(), structural: false });
            rescan(&mut cache, &folder, 0);
        }
    }

    #[test]
    fn other_names_are_searched_only_for_new_or_changed_files() {
        let (outside, folder) = (Folder::new("outside"), Folder::new("inside"));
        let sub = folder.0.join("sub");
        fs::create_dir(&sub).unwrap();
        for index in 0..20 {
            let name = format!("file {index}");
            write(&outside.0.join(&name), BIG_FILE);
            fs::hard_link(outside.0.join(&name), if index < 10 { &folder.0 } else { &sub }.join(&name)).unwrap();
        }
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
        let changes = [("small", None, 1, 0), ("file 3", None, BIG_FILE + 1, 1), ("here", Some("file 5"), BIG_FILE + 2, 1), ("below", Some("file 15"), BIG_FILE, 0)];
        for (name, linked, size, searches) in changes {
            rescan(&mut cache, &folder, 10);
            if let Some(linked) = linked { fs::hard_link(outside.0.join(linked), folder.0.join(name)).unwrap(); }
            write(&folder.0.join(name), size);
            SEARCHES.set(0);
            rescan(&mut cache, &folder, 10);
            assert_eq!(SEARCHES.get(), searches, "{name}");
        }
    }

    #[test]
    fn a_rescan_with_much_to_do_becomes_a_new_scan() {
        let (outside, folder) = (Folder::new("store"), Folder::new("much"));
        let (large, small) = (folder.0.join("large"), folder.0.join("small"));
        let fill = |path: &Path, folders: usize, size: u64| for index in 0..folders {
            let new = path.join(index.to_string());
            fs::create_dir_all(&new).unwrap();
            write(&new.join("file"), size);
        };
        let link = |path: PathBuf, names: usize| for index in 0..names {
            let file = outside.0.join(format!("{names} {index}"));
            write(&file, BIG_FILE);
            fs::hard_link(&file, path.join(file.file_name().unwrap())).unwrap();
        };
        let name = |path: PathBuf, names: usize| for file in 0..2 {
            let file = outside.0.join(format!("{names} names {file}"));
            write(&file, BIG_FILE);
            for index in 2..names / 2 { fs::hard_link(&file, file.with_extension(index.to_string())).unwrap(); }
            fs::hard_link(&file, path.join(file.file_name().unwrap())).unwrap();
        };
        let photos = |path: PathBuf, files: usize| {
            fs::create_dir_all(&path).unwrap();
            for index in 0..files { write(&path.join(format!("photo {index}")), BIG_FILE); }
        };
        let twins = |name: &str, folders: usize| {
            fill(&large.join(name), folders, BIG_FILE);
            for index in 0..folders {
                let other = large.join(format!("{name} again")).join(index.to_string());
                fs::create_dir_all(&other).unwrap();
                fs::hard_link(large.join(name).join(index.to_string()).join("file"), other.join("file")).unwrap();
            }
        };
        let unsettle = |slots: &mut [DirRec], small_files: u64| for slot in slots { slot.files = DirFiles { unsettled: true, small_files, ..DirFiles::default() }; };
        let leave = |name: &str| fs::rename(large.join(name), outside.0.join(name)).unwrap();
        fill(&large, 600, 1);
        fill(&small, 100, 1);
        let check = |root: &Path, steps: &[Step]| {
            let mut cache = None;
            for &(what, count, quick, act) in steps {
                for _ in 0..3 { refresh(&mut cache, root, &Progress::default(), 0).unwrap().unwrap(); }
                let cache = cache.as_mut().unwrap();
                act(count, &mut cache.slots);
                SEARCHES.set(0);
                let known = cache.warm_scan(&Progress::default(), 0).unwrap();
                assert_eq!(known.is_some(), quick, "{what} {count}");
                if let Some(known) = known { assert!(listed(&known) == listed(&cold_uncached(root, &Progress::default(), 0).unwrap().unwrap()), "{what} {count}"); }
                assert_eq!(SEARCHES.get(), match what { "links" if quick => count, "names" => 2, "twin" => 1, _ => 0 }, "{what} {count}");
            }
        };
        check(&small, &[
            ("links", 27, true, &|count, _| link(small.join("0"), count)),
            ("links", 33, false, &|count, _| link(small.join("0"), count)),
            ("names", 110, true, &|count, _| name(small.join("1"), count)),
            ("names", 150, false, &|count, _| name(small.join("1"), count)),
            ("photos", 420, true, &|count, _| photos(small.join("some"), count)),
            ("photos", 600, false, &|count, _| photos(small.join("many"), count)),
            ("photos", 600, false, &|count, _| photos(small.join("2"), count)),
            ("changed", 1, false, &|count, _| write(&small.join("many").join("new"), count as u64)),
            ("twin", 1, false, &|_, _| fs::hard_link(small.join("many").join("photo 0"), small.join("3").join("twin")).unwrap()),
            ("resized", 1, false, &|count, _| write(&small.join("3").join("twin"), BIG_FILE + count as u64)),
        ]);
        let file = outside.0.join("110 names 0");
        assert!(names_of(&file, 54).is_none() && names_of(&file, 55).is_some_and(|names| names.len() == 55));
        check(&large, &[
            ("changed", 140, true, &|count, _| for index in 0..count { write(&large.join(index.to_string()).join("new"), 1); }),
            ("changed", 160, false, &|count, _| for index in 0..count { write(&large.join(index.to_string()).join("newer"), 1); }),
            ("unsettled", 140, true, &|count, slots| unsettle(&mut slots[..count], 1)),
            ("unsettled", 160, false, &|count, slots| unsettle(&mut slots[..count], 1)),
            ("unsettled", 50, false, &|count, slots| unsettle(&mut slots[..count], 4 * SMALL_FILES)),
            ("links", 31, true, &|count, _| link(large.join("0"), count)),
            ("links", 40, false, &|count, _| link(large.join("0"), count)),
            ("new", 100, true, &|count, _| { fill(&outside.0.join("hundred"), count, 1); fs::rename(outside.0.join("hundred"), large.join("hundred")).unwrap(); }),
            ("new", 300, false, &|count, _| { fill(&outside.0.join("three"), count, 1); fs::rename(outside.0.join("three"), large.join("three")).unwrap(); }),
            ("twins", 100, false, &|count, _| twins("pairs", count)),
            ("gone", 100, true, &|_, _| leave("pairs again")),
            ("twins", 700, false, &|count, _| twins("twins", count)),
            ("gone", 700, false, &|_, _| leave("twins again")),
            ("gone", 700, true, &|_, _| leave("twins")),
            ("made", 500, false, &|count, _| for index in 0..count { fs::create_dir(large.join(format!("made {index}"))).unwrap(); }),
            ("deleted", 500, true, &|count, _| for index in 0..count { fs::remove_dir_all(large.join(index.to_string())).unwrap(); }),
        ]);
    }

    #[test]
    fn a_linked_folder_is_scanned_again_quickly() {
        let folder = Folder::new("linked");
        let [real, other, link] = ["real", "other", "link"].map(|name| folder.0.join(name));
        for path in [&real, &other] { fs::create_dir(path).unwrap(); }
        let lead = |target: &Path| {
            let made = crate::engine::sys::hidden("cmd.exe").args(["/d", "/c", "mklink", "/J"]).arg(&link).arg(target).output().unwrap();
            assert!(made.status.success());
        };
        lead(&real);
        assert!(cacheable(&link) && !on_fixed_drive(Path::new(r"\\?\UNC\server\share\folder")));
        let mut cache = None;
        refresh(&mut cache, &link, &Progress::default(), 0).unwrap().unwrap();
        for size in [5, BIG_FILE] {
            write(&real.join("file"), size);
            if size == BIG_FILE { fs::hard_link(real.join("file"), real.join("again")).unwrap(); }
            let known = cache.as_mut().unwrap().warm_scan(&Progress::default(), 0).unwrap().unwrap();
            assert_eq!(known.tree.nodes[0].size, size);
        }
        fs::remove_dir(&link).unwrap();
        lead(&other);
        let cache = cache.as_mut().unwrap();
        assert!(cache.warm_scan(&Progress::default(), 0).unwrap().is_none() && cache.force_full);
    }

    #[test]
    fn a_name_that_vanishes_before_the_search_does_not_hide_the_others() {
        let folder = Folder::new("vanishing");
        let [first, known, last] = ["a", "b", "c"].map(|name| folder.0.join(name));
        for path in [&first, &known, &last] { fs::create_dir(path).unwrap(); }
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        let vanish: [(_, Meanwhile); 3] = [
            ("gone", |file| fs::remove_file(file).ok()),
            ("moved", |file| fs::rename(file, file.with_extension("new")).ok()),
            ("replaced", |file| {
                let other = file.with_extension("other");
                write(&other, 0);
                fs::rename(other, file).ok()
            }),
        ];
        for (name, act) in vanish {
            write(&known.join(name), BIG_FILE);
            for _ in 0..2 { rescan(&mut cache, &folder, 0); }
            for path in [&first, &last] { fs::hard_link(known.join(name), path.join(name)).unwrap(); }
            MEANWHILE.set(Some(act));
            let snapshot = cache.as_mut().unwrap().warm_scan(&Progress::default(), 0).unwrap().unwrap();
            assert_eq!(snapshot.tree.nodes[0].size, cold_uncached(&folder.0, &Progress::default(), 0).unwrap().unwrap().tree.nodes[0].size, "{name}");
            assert!(MEANWHILE.take().is_none());
            rescan(&mut cache, &folder, 0);
        }
    }

    fn link_over(file: &Path, name: &Path) -> Option<()> {
        #[link(name = "ntdll")]
        unsafe extern "system" { fn NtSetInformationFile(file: isize, status: *mut [usize; 2], value: *const u16, bytes: u32, kind: u32) -> i32; }
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        const FILE_LINK_INFORMATION: u32 = 11;
        let file = File::options().access_mode(FILE_WRITE_ATTRIBUTES).open(file).ok()?;
        let name: Vec<_> = r"\??\".encode_utf16().chain(name.as_os_str().encode_wide()).collect();
        let value = [&[1, 0, 0, 0, 0, 0, 0, 0, size_of_val(&name[..]) as u16, 0][..], &name].concat();
        let status = unsafe { NtSetInformationFile(file.as_raw_handle() as isize, &mut [0; 2], value.as_ptr(), size_of_val(&value[..]) as u32, FILE_LINK_INFORMATION) };
        (status == 0).then_some(())
    }

    #[test]
    fn a_link_made_during_a_search_is_found_by_the_next_scan() {
        let folder = Folder::new("meanwhile");
        for name in ["a", "b", "c"] { fs::create_dir(folder.0.join(name)).unwrap(); }
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        let acts: [(_, Meanwhile); 3] = [
            ("file", |file| {
                let root = file.parent()?.parent()?;
                link_over(&root.join("a").join("file"), &root.join("b").join("file"))
            }),
            ("folder", |file| {
                let root = file.parent()?.parent()?;
                fs::remove_dir(root.join("b").join("folder")).ok()?;
                fs::hard_link(root.join("a").join("folder"), root.join("b").join("folder")).ok()
            }),
            ("small", |file| { write(file, 1); Some(()) }),
        ];
        for (name, act) in acts {
            let [first, second, third] = ["a", "b", "c"].map(|folder_name| folder.0.join(folder_name));
            let searched = format!("searched {name}");
            write(&first.join(name), BIG_FILE);
            write(&second.join(&searched), BIG_FILE + 1);
            if name == "folder" { fs::create_dir(second.join(name)).unwrap(); } else { write(&second.join(name), 1); }
            for _ in 0..2 { rescan(&mut cache, &folder, 0); }
            fs::hard_link(second.join(&searched), third.join(&searched)).unwrap();
            MEANWHILE.set(Some(act));
            cache.as_mut().unwrap().warm_scan(&Progress::default(), 0).unwrap().unwrap();
            assert!(MEANWHILE.take().is_none(), "{name}");
            rescan(&mut cache, &folder, 0);
        }
    }

    #[test]
    fn names_that_cannot_be_searched_lead_to_a_new_scan() {
        let folder = Folder::new("closed");
        let [first, second] = ["a", "b"].map(|name| folder.0.join(name));
        for path in [&first, &second] { fs::create_dir(path).unwrap(); }
        write(&second.join("file"), BIG_FILE);
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        fs::hard_link(second.join("file"), first.join("file")).unwrap();
        MEANWHILE.set(Some(|_| None));
        let known = cache.as_mut().unwrap();
        assert!(known.warm_scan(&Progress::default(), 0).unwrap().is_none() && known.force_full);
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        rescan(&mut cache, &folder, 0);
    }

    #[test]
    fn a_mark_of_a_stopped_rescan_does_not_stay_on_the_new_scan() {
        let folder = Folder::new("marked");
        let odd = |root: &Path| PathBuf::from(format!(r"\\?\{}\odd.", root.display()));
        write(&folder.0.join("file"), BIG_FILE);
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        fs::create_dir(odd(&folder.0)).unwrap();
        fs::hard_link(folder.0.join("file"), folder.0.join("link")).unwrap();
        MEANWHILE.set(Some(|file| {
            fs::remove_dir(format!(r"\\?\{}\odd.", file.parent()?.display())).unwrap();
            None
        }));
        let progress = Progress::default();
        let snapshot = refresh(&mut cache, &folder.0, &progress, 0).unwrap().unwrap();
        assert!(MEANWHILE.take().is_none() && !snapshot.tree.incomplete && !progress.incomplete.load(Ordering::Relaxed));
        rescan(&mut cache, &folder, 0);
    }

    #[test]
    fn a_link_made_in_an_unreadable_folder_is_found_later() {
        let folder = Folder::new("hidden");
        let [first, second] = ["a", "b"].map(|name| folder.0.join(name));
        for path in [&first, &second] { fs::create_dir(path).unwrap(); }
        write(&first.join("file"), BIG_FILE);
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 0).unwrap().unwrap();
        rescan(&mut cache, &folder, 0);
        fs::hard_link(first.join("file"), second.join("link")).unwrap();
        for held in [Some(lock(&second)), None] {
            rescan(&mut cache, &folder, 0);
            assert_eq!(cache.as_ref().unwrap().last_snap.as_ref().unwrap().1.tree.incomplete, held.is_some());
        }
    }

    #[test]
    fn a_file_that_grows_while_it_is_open_is_measured_again() {
        let folder = Folder::new("growing");
        for (name, limit) in [("listed", 10), ("ahead", 0)] {
            let path = folder.0.join(name);
            write(&path, BIG_FILE);
            let mut file = File::options().append(true).share_mode(0).open(&path).unwrap();
            if limit == 0 { file.write_all(&[0; 100]).unwrap(); }
            let mut cache = None;
            refresh(&mut cache, &folder.0, &Progress::default(), limit).unwrap().unwrap();
            file.write_all(&[0; 5000]).unwrap();
            rescan(&mut cache, &folder, limit);
        }
    }

    #[test]
    fn a_new_file_counts_while_it_is_being_written() {
        let folder = Folder::new("written");
        let mut cache = None;
        refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
        let (mut open, mut total) = (Vec::new(), 0);
        for size in [0, 5000, BIG_FILE - 1, BIG_FILE, 3 * BIG_FILE] {
            let mut file = File::options().append(true).create_new(true).open(folder.0.join(size.to_string())).unwrap();
            file.write_all(&vec![0; size as usize]).unwrap();
            open.push(file);
            total += size;
            rescan(&mut cache, &folder, 10);
            assert_eq!(cache.as_ref().unwrap().last_snap.as_ref().unwrap().1.tree.nodes[0].size, total);
        }
        open[3].write_all(&[0; 700]).unwrap();
        rescan(&mut cache, &folder, 10);
        assert_eq!(cache.as_ref().unwrap().last_snap.as_ref().unwrap().1.tree.nodes[0].size, total + 700);
    }

    #[test]
    fn a_folder_that_could_not_be_read_is_read_later() {
        let folder = Folder::new("locked");
        let inner = folder.0.join("a").join("b");
        fs::create_dir_all(&inner).unwrap();
        write(&inner.join("file"), 500);
        let mut cache = None;
        let locked = lock(&folder.0.join("a"));
        refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
        for held in [Some(locked), None] {
            rescan(&mut cache, &folder, 10);
            assert_eq!(cache.as_ref().unwrap().last_snap.as_ref().unwrap().1.tree.incomplete, held.is_some());
        }
    }

    #[test]
    fn a_folder_whose_name_opens_another_folder_is_left_out() {
        for (prefix, name, read) in [("", "odd.", 0), ("", "odd..", 1), ("", "odd ", 1), ("", "...", 1), (r"\\?\", "odd.", 1)] {
            let mut folder = Folder::new("odd");
            let sub = folder.0.join("sub");
            let odd = PathBuf::from(format!(r"\\?\{}\{name}", sub.display()));
            folder.0 = PathBuf::from(format!("{prefix}{}", folder.0.display()));
            fs::create_dir_all(&odd).unwrap();
            write(&odd.join("file"), BIG_FILE);
            fs::create_dir(sub.join("odd")).unwrap();
            write(&sub.join("odd").join("other"), BIG_FILE + 1);
            let mut cache = None;
            refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
            for (step, (own, other)) in [(BIG_FILE, BIG_FILE + 1), (BIG_FILE, BIG_FILE + 2), (BIG_FILE, 0), (1, 0), (0, 0)].into_iter().enumerate() {
                match step {
                    1 => write(&sub.join("odd").join("other"), other),
                    2 => fs::remove_dir_all(sub.join("odd")).unwrap(),
                    3 => write(&odd.join("file"), own),
                    4 => fs::remove_dir_all(&odd).unwrap(),
                    _ => {}
                }
                rescan(&mut cache, &folder, 10);
                let tree = &cache.as_ref().unwrap().last_snap.as_ref().unwrap().1.tree;
                assert_eq!((tree.nodes[0].size, tree.incomplete), (own * read + other, step < 4 && read == 0), "{prefix}{name:?} {step}");
            }
        }
    }

    #[test]
    fn a_file_whose_name_opens_another_file_keeps_its_own_size() {
        let folder = Folder::new("dotted");
        let sizes: Vec<_> = ["file", "file.", "file ", "file.. ", "nul", "NUL.txt", "con"].into_iter().zip(BIG_FILE..).map(|(name, size)| {
            write(Path::new(&format!(r"\\?\{}\{name}", folder.0.display())), size);
            size
        }).collect();
        for prefix in ["", r"\\?\"] {
            let snapshot = cold_uncached(Path::new(&format!("{prefix}{}", folder.0.display())), &Progress::default(), 10).unwrap().unwrap();
            assert_eq!(snapshot.tree.nodes[0].size, sizes.iter().sum::<u64>(), "{prefix}");
        }
        fs::create_dir(folder.0.join("odd")).unwrap();
        for (name, cached) in [("odd", true), ("odd.", false), ("odd..", false), ("odd ", false)] { assert_eq!(cacheable(&folder.0.join(name)), cached, "{name:?}"); }
    }

    #[test]
    fn every_thread_sees_the_changes_of_a_watch_started_elsewhere() {
        use std::sync::atomic::AtomicBool;
        let folder = Folder::new("watch");
        let watcher = std::thread::scope(|scope| scope.spawn(|| Watcher::start(&folder.0, NOTIFY_BYTES).unwrap()).join().unwrap());
        let (watcher, read, done) = (Mutex::new(watcher), AtomicBool::new(false), AtomicBool::new(false));
        let changes = std::thread::scope(|scope| {
            scope.spawn(|| {
                let quiet = watcher.locked().collect();
                read.store(true, Ordering::SeqCst);
                while !done.load(Ordering::SeqCst) { std::hint::spin_loop(); }
                assert!(quiet);
            });
            while !read.load(Ordering::SeqCst) { std::hint::spin_loop(); }
            write(&folder.0.join("File"), 1);
            let mut watcher = watcher.locked();
            let changes = watcher.collect().then(|| core::mem::take(&mut watcher.changes));
            done.store(true, Ordering::SeqCst);
            changes.unwrap()
        });
        assert!(changes.contains(&Change { path: "file".encode_utf16().collect(), structural: true }));
    }

    #[test]
    fn lost_changes_lead_to_a_new_scan() {
        let folder = Folder::new("overflow");
        let watcher = Watcher::start(&folder.0, 4096).unwrap();
        let (mut cache, _) = SlabCache::cold_build(watcher, &folder.0, &Progress::default(), 10).unwrap().unwrap();
        for index in 0..200 { write(&folder.0.join(format!("file {index}")), 7); }
        assert!(cache.warm_scan(&Progress::default(), 10).unwrap().is_none() && cache.force_full);
        let mut cache = Some(cache);
        let snapshot = refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
        assert_eq!((snapshot.tree.nodes[0].files, snapshot.tree.nodes[0].size), (200, 1400));
        let mut cache = cache.unwrap();
        for (path, known) in [("new folder\\file", true), ("newfol~1\\file", false)] {
            cache.watcher.changes.insert(Change { path: path.encode_utf16().collect(), structural: true });
            assert_eq!(cache.warm_scan(&Progress::default(), 10).unwrap().is_some(), known, "{path}");
            assert_eq!(cache.force_full, !known, "{path}");
        }
    }

    #[test]
    fn names_that_differ_only_in_case_are_never_mixed_up() {
        let mut slots = vec![DirRec::empty("root".into(), 0), DirRec::empty("Data".into(), 0), DirRec::empty("DATA".into(), 0)];
        slots[0].fill(DirFiles::default(), [1, 2]);
        let name: Vec<_> = "data".encode_utf16().collect();
        assert_eq!(Lookup::default().child(&slots, 0, &name), None);
        slots[1].alive = false;
        assert_eq!(Lookup::default().child(&slots, 0, &name), Some(Some(2)));
        assert_eq!(Lookup::default().child(&slots, 0, &name[1..]), Some(None));
    }

    #[test]
    fn folders_with_the_same_number_of_small_files_share_one_label() {
        let folder = Folder::new("labels");
        for (name, files) in [("a", 2), ("b", 2), ("c", 3)] {
            fs::create_dir(folder.0.join(name)).unwrap();
            for index in 0..files { write(&folder.0.join(name).join(index.to_string()), 1); }
        }
        let (mut cache, tree) = (None, super::super::scan(&folder.0, &Progress::default()).unwrap().unwrap());
        let cached = refresh(&mut cache, &folder.0, &Progress::default(), 10).unwrap().unwrap();
        for tree in [&tree, &cached.tree] {
            let labels: HashSet<_> = tree.nodes.iter().filter(|node| node.kind == Kind::Small).map(|node| (node.files, node.off)).collect();
            assert_eq!(labels.len(), 2);
        }
    }
}
