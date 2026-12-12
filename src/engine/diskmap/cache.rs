use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use super::super::{fsx, lock::LockExt};
use super::{Kind, ListedFile, Names, NONE, Progress, ScanBuffer, Snapshot, Tree, blank, large_file_info, list_dir, small_label, summarize};

const DRIVE_FIXED: u32 = 3;
const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_SHARE_ALL: u32 = 7;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const WATCH_FILTER: u32 = 0x1F;
const WAIT_OBJECT_0: u32 = 0;
const ERROR_IO_PENDING: u32 = 997;

#[repr(C)]
#[derive(Clone, Copy)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: isize,
}

#[repr(align(4))]
struct NotifyBuffer([u8; 64 * 1024]);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(sec: *const core::ffi::c_void, manual: i32, init: i32, name: *const u16) -> isize;
    fn SetEvent(h: isize) -> i32;
    fn ResetEvent(h: isize) -> i32;
    fn CancelIoEx(h: isize, ov: *const Overlapped) -> i32;
    fn ReadDirectoryChangesW(h: isize, buf: *mut u8, len: u32, subtree: i32, filter: u32, ret: *mut u32, ov: *mut Overlapped, comp: *const core::ffi::c_void) -> i32;
    fn GetOverlappedResult(h: isize, ov: *mut Overlapped, ret: *mut u32, wait: i32) -> i32;
    fn WaitForMultipleObjects(count: u32, handles: *const isize, wait_all: i32, ms: u32) -> u32;
    fn GetLastError() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
}

fn fold_utf16(raw: &[u16]) -> Vec<u16> {
    let sep = b'\\' as u16;
    let Some(start) = raw.iter().position(|&c| c != sep) else { return Vec::new(); };
    let end = raw.iter().rposition(|&c| c != sep).unwrap_or(start) + 1;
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

fn is_fixed_drive(root: &Path) -> bool {
    let abs = norm_abs(root);
    let Some(Component::Prefix(prefix)) = abs.components().next() else { return false };
    let (Prefix::Disk(d) | Prefix::VerbatimDisk(d)) = prefix.kind() else { return false };
    unsafe { GetDriveTypeW([d as u16, b':' as u16, b'\\' as u16, 0].as_ptr()) == DRIVE_FIXED }
}

fn join_rel(parent: &[u16], name: &OsStr) -> Vec<u16> {
    let folded = fold_os(name);
    if parent.is_empty() { return folded; }
    let mut out = Vec::with_capacity(parent.len() + 1 + folded.len());
    out.extend_from_slice(parent);
    out.push(b'\\' as u16);
    out.extend_from_slice(&folded);
    out
}

fn rel_depth(rel: &[u16]) -> usize {
    if rel.is_empty() { 0 } else { rel.iter().filter(|&&c| c == b'\\' as u16).count() + 1 }
}

fn rel_parent(rel: &[u16]) -> Option<&[u16]> {
    (!rel.is_empty()).then(|| rel.iter().rposition(|&c| c == b'\\' as u16).map_or(&[][..], |p| &rel[..p]))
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

const MAX_PENDING_BYTES: usize = 1024 * 1024;

struct Change {
    path: Vec<u16>,
    structural: bool,
}

#[derive(Default)]
struct WatchState {
    overflow: bool,
    bytes: usize,
    events: Vec<Change>,
}

impl WatchState {
    fn invalidate(&mut self) {
        self.overflow = true;
        self.events.clear();
    }

    fn record(&mut self, buffer: Option<&[u8]>) {
        if self.overflow { return; }
        let Some(mut bytes) = buffer.filter(|data| !data.is_empty() && data.len() <= MAX_PENDING_BYTES - self.bytes) else {
            self.invalidate();
            return;
        };
        self.bytes += bytes.len();
        loop {
            let Some((name, rest)) = notification(bytes) else {
                self.invalidate();
                return;
            };
            let units: Vec<_> = name.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
            let action = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
            let structural = action != windows::Win32::Storage::FileSystem::FILE_ACTION_MODIFIED.0;
            self.events.push(Change { path: fold_utf16(&units), structural });
            let Some(next) = rest else { return };
            bytes = next;
        }
    }
}

fn event() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateEventW(core::ptr::null(), 1, 0, core::ptr::null()) };
    if handle == 0 { return Err(io::Error::last_os_error()); }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as _) })
}

struct Watcher {
    stop: Arc<OwnedHandle>,
    state: Arc<Mutex<WatchState>>,
    join: Option<JoinHandle<()>>,
    root_id: fsx::FileIdentity,
}

impl Watcher {
    fn start(root: &Path) -> io::Result<Self> {
        let directory = File::options().access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED).open(root)?;
        let root_id = fsx::file_identity(&directory)?;
        let io_event = event()?;
        let stop = Arc::new(event()?);
        let state = Arc::new(Mutex::new(WatchState::default()));
        let (worker_stop, worker_state) = (stop.clone(), state.clone());
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let join = thread::Builder::new().name("wisping-disk-watch".into()).spawn(move || {
            let handle = directory.as_raw_handle() as isize;
            let io = io_event.as_raw_handle() as isize;
            let handles = [worker_stop.as_raw_handle() as isize, io];
            let mut buffer = Box::new(NotifyBuffer([0; 64 * 1024]));
            let mut ready = Some(ready);
            loop {
                let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: io };
                if unsafe { ResetEvent(io) } == 0 {
                    worker_state.locked().invalidate();
                    break;
                }
                let ok = unsafe { ReadDirectoryChangesW(handle, buffer.0.as_mut_ptr(), buffer.0.len() as u32, 1,
                    WATCH_FILTER, core::ptr::null_mut(), &mut ov, core::ptr::null()) };
                if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                    worker_state.locked().invalidate();
                    break;
                }
                if let Some(sender) = ready.take() { let _ = sender.send(()); }
                let mut bytes = 0;
                let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, u32::MAX) };
                if wait != WAIT_OBJECT_0 + 1 {
                    unsafe { CancelIoEx(handle, &ov); GetOverlappedResult(handle, &mut ov, &mut bytes, 1); }
                    if wait != WAIT_OBJECT_0 { worker_state.locked().invalidate(); }
                    break;
                }
                if unsafe { GetOverlappedResult(handle, &mut ov, &mut bytes, 1) } == 0 {
                    worker_state.locked().invalidate();
                    break;
                }
                let mut state = worker_state.locked();
                state.record(buffer.0.get(..bytes as usize));
                if state.overflow { break; }
            }
        })?;
        let watcher = Self { stop, state, join: Some(join), root_id };
        started.recv().map_err(io::Error::other)?;
        Ok(watcher)
    }

    fn drain(&self) -> Option<Vec<Change>> {
        let mut state = self.state.locked();
        state.bytes = 0;
        (!state.overflow).then(|| core::mem::take(&mut state.events))
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop.as_raw_handle() as isize); }
        if let Some(join) = self.join.take() { let _ = join.join(); }
    }
}

struct DirRec {
    rel_key: Vec<u16>,
    name: OsString,
    parent: Option<u32>,
    big: Vec<ListedFile>,
    small_files: u64,
    small_bytes: u64,
    subdirs: Vec<u32>,
    incomplete: bool,
    alive: bool,
}

impl DirRec {
    fn empty(rel_key: Vec<u16>, name: OsString, parent: Option<u32>) -> Self {
        Self { rel_key, name, parent, big: Vec::new(), small_files: 0, small_bytes: 0, subdirs: Vec::new(), incomplete: false, alive: true }
    }
}

type ColdSlots = (Vec<DirRec>, HashMap<Vec<u16>, u32>);

struct ColdShared<'a> {
    slots: Mutex<ColdSlots>,
    queue: Mutex<Vec<(u32, PathBuf, Vec<u16>)>>,
    cv: Condvar,
    pending: AtomicUsize,
    progress: &'a Progress,
    root_error: Mutex<Option<io::Error>>,
}

struct ColdFinish<'a>(&'a ColdShared<'a>);
impl Drop for ColdFinish<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() { self.0.progress.cancel.store(true, Ordering::Relaxed); }
        if self.0.pending.fetch_sub(1, Ordering::SeqCst) == 1 || std::thread::panicking() {
            let _g = self.0.queue.locked();
            self.0.cv.notify_all();
        }
    }
}

fn cold_work(sh: &ColdShared) {
    loop {
        let (slot_id, path, rel_key) = {
            let mut q = sh.queue.locked();
            loop {
                if sh.progress.cancel.load(Ordering::Relaxed) { return; }
                if let Some(t) = q.pop() { break t; }
                if sh.pending.load(Ordering::SeqCst) == 0 { return; }
                q = sh.cv.wait_timeout(q, std::time::Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let _finish = ColdFinish(sh);
        let listing = match list_dir(&path, sh.progress, true) {
            Ok(listing) => listing,
            Err(error) if slot_id == 0 => { *sh.root_error.locked() = Some(error); None }
            Err(_) => {
                sh.progress.incomplete.store(true, Ordering::Relaxed);
                sh.slots.locked().0[slot_id as usize].incomplete = true;
                None
            }
        };
        let Some(l) = listing else { continue };
        let mut next = Vec::with_capacity(l.dirs.len());
        {
            let mut guard = sh.slots.locked();
            let (slots, by_rel) = &mut *guard;
            let mut cids = Vec::with_capacity(l.dirs.len());
            for name in l.dirs {
                let crel = join_rel(&rel_key, &name);
                let cid = slots.len() as u32;
                let cpath = path.join(&name);
                slots.push(DirRec::empty(crel.clone(), name, Some(slot_id)));
                by_rel.insert(crel.clone(), cid);
                cids.push(cid);
                next.push((cid, cpath, crel));
            }
            let slot = &mut slots[slot_id as usize];
            slot.big = l.big;
            slot.small_files = l.small_files;
            slot.small_bytes = l.small_bytes;
            slot.subdirs = cids;
            slot.incomplete = l.incomplete;
        }
        if !next.is_empty() {
            sh.pending.fetch_add(next.len(), Ordering::SeqCst);
            sh.queue.locked().extend(next);
            sh.cv.notify_all();
        }
    }
}

struct SlabCache {
    root: PathBuf,
    slots: Vec<DirRec>,
    by_rel: HashMap<Vec<u16>, u32>,
    watcher: Watcher,
    last_snap: Option<(usize, Snapshot)>,
    force_full: bool,
}

impl SlabCache {
    fn cold_build(watcher: Watcher, root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<(Self, Snapshot)>> {
        let by_rel = HashMap::from([(Vec::new(), 0)]);
        let sh = ColdShared {
            slots: Mutex::new((vec![DirRec::empty(Vec::new(), root.as_os_str().to_os_string(), None)], by_rel)),
            queue: Mutex::new(vec![(0u32, root.to_path_buf(), Vec::new())]),
            cv: Condvar::new(),
            pending: AtomicUsize::new(1),
            progress,
            root_error: Mutex::new(None),
        };
        let workers = (super::super::cleaner::worker_count() * 2).min(crate::engine::pool::BULK_WORKERS);
        crate::engine::pool::scope(|s| {
            for _ in 0..workers { s.spawn(|| { crate::engine::cpu::urgent(); cold_work(&sh); }); }
        });
        if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
        if let Some(error) = sh.root_error.locked().take() { return Err(error); }
        let (slots, by_rel) = sh.slots.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
        let force_full = slots.len() != by_rel.len();
        let mut cache = Self { root: root.to_path_buf(), slots, by_rel, watcher, last_snap: None, force_full };
        let Some(snap) = cache.build_snapshot(progress, limit, false) else { return Ok(None) };
        cache.last_snap = Some((limit, snap.clone()));
        Ok(Some((cache, snap)))
    }

    fn slot_abs_path(&self, mut sid: u32) -> PathBuf {
        let mut parts = Vec::new();
        while sid != 0 {
            let s = &self.slots[sid as usize];
            parts.push(&s.name);
            let Some(p) = s.parent else { break };
            sid = p;
        }
        let mut p = self.root.clone();
        for part in parts.iter().rev() { p.push(part); }
        p
    }

    fn build_snapshot(&self, progress: &Progress, limit: usize, sync_progress: bool) -> Option<Snapshot> {
        let mut names = Names::default();
        let (roff, rlen) = names.push(&self.root.to_string_lossy()).unwrap_or((0, 0));
        let mut buffer = ScanBuffer { nodes: Vec::with_capacity(self.by_rel.len().saturating_mul(2).max(16)), names, linked: HashMap::new(), duplicates: false };
        buffer.nodes.push(blank(roff, rlen, NONE, Kind::Dir));
        let count_prog = Progress::default();
        let acct_prog = if sync_progress { &count_prog } else { progress };
        let mut any_incomplete = false;
        let mut queue = VecDeque::from([(0u32, 0u32)]);
        while let Some((sid, nidx)) = queue.pop_front() {
            if progress.cancel.load(Ordering::Relaxed) { return None; }
            let rec = &self.slots[sid as usize];
            any_incomplete |= rec.incomplete;
            let add = rec.subdirs.len().saturating_add(rec.big.len()).saturating_add(usize::from(rec.small_files > 0));
            if buffer.nodes.len().saturating_add(add) >= NONE as usize {
                progress.incomplete.store(true, Ordering::Relaxed);
                continue;
            }
            let first = buffer.nodes.len() as u32;
            buffer.nodes.reserve(add);
            for &cid in &rec.subdirs {
                let sub = &self.slots[cid as usize];
                if !sub.alive { continue; }
                let Some((off, n)) = buffer.names.push_os(sub.name.clone()) else { progress.incomplete.store(true, Ordering::Relaxed); break; };
                let cidx = buffer.nodes.len() as u32;
                buffer.nodes.push(blank(off, n, nidx, Kind::Dir));
                queue.push_back((cid, cidx));
            }
            for f in &rec.big {
                let Some((off, n)) = buffer.names.push_os(f.name.clone()) else { progress.incomplete.store(true, Ordering::Relaxed); break; };
                let mut node = blank(off, n, nidx, Kind::File);
                node.size = f.size;
                node.files = 1;
                let idx = buffer.nodes.len() as u32;
                buffer.nodes.push(node);
                if let Some(id) = f.identity { buffer.account_link(id, idx, acct_prog); }
            }
            let small_files = rec.small_files.min(u64::from(u32::MAX)) as u32;
            if small_files > 0 {
                if let Some((off, n)) = buffer.names.push(&small_label(small_files)) {
                    let mut node = blank(off, n, nidx, Kind::Small);
                    node.size = rec.small_bytes;
                    node.files = small_files;
                    buffer.nodes.push(node);
                } else { progress.incomplete.store(true, Ordering::Relaxed); }
            }
            let count = buffer.nodes.len() as u32 - first;
            let parent = &mut buffer.nodes[nidx as usize];
            parent.first = first;
            parent.count = count;
        }
        if any_incomplete { progress.incomplete.store(true, Ordering::Relaxed); }
        let (mut nodes, mut names) = buffer.finish(progress)?;
        nodes.shrink_to_fit();
        names.seal();
        let dir_cats = summarize(&mut nodes, &names, &progress.cancel)?;
        if progress.cancel.load(Ordering::Relaxed) { return None; }
        if sync_progress {
            progress.files.store(u64::from(nodes[0].files), Ordering::Relaxed);
            progress.bytes.store(nodes[0].size, Ordering::Relaxed);
        }
        let tree = Arc::new(Tree { nodes, dir_cats, names, root: self.root.clone(), incomplete: progress.incomplete.load(Ordering::Relaxed) });
        let largest = tree.largest_files(limit, &progress.cancel);
        (!progress.cancel.load(Ordering::Relaxed)).then_some(Snapshot { tree, largest })
    }

    fn warm_scan(&mut self, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
        if self.force_full { return Ok(None); }
        let current = fsx::open_nofollow(&self.root, FILE_READ_ATTRIBUTES)?;
        if fsx::file_identity(&current)? != self.watcher.root_id || self.slots.len().saturating_sub(self.by_rel.len()) > self.by_rel.len() {
            self.force_full = true;
            return Ok(None);
        }
        let Some(evs) = self.watcher.drain() else {
            self.force_full = true;
            return Ok(None);
        };
        if progress.cancel.load(Ordering::Relaxed) {
            self.force_full = !evs.is_empty();
            return Ok(None);
        }
        if evs.is_empty() && let Some((cached_limit, ref snap)) = self.last_snap {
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
        let mut dirty: HashSet<Vec<u16>> = HashSet::new();
        let mut replaced = HashSet::new();
        for Change { path: norm, structural } in evs {
            if let Some(&id) = self.by_rel.get(&norm) {
                if structural { replaced.insert(id); } else { dirty.insert(norm.clone()); }
            }
            let mut cur: &[u16] = &norm;
            while let Some(par) = rel_parent(cur) {
                if self.by_rel.contains_key(par) || par.is_empty() { dirty.insert(par.to_vec()); break; }
                cur = par;
            }
            if rel_parent(&norm).is_none() { dirty.insert(Vec::new()); }
        }
        let mut queue: Vec<Vec<u16>> = dirty.into_iter().collect();
        if queue.len() >= 128 && queue.len().saturating_mul(2) >= self.by_rel.len() {
            self.force_full = true;
            return Ok(None);
        }
        queue.sort_by_key(|k| rel_depth(k));
        let mut visited: HashSet<Vec<u16>> = queue.iter().cloned().collect();
        let (mut affected_ids, mut check_partners) = (HashSet::new(), HashMap::new());
        for drel in queue {
            if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
            let Some(&sid) = self.by_rel.get(&drel) else { continue };
            if !self.slots[sid as usize].alive { continue; }
            let abs = self.slot_abs_path(sid);
            let old_ids: Vec<(u128, u64)> = self.slots[sid as usize].big.iter().filter_map(|f| f.identity.map(|id| (id, f.size))).collect();
            let listed = match list_dir(&abs, progress, false) {
                Ok(Some(l)) => l,
                Ok(None) => { self.force_full = true; return Ok(None); }
                Err(error) if sid == 0 => return Err(error),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    for (id, _) in old_ids { affected_ids.insert(id); }
                    self.mark_dead_subtree(sid, &mut affected_ids);
                    continue;
                }
                Err(_) => { self.slots[sid as usize].incomplete = true; continue; }
            };
            let mut existing_subs: HashMap<OsString, u32> = self.slots[sid as usize].subdirs.iter()
                .filter(|&&cid| self.slots[cid as usize].alive).map(|&cid| (self.slots[cid as usize].name.clone(), cid)).collect();
            let new_set: HashSet<&OsStr> = listed.dirs.iter().map(|s| s.as_os_str()).collect();
            existing_subs.retain(|name, &mut cid| {
                let reuse = new_set.contains(name.as_os_str()) && !replaced.contains(&cid);
                if !reuse { self.mark_dead_subtree(cid, &mut affected_ids); }
                reuse
            });
            let mut new_children = Vec::with_capacity(listed.dirs.len());
            for sname in listed.dirs {
                let cid = if let Some(&cid) = existing_subs.get(&sname) { cid }
                else {
                    let cid = self.insert_subtree(sid, &sname, &abs.join(&sname), progress, &mut check_partners);
                    if self.force_full || progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                    cid
                };
                new_children.push(cid);
            }
            let mut preserved = HashSet::new();
            for f in &listed.big {
                if let Some(id) = f.identity { preserved.insert((id, f.size)); check_partners.entry(id).or_insert(f.size); }
            }
            for (id, sz) in old_ids { if !preserved.contains(&(id, sz)) { affected_ids.insert(id); } }
            let slot = &mut self.slots[sid as usize];
            slot.big = listed.big;
            slot.small_files = listed.small_files;
            slot.small_bytes = listed.small_bytes;
            slot.subdirs = new_children;
            slot.incomplete = listed.incomplete;
        }
        if !affected_ids.is_empty() {
            for sid in 0..self.slots.len() {
                if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                if self.slots[sid].alive && self.slots[sid].big.iter().any(|f| f.identity.is_some_and(|id| affected_ids.contains(&id)))
                    && visited.insert(self.slots[sid].rel_key.clone())
                {
                    let abs = self.slot_abs_path(sid as u32);
                    match list_dir(&abs, progress, false) {
                        Ok(Some(l)) => {
                            self.slots[sid].big = l.big;
                            self.slots[sid].small_files = l.small_files;
                            self.slots[sid].small_bytes = l.small_bytes;
                            self.slots[sid].incomplete = l.incomplete;
                        }
                        Ok(None) => { self.force_full = true; return Ok(None); }
                        Err(_) => self.slots[sid].incomplete = true,
                    }
                }
            }
        }
        if !check_partners.is_empty() {
            let mut seen = HashSet::new();
            for slot in &self.slots {
                if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                if !slot.alive { continue; }
                for id in slot.big.iter().filter_map(|file| file.identity) {
                    if check_partners.contains_key(&id) && !seen.insert(id) { check_partners.remove(&id); }
                }
                if check_partners.is_empty() { break; }
            }
        }
        if !check_partners.is_empty() {
            let sizes: HashSet<_> = check_partners.values().copied().collect();
            for sid in 0..self.slots.len() {
                if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                let matches = |f: &ListedFile| f.identity.is_none() && sizes.contains(&f.size);
                if !self.slots[sid].alive || !self.slots[sid].big.iter().any(matches) { continue; }
                let abs = self.slot_abs_path(sid as u32);
                for f in self.slots[sid].big.iter_mut().filter(|f| matches(f)) {
                    if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
                    let (measured, ident) = large_file_info(&abs.join(&f.name), f.size, 0);
                    if let Some(id) = ident && check_partners.get(&id) == Some(&f.size) {
                        f.size = measured;
                        f.identity = ident;
                    }
                }
            }
        }
        let Some(snap) = self.build_snapshot(progress, limit, true) else { self.force_full = true; return Ok(None); };
        self.last_snap = Some((limit, snap.clone()));
        Ok(Some(snap))
    }

    fn mark_dead_subtree(&mut self, sid: u32, affected_ids: &mut HashSet<u128>) {
        let mut stack = vec![sid];
        while let Some(id) = stack.pop() {
            let slot = &mut self.slots[id as usize];
            if !slot.alive { continue; }
            slot.alive = false;
            for f in core::mem::take(&mut slot.big) { if let Some(fid) = f.identity { affected_ids.insert(fid); } }
            self.by_rel.remove(&core::mem::take(&mut slot.rel_key));
            slot.name = OsString::new();
            stack.extend(core::mem::take(&mut slot.subdirs));
        }
    }

    fn insert_subtree(&mut self, parent: u32, name: &OsStr, abs: &Path, progress: &Progress, check_partners: &mut HashMap<u128, u64>) -> u32 {
        let root_key = join_rel(&self.slots[parent as usize].rel_key, name);
        let root_id = self.slots.len() as u32;
        self.slots.push(DirRec::empty(root_key.clone(), name.to_os_string(), Some(parent)));
        if self.by_rel.insert(root_key, root_id).is_some() { self.force_full = true; }
        let mut stack = vec![(root_id, abs.to_path_buf())];
        while let Some((sid, cur_abs)) = stack.pop() {
            if progress.cancel.load(Ordering::Relaxed) { break; }
            match list_dir(&cur_abs, progress, false) {
                Ok(Some(listed)) => {
                    let srel = self.slots[sid as usize].rel_key.clone();
                    let mut cids = Vec::with_capacity(listed.dirs.len());
                    for sname in listed.dirs {
                        let crel = join_rel(&srel, &sname);
                        let cid = self.slots.len() as u32;
                        self.slots.push(DirRec::empty(crel.clone(), sname.clone(), Some(sid)));
                        if self.by_rel.insert(crel, cid).is_some() { self.force_full = true; }
                        cids.push(cid);
                        stack.push((cid, cur_abs.join(&sname)));
                    }
                    for f in &listed.big { if let Some(id) = f.identity { check_partners.entry(id).or_insert(f.size); } }
                    let slot = &mut self.slots[sid as usize];
                    slot.big = listed.big;
                    slot.small_files = listed.small_files;
                    slot.small_bytes = listed.small_bytes;
                    slot.subdirs = cids;
                    slot.incomplete = listed.incomplete;
                }
                Ok(None) => break,
                Err(_) => self.slots[sid as usize].incomplete = true,
            }
        }
        root_id
    }
}

static CACHE: OnceLock<Mutex<Option<SlabCache>>> = OnceLock::new();

pub(super) fn scan_snapshot(root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
    if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
    if !is_fixed_drive(root) { return cold_uncached(root, progress, limit); }
    let mut guard = CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cache) = guard.as_mut() {
        if cache.root == root {
            match cache.warm_scan(progress, limit) {
                Ok(Some(snap)) => return Ok(Some(snap)),
                Ok(None) if !cache.force_full => return Ok(None),
                Ok(None) => *guard = None,
                Err(e) => { *guard = None; return Err(e); }
            }
        } else { *guard = None; }
    }
    if progress.cancel.load(Ordering::Relaxed) { return Ok(None); }
    let Ok(watcher) = Watcher::start(root) else { return cold_uncached(root, progress, limit); };
    match SlabCache::cold_build(watcher, root, progress, limit) {
        Ok(Some((cache, snap))) => { *guard = Some(cache); Ok(Some(snap)) }
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    }
}

fn cold_uncached(root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
    Ok(super::scan(root, progress)?.and_then(|tree| {
        let largest = tree.largest_files(limit, &progress.cancel);
        (!progress.cancel.load(Ordering::Relaxed)).then(|| Snapshot { tree: Arc::new(tree), largest })
    }))
}
