use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use super::super::lock::LockExt;
use super::{Kind, ListedFile, Names, NONE, Progress, ScanBuffer, Snapshot, Tree, blank, large_file_info, list_dir, small_label, summarize};

const DRIVE_FIXED: u32 = 3;
const INVALID_HANDLE_VALUE: isize = -1;
const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_SHARE_ALL: u32 = 7;
const OPEN_EXISTING: u32 = 3;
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

#[repr(C)]
struct FileNotifyInformation {
    next_entry_offset: u32,
    action: u32,
    file_name_length: u32,
    file_name: [u16; 1],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *const core::ffi::c_void, disp: u32, flags: u32, tmpl: isize) -> isize;
    fn CreateEventW(sec: *const core::ffi::c_void, manual: i32, init: i32, name: *const u16) -> isize;
    fn SetEvent(h: isize) -> i32;
    fn ResetEvent(h: isize) -> i32;
    fn CloseHandle(h: isize) -> i32;
    fn CancelIoEx(h: isize, ov: *const Overlapped) -> i32;
    fn ReadDirectoryChangesW(h: isize, buf: *mut u8, len: u32, subtree: i32, filter: u32, ret: *mut u32, ov: *mut Overlapped, comp: *const core::ffi::c_void) -> i32;
    fn GetOverlappedResult(h: isize, ov: *mut Overlapped, ret: *mut u32, wait: i32) -> i32;
    fn WaitForMultipleObjects(count: u32, handles: *const isize, wait_all: i32, ms: u32) -> u32;
    fn GetLastError() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
}

fn wide_null(p: &Path) -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() }

fn fold_utf16(raw: &[u16]) -> Vec<u16> {
    let sep = b'\\' as u16;
    let slice = &raw[raw.iter().position(|&c| c != sep).unwrap_or(raw.len())..raw.iter().rposition(|&c| c != sep).map_or(0, |p| p + 1)];
    if slice.is_empty() { return Vec::new(); }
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
fn norm_root_key(root: &Path) -> Vec<u16> { fold_os(norm_abs(root).as_os_str()) }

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

struct WatchState { overflow: bool, events: Vec<Vec<u16>> }

struct Watcher { stop_ev: isize, stop: Arc<AtomicBool>, state: Arc<Mutex<WatchState>>, join: Option<JoinHandle<()>> }

impl Watcher {
    fn start(root: &Path) -> io::Result<Self> {
        let dir_h = unsafe { CreateFileW(wide_null(root).as_ptr(), FILE_LIST_DIRECTORY, FILE_SHARE_ALL, core::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED, 0) };
        if dir_h == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
        let (io_ev, stop_ev) = unsafe { (CreateEventW(core::ptr::null(), 1, 0, core::ptr::null()), CreateEventW(core::ptr::null(), 1, 0, core::ptr::null())) };
        if io_ev == 0 || stop_ev == 0 {
            for h in [io_ev, stop_ev, dir_h] { if h != 0 { unsafe { CloseHandle(h) }; } }
            return Err(io::Error::last_os_error());
        }
        let (stop, state) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(WatchState { overflow: false, events: Vec::new() })));
        let (stop_c, state_c) = (stop.clone(), state.clone());
        let join = thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: io_ev };
            let handles = [stop_ev, io_ev];
            while !stop_c.load(Ordering::Relaxed) {
                unsafe { ResetEvent(io_ev) };
                let mut bytes = 0u32;
                let ok = unsafe { ReadDirectoryChangesW(dir_h, buf.as_mut_ptr(), buf.len() as u32, 1, WATCH_FILTER, &mut bytes, &mut ov, core::ptr::null()) };
                if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                    if !stop_c.load(Ordering::Relaxed) { state_c.lock().unwrap().overflow = true; }
                    break;
                }
                let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, u32::MAX) };
                if wait == WAIT_OBJECT_0 || stop_c.load(Ordering::Relaxed) {
                    unsafe { CancelIoEx(dir_h, &ov); let _ = GetOverlappedResult(dir_h, &mut ov, &mut bytes, 1); }
                    break;
                }
                if wait != WAIT_OBJECT_0 + 1 || unsafe { GetOverlappedResult(dir_h, &mut ov, &mut bytes, 0) } == 0 {
                    if !stop_c.load(Ordering::Relaxed) { state_c.lock().unwrap().overflow = true; }
                    break;
                }
                let mut st = state_c.lock().unwrap();
                if bytes == 0 { st.overflow = true; continue; }
                let mut off = 0usize;
                while off < bytes as usize {
                    let info = unsafe { &*(buf.as_ptr().add(off) as *const FileNotifyInformation) };
                    let slice = unsafe { core::slice::from_raw_parts(info.file_name.as_ptr(), (info.file_name_length as usize) / 2) };
                    st.events.push(fold_utf16(slice));
                    if info.next_entry_offset == 0 { break; }
                    off += info.next_entry_offset as usize;
                }
            }
            for h in [io_ev, stop_ev, dir_h] { unsafe { CloseHandle(h) }; }
        });
        Ok(Self { stop_ev, stop, state, join: Some(join) })
    }

    fn drain(&self) -> (bool, Vec<Vec<u16>>) {
        let mut st = self.state.lock().unwrap();
        let ov = core::mem::replace(&mut st.overflow, false);
        (ov, core::mem::take(&mut st.events))
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        unsafe { SetEvent(self.stop_ev); }
        if let Some(j) = self.join.take() { let _ = j.join(); }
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
        if std::thread::panicking() || self.0.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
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
        let listing = match list_dir(&path, sh.progress) {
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
    root_key: Vec<u16>,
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
        let mut cache = Self { root: root.to_path_buf(), root_key: norm_root_key(root), slots, by_rel, watcher, last_snap: None, force_full: false };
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
        std::fs::metadata(&self.root)?;
        let (ov, evs) = self.watcher.drain();
        if ov || self.slots.len().saturating_sub(self.by_rel.len()) > self.by_rel.len() {
            self.force_full = true;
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
        for norm in evs {
            if self.by_rel.contains_key(&norm) { dirty.insert(norm.clone()); }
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
            let list_prog = Progress::default();
            let listed = match list_dir(&abs, &list_prog) {
                Ok(Some(l)) => l,
                Ok(None) => { self.force_full = true; return Ok(None); }
                Err(_) if !abs.exists() => {
                    for (id, _) in old_ids { affected_ids.insert(id); }
                    self.mark_dead_subtree(sid, &mut affected_ids);
                    continue;
                }
                Err(_) => { self.slots[sid as usize].incomplete = true; continue; }
            };
            let existing_subs: HashMap<OsString, u32> = self.slots[sid as usize].subdirs.iter()
                .filter(|&&cid| self.slots[cid as usize].alive).map(|&cid| (self.slots[cid as usize].name.clone(), cid)).collect();
            let new_set: HashSet<&OsStr> = listed.dirs.iter().map(|s| s.as_os_str()).collect();
            for (ename, &cid) in &existing_subs {
                if !new_set.contains(ename.as_os_str()) { self.mark_dead_subtree(cid, &mut affected_ids); }
            }
            let mut new_children = Vec::with_capacity(listed.dirs.len());
            for sname in listed.dirs {
                let cid = if let Some(&cid) = existing_subs.get(&sname) { cid }
                else {
                    let cid = self.insert_subtree(sid, &sname, &abs.join(&sname), progress, &mut check_partners);
                    if progress.cancel.load(Ordering::Relaxed) { self.force_full = true; return Ok(None); }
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
            slot.incomplete = list_prog.incomplete.load(Ordering::Relaxed);
        }
        if !affected_ids.is_empty() {
            for sid in 0..self.slots.len() {
                if self.slots[sid].alive && self.slots[sid].big.iter().any(|f| f.identity.is_some_and(|id| affected_ids.contains(&id)))
                    && visited.insert(self.slots[sid].rel_key.clone())
                {
                    let abs = self.slot_abs_path(sid as u32);
                    let list_prog = Progress::default();
                    if let Ok(Some(l)) = list_dir(&abs, &list_prog) {
                        self.slots[sid].big = l.big;
                        self.slots[sid].small_files = l.small_files;
                        self.slots[sid].small_bytes = l.small_bytes;
                        self.slots[sid].incomplete = list_prog.incomplete.load(Ordering::Relaxed);
                    }
                }
            }
        }
        for (id, sz) in check_partners {
            let mut seen = 0usize;
            for slot in &self.slots {
                if slot.alive { seen += slot.big.iter().filter(|f| f.identity == Some(id)).count(); }
                if seen >= 2 { break; }
            }
            if seen < 2 {
                for sid in 0..self.slots.len() {
                    if !self.slots[sid].alive || !self.slots[sid].big.iter().any(|f| f.size == sz && f.identity.is_none()) { continue; }
                    let abs = self.slot_abs_path(sid as u32);
                    for f in &mut self.slots[sid].big {
                        if f.size == sz && f.identity.is_none() {
                            let (measured, ident) = large_file_info(&abs.join(&f.name), f.size, 0);
                            if ident == Some(id) { f.size = measured; f.identity = ident; }
                        }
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
            for f in &slot.big { if let Some(fid) = f.identity { affected_ids.insert(fid); } }
            self.by_rel.remove(&slot.rel_key);
            stack.extend(core::mem::take(&mut slot.subdirs));
        }
    }

    fn insert_subtree(&mut self, parent: u32, name: &OsStr, abs: &Path, progress: &Progress, check_partners: &mut HashMap<u128, u64>) -> u32 {
        let root_key = join_rel(&self.slots[parent as usize].rel_key, name);
        let root_id = self.slots.len() as u32;
        self.slots.push(DirRec::empty(root_key.clone(), name.to_os_string(), Some(parent)));
        self.by_rel.insert(root_key, root_id);
        let mut stack = vec![(root_id, abs.to_path_buf())];
        while let Some((sid, cur_abs)) = stack.pop() {
            if progress.cancel.load(Ordering::Relaxed) { break; }
            let list_prog = Progress::default();
            match list_dir(&cur_abs, &list_prog) {
                Ok(Some(listed)) => {
                    let srel = self.slots[sid as usize].rel_key.clone();
                    let mut cids = Vec::with_capacity(listed.dirs.len());
                    for sname in listed.dirs {
                        let crel = join_rel(&srel, &sname);
                        let cid = self.slots.len() as u32;
                        self.slots.push(DirRec::empty(crel.clone(), sname.clone(), Some(sid)));
                        self.by_rel.insert(crel, cid);
                        cids.push(cid);
                        stack.push((cid, cur_abs.join(&sname)));
                    }
                    for f in &listed.big { if let Some(id) = f.identity { check_partners.entry(id).or_insert(f.size); } }
                    let slot = &mut self.slots[sid as usize];
                    slot.big = listed.big;
                    slot.small_files = listed.small_files;
                    slot.small_bytes = listed.small_bytes;
                    slot.subdirs = cids;
                    slot.incomplete = list_prog.incomplete.load(Ordering::Relaxed);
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
    let key = norm_root_key(root);
    let mut guard = CACHE.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cache) = guard.as_mut() {
        if cache.root_key == key {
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
