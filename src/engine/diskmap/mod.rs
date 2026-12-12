pub mod dups;
pub mod owners;
pub mod treemap;
mod cache;

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::fsx;
use super::lock::LockExt;

pub const NONE: u32 = u32::MAX;
pub const CATS: usize = 8;
const CAT_SPAN: u32 = 256;
const BIG_FILE: u64 = 128 * 1024;
const CHUNK_BITS: u32 = 20;
const CHUNK: usize = 1 << CHUNK_BITS;
const MAX_CHUNKS: usize = 1 << (32 - CHUNK_BITS);

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Dir,
    File,
    Small,
}

#[derive(Clone, Copy)]
pub struct Node {
    pub size: u64,
    pub off: u32,
    pub parent: u32,
    pub first: u32,
    pub count: u32,
    pub files: u32,
    pub cat: u32,
    pub len: u16,
    pub kind: Kind,
}

#[derive(Default)]
pub struct Names {
    chunks: Vec<Vec<u8>>,
    originals: HashMap<u32, OsString>,
}

impl Names {
    fn push(&mut self, s: &str) -> Option<(u32, u16)> {
        let bytes = s.as_bytes();
        let mut len = bytes.len().min(u16::MAX as usize);
        while !s.is_char_boundary(len) {
            len -= 1;
        }
        if self.chunks.last().is_none_or(|c| c.len() + len >= CHUNK) {
            if self.chunks.len() >= MAX_CHUNKS {
                return None;
            }
            self.chunks.push(Vec::with_capacity(CHUNK));
        }
        let ci = self.chunks.len() - 1;
        let chunk = &mut self.chunks[ci];
        let pos = chunk.len();
        chunk.extend_from_slice(&bytes[..len]);
        Some((((ci as u32) << CHUNK_BITS) | pos as u32, len as u16))
    }

    fn get(&self, off: u32, len: u16) -> &str {
        let ci = (off >> CHUNK_BITS) as usize;
        let pos = (off & (CHUNK as u32 - 1)) as usize;
        self.chunks.get(ci).and_then(|c| c.get(pos..pos + len as usize)).and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("")
    }

    fn path_part(&self, node: &Node) -> &OsStr {
        self.originals.get(&node.off).map_or_else(|| OsStr::new(self.get(node.off, node.len)), OsString::as_os_str)
    }

    fn push_os(&mut self, name: OsString) -> Option<(u32, u16)> {
        let display = name.to_string_lossy();
        let key = self.push(&display)?;
        if matches!(display, Cow::Owned(_)) {
            self.originals.insert(key.0, name);
        }
        Some(key)
    }

    fn seal(&mut self) {
        if let Some(last) = self.chunks.last_mut() {
            last.shrink_to_fit();
        }
        self.chunks.shrink_to_fit();
    }
}

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub cancel: AtomicBool,
    incomplete: AtomicBool,
}

pub struct Tree {
    pub nodes: Vec<Node>,
    dir_cats: Vec<[u64; CATS]>,
    names: Names,
    pub root: PathBuf,
    pub incomplete: bool,
}

pub fn category_of(name: &str) -> usize {
    let bytes = name.as_bytes();
    let tail = &bytes[bytes.len().saturating_sub(9)..];
    let Some(dot) = tail.iter().rposition(|&b| b == b'.') else {
        return 7;
    };
    let ext = &tail[dot + 1..];
    if ext.is_empty() {
        return 7;
    }
    let mut buf = [0u8; 8];
    for (dst, &src) in buf.iter_mut().zip(ext.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    match &buf[..ext.len()] {
        b"rs" | b"c" | b"h" | b"cpp" | b"hpp" | b"cs" | b"py" | b"js" | b"ts" | b"tsx" | b"jsx" | b"java" | b"go" | b"json" | b"xml" | b"html" | b"css" | b"pdb" | b"obj" | b"lib" | b"o" | b"class" | b"map" | b"pyc" | b"rlib" | b"rmeta" => 0,
        b"doc" | b"docx" | b"xls" | b"xlsx" | b"ppt" | b"pptx" | b"pdf" | b"txt" | b"md" | b"csv" | b"rtf" | b"odt" | b"epub" | b"log" => 1,
        b"mp3" | b"wav" | b"flac" | b"ogg" | b"m4a" | b"aac" | b"wma" | b"opus" | b"mid" | b"bank" | b"wem" => 2,
        b"zip" | b"rar" | b"7z" | b"gz" | b"tar" | b"xz" | b"bz2" | b"iso" | b"cab" | b"msi" | b"wim" | b"zst" | b"vhd" | b"vhdx" | b"img" => 3,
        b"mp4" | b"mkv" | b"avi" | b"mov" | b"wmv" | b"webm" | b"flv" | b"m4v" | b"ts_" | b"bik" | b"usm" => 4,
        b"jpg" | b"jpeg" | b"png" | b"gif" | b"bmp" | b"webp" | b"tif" | b"tiff" | b"ico" | b"psd" | b"svg" | b"raw" | b"heic" | b"dds" | b"tga" | b"exr" => 5,
        b"exe" | b"dll" | b"sys" | b"ocx" | b"so" | b"dylib" | b"node" | b"ax" | b"scr" | b"drv" | b"mui" | b"winmd" => 6,
        _ => 7,
    }
}

impl Tree {
    pub fn name(&self, n: &Node) -> &str {
        self.names.get(n.off, n.len)
    }

    pub fn name_of(&self, idx: u32) -> &str {
        self.name(&self.nodes[idx as usize])
    }

    pub fn cats(&self, idx: u32) -> [u64; CATS] {
        let n = &self.nodes[idx as usize];
        if n.kind == Kind::Dir && n.cat != NONE {
            return self.dir_cats[n.cat as usize];
        }
        let mut c = [0u64; CATS];
        add_cats(&self.nodes, &self.dir_cats, idx, &mut c);
        c
    }

    pub fn path_of(&self, idx: u32) -> PathBuf {
        let mut parts = Vec::new();
        let mut i = idx;
        while i != NONE && i != 0 {
            let n = &self.nodes[i as usize];
            parts.push(self.names.path_part(n));
            i = n.parent;
        }
        let mut p = self.root.clone();
        for part in parts.iter().rev() {
            p.push(part);
        }
        p
    }

    pub fn children(&self, idx: u32) -> std::ops::Range<u32> {
        let n = &self.nodes[idx as usize];
        n.first..n.first + n.count
    }

    pub fn largest_children(&self, idx: u32, limit: usize) -> Vec<u32> {
        if limit == 0 {
            return Vec::new();
        }
        let children = self.children(idx);
        let quarter = (children.end - children.start) / 4;
        if children.len() > limit.saturating_mul(2)
            && self.nodes[(children.start + quarter) as usize].size < self.nodes[(children.end - quarter - 1) as usize].size
        {
            self.largest_nodes(children.rev(), limit, u32::cmp)
        } else {
            self.largest_nodes(children, limit, u32::cmp)
        }
    }

    pub fn ancestors(&self, idx: u32) -> Vec<u32> {
        let mut v = Vec::new();
        let mut i = idx;
        while i != NONE {
            v.push(i);
            i = self.nodes[i as usize].parent;
        }
        v.reverse();
        v
    }

    pub fn dominant(&self, idx: u32) -> usize {
        let node = &self.nodes[idx as usize];
        if node.kind != Kind::Dir {
            return if node.size == 0 { 7 } else { node.cat as usize };
        }
        let c = self.cats(idx);
        (0..CATS).max_by_key(|&i| c[i]).unwrap_or(7)
    }

    pub fn largest_files(&self, limit: usize, cancel: &AtomicBool) -> Vec<u32> {
        if limit == 0 || cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let files = self.nodes.iter().enumerate().skip(1)
            .take_while(|(i, _)| !i.is_multiple_of(1024) || !cancel.load(Ordering::Relaxed))
            .filter_map(|(i, node)| (node.kind == Kind::File).then_some(i as u32));
        let largest = self.largest_nodes(files, limit, |&left, &right| self.compare_file_paths(left, right));
        if cancel.load(Ordering::Relaxed) { Vec::new() } else { largest }
    }

    fn compare_file_paths(&self, mut left: u32, mut right: u32) -> std::cmp::Ordering {
        while left != right && left != 0 && right != 0 {
            let a = &self.nodes[left as usize];
            let b = &self.nodes[right as usize];
            let order = self.names.path_part(a).cmp(self.names.path_part(b));
            if !order.is_eq() {
                return order;
            }
            left = a.parent;
            right = b.parent;
        }
        left.cmp(&right)
    }

    fn largest_nodes(
        &self,
        mut ids: impl Iterator<Item = u32>,
        limit: usize,
        compare_ties: impl Fn(&u32, &u32) -> std::cmp::Ordering,
    ) -> Vec<u32> {
        let batch = limit.saturating_mul(2).min(self.nodes.len());
        let compare = |left: &u32, right: &u32| {
            self.nodes[*right as usize].size.cmp(&self.nodes[*left as usize].size)
                .then_with(|| compare_ties(left, right))
        };
        let mut kept = Vec::with_capacity(ids.size_hint().1.unwrap_or(batch).min(batch));
        kept.extend(ids.by_ref().take(batch));
        while kept.len() > limit {
            let cutoff = *kept.select_nth_unstable_by(limit - 1, &compare).1;
            kept.truncate(limit);
            kept.extend(ids.by_ref().filter(|id| compare(id, &cutoff).is_lt()).take(batch - limit));
        }
        kept.sort_unstable_by(compare);
        kept
    }
}

struct Task {
    node: u32,
    path: PathBuf,
}

struct Shared<'a> {
    nodes: Mutex<ScanBuffer>,
    queue: Mutex<Vec<Task>>,
    cv: Condvar,
    pending: AtomicUsize,
    progress: &'a Progress,
    root_error: Mutex<Option<io::Error>>,
}

#[derive(Clone)]
struct ListedFile {
    name: OsString,
    size: u64,
    identity: Option<u128>,
}

struct ScanBuffer {
    nodes: Vec<Node>,
    names: Names,
    linked: HashMap<u128, u32>,
    duplicates: bool,
}

impl ScanBuffer {
    fn account_link(&mut self, identity: u128, index: u32, progress: &Progress) {
        let size = self.nodes[index as usize].size;
        let Some(&previous) = self.linked.get(&identity) else {
            self.linked.insert(identity, index);
            progress.bytes.fetch_add(size, Ordering::Relaxed);
            return;
        };
        self.duplicates = true;
        if self.path_parts(index) < self.path_parts(previous) {
            let old = std::mem::replace(&mut self.nodes[previous as usize].size, 0);
            self.linked.insert(identity, index);
            if size > old {
                progress.bytes.fetch_add(size - old, Ordering::Relaxed);
            } else if old > size {
                progress.bytes.fetch_sub(old - size, Ordering::Relaxed);
            }
        } else {
            self.nodes[index as usize].size = 0;
        }
    }

    fn path_parts(&self, mut index: u32) -> Vec<&OsStr> {
        let mut path = Vec::new();
        while index != 0 && index != NONE {
            let node = &self.nodes[index as usize];
            path.push(self.names.path_part(node));
            index = node.parent;
        }
        path.reverse();
        path
    }

    fn finish(self, progress: &Progress) -> Option<(Vec<Node>, Names)> {
        let Self { nodes, mut names, duplicates, .. } = self;
        if !duplicates { return Some((nodes, names)); }

        let mut packed = Vec::with_capacity(nodes.len());
        packed.push(nodes[0]);
        let mut indices = vec![0u32; nodes.len()];
        let mut index = 1;
        for children in nodes[1..].chunk_by(|a, b| a.parent == b.parent) {
            let parent = indices[children[0].parent as usize];
            let first = packed.len() as u32;
            let mut small = None::<Node>;
            let mut extra = 0u32;
            for &source in children {
                if index % 1024 == 0 && progress.cancel.load(Ordering::Relaxed) { return None; }
                if source.kind == Kind::Small {
                    small = Some(source);
                } else if source.kind == Kind::File && source.size == 0 {
                    extra = extra.saturating_add(source.files);
                } else {
                    indices[index] = packed.len() as u32;
                    packed.push(Node { parent, first: 0, count: 0, ..source });
                }
                index += 1;
            }
            if small.is_some() || extra > 0 {
                let mut node = small.unwrap_or_else(|| blank(0, 0, parent, Kind::Small));
                node.parent = parent;
                node.files = node.files.saturating_add(extra);
                if extra > 0 {
                    if let Some((off, len)) = names.push(&small_label(node.files)) {
                        node.off = off;
                        node.len = len;
                    } else {
                        progress.incomplete.store(true, Ordering::Relaxed);
                    }
                }
                packed.push(node);
            }
            let count = packed.len() as u32 - first;
            packed[parent as usize].first = first;
            packed[parent as usize].count = count;
        }
        Some((packed, names))
    }
}

#[derive(Default)]
struct Listing {
    incomplete: bool,
    dirs: Vec<OsString>,
    big: Vec<ListedFile>,
    small_files: u64,
    small_bytes: u64,
}

fn file_size_by_name(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use std::sync::OnceLock;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{PCWSTR, s, w};

    type QueryFileStat = unsafe extern "system" fn(PCWSTR, i32, *mut std::ffi::c_void, u32) -> i32;

    #[repr(C)]
    #[derive(Default)]
    struct FileStat {
        file_id: i64,
        timestamps: [i64; 4],
        allocation: i64,
        end_of_file: i64,
        attributes: u32,
        reparse_tag: u32,
        links: u32,
        effective_access: u32,
    }

    static QUERY: OnceLock<Option<QueryFileStat>> = OnceLock::new();
    let query = QUERY.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("kernel32.dll")).ok()?;
        let address = GetProcAddress(module, s!("GetFileInformationByName"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryFileStat>(address))
    }).as_ref()?;
    if !path.is_absolute() || !matches!(path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return None;
    }
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) { return None; }
    wide.push(0);

    let mut stat = FileStat::default();
    let read = unsafe {
        query(PCWSTR(wide.as_ptr()), 0, (&raw mut stat).cast(), std::mem::size_of::<FileStat>() as u32)
    };
    let unsupported = FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    if read == 0 || stat.attributes & unsupported.0 != 0 || stat.reparse_tag != 0 || stat.links != 1
        || stat.effective_access & FILE_READ_ATTRIBUTES.0 == 0
    {
        return None;
    }
    u64::try_from(stat.end_of_file).ok()
}

fn large_file_info(path: &Path, listed: u64, attributes: u32) -> (u64, Option<u128>) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandle, GetFileInformationByHandleEx};
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 && let Some(size) = file_size_by_name(path) {
        return (size, None);
    }
    let Ok(file) = std::fs::OpenOptions::new().access_mode(0x80).share_mode(7).custom_flags(0x0020_0000).open(path) else { return (listed, None) };
    let handle = HANDLE(file.as_raw_handle());
    let mut standard = FILE_STANDARD_INFO::default();
    if unsafe { GetFileInformationByHandleEx(handle, FileStandardInfo, (&raw mut standard).cast(),
        std::mem::size_of::<FILE_STANDARD_INFO>() as u32) }.is_ok()
        && standard.NumberOfLinks == 1 && standard.EndOfFile >= 0 && !standard.DeletePending && !standard.Directory
    {
        return (standard.EndOfFile as u64, None);
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle, &mut info) }.is_err() { return (listed, None) }
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if size < BIG_FILE || info.nNumberOfLinks <= 1 { return (size, None); }
    let id = ((info.dwVolumeSerialNumber as u128) << 64) | ((info.nFileIndexHigh as u128) << 32) | info.nFileIndexLow as u128;
    (size, Some(id))
}

fn list_dir(path: &Path, progress: &Progress, count_progress: bool) -> io::Result<Option<Listing>> {
    let rd = std::fs::read_dir(path)?;
    let mut l = Listing::default();
    let mut big_bytes = 0u64;
    for entry in rd {
        if progress.cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Ok((entry, md)) = entry.and_then(|entry| entry.metadata().map(|metadata| (entry, metadata))) else {
            l.incomplete = true;
            continue;
        };
        if md.file_type().is_symlink() || (md.is_dir() && fsx::attrs_reparse(md.file_attributes())) {
            continue;
        }
        if md.is_dir() {
            l.dirs.push(entry.file_name());
        } else {
            let attributes = md.file_attributes();
            let mut size = if fsx::attrs_cloud(attributes) { 0 } else { md.len() };
            if size >= BIG_FILE {
                let name = entry.file_name();
                let (measured, identity) = large_file_info(&path.join(&name), size, attributes);
                size = measured;
                if size >= BIG_FILE {
                    l.big.push(ListedFile { name, size, identity });
                    if identity.is_none() { big_bytes = big_bytes.saturating_add(size); }
                    continue;
                }
            }

            l.small_files = l.small_files.saturating_add(1);
            l.small_bytes = l.small_bytes.saturating_add(size);
        }
    }
    if l.incomplete { progress.incomplete.store(true, Ordering::Relaxed); }
    if count_progress {
        progress.files.fetch_add(l.small_files.saturating_add(l.big.len() as u64), Ordering::Relaxed);
        progress.bytes.fetch_add(l.small_bytes.saturating_add(big_bytes), Ordering::Relaxed);
    }
    Ok(Some(l))
}

fn blank(off: u32, len: u16, parent: u32, kind: Kind) -> Node {
    Node { size: 0, off, parent, first: 0, count: 0, files: 0, cat: 0, len, kind }
}

fn small_label(count: u32) -> String {
    if count == 1 { "1 small file".to_string() } else { format!("{} small files", count) }
}

struct FinishTask<'a>(&'a Shared<'a>);

impl Drop for FinishTask<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.progress.cancel.store(true, Ordering::Relaxed);
            let _guard = self.0.queue.locked();
            self.0.cv.notify_all();
        }
        if self.0.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            let _guard = self.0.queue.locked();
            self.0.cv.notify_all();
        }
    }
}

fn work(sh: &Shared) {
    loop {
        let task = {
            let mut q = sh.queue.locked();
            loop {
                if sh.progress.cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(t) = q.pop() {
                    break t;
                }
                if sh.pending.load(Ordering::SeqCst) == 0 {
                    return;
                }
                q = sh.cv.wait_timeout(q, std::time::Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let _finish = FinishTask(sh);
        let listing = match list_dir(&task.path, sh.progress, true) {
            Ok(listing) => listing,
            Err(error) if task.node == 0 => {
                *sh.root_error.locked() = Some(error);
                None
            }
            Err(_) => {
                sh.progress.incomplete.store(true, Ordering::Relaxed);
                None
            }
        };
        let mut next = Vec::new();
        if let Some(l) = listing {
            let add = l.dirs.len().saturating_add(l.big.len()).saturating_add(usize::from(l.small_files > 0));
            let mut guard = sh.nodes.locked();
            if guard.nodes.len().saturating_add(add) < NONE as usize {
                let first = guard.nodes.len() as u32;
                guard.nodes.reserve(add);
                for name in l.dirs {
                    let path = task.path.join(&name);
                    let Some((off, n)) = guard.names.push_os(name) else {
                        sh.progress.incomplete.store(true, Ordering::Relaxed);
                        break;
                    };
                    let node_id = guard.nodes.len() as u32;
                    guard.nodes.push(blank(off, n, task.node, Kind::Dir));
                    next.push(Task { node: node_id, path });
                }
                for ListedFile { name, size, identity } in l.big {
                    let Some((off, n)) = guard.names.push_os(name) else {
                        sh.progress.incomplete.store(true, Ordering::Relaxed);
                        break;
                    };
                    let mut node = blank(off, n, task.node, Kind::File);
                    node.size = size;
                    node.files = 1;
                    let index = guard.nodes.len() as u32;
                    guard.nodes.push(node);
                    if let Some(id) = identity { guard.account_link(id, index, sh.progress); }
                }
                let small_files = l.small_files.min(u64::from(u32::MAX)) as u32;
                if small_files > 0 {
                    if let Some((off, n)) = guard.names.push(&small_label(small_files)) {
                        let mut node = blank(off, n, task.node, Kind::Small);
                        node.size = l.small_bytes;
                        node.files = small_files;
                        guard.nodes.push(node);
                    } else {
                        sh.progress.incomplete.store(true, Ordering::Relaxed);
                    }
                }
                let count = guard.nodes.len() as u32 - first;
                let parent = &mut guard.nodes[task.node as usize];
                parent.first = first;
                parent.count = count;
            } else {
                sh.progress.incomplete.store(true, Ordering::Relaxed);
            }
        }
        if !next.is_empty() {
            sh.pending.fetch_add(next.len(), Ordering::SeqCst);
            sh.queue.locked().extend(next);
            sh.cv.notify_all();
        }
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub tree: Arc<Tree>,
    pub largest: Vec<u32>,
}

pub fn scan_snapshot(root: &Path, progress: &Progress, limit: usize) -> io::Result<Option<Snapshot>> {
    cache::scan_snapshot(root, progress, limit)
}

#[derive(Clone, Copy)]
pub enum Analysis {
    Duplicates,
    Owners,
}

pub enum AnalysisResult {
    Duplicates(dups::Report),
    Owners(owners::Owners),
}

impl Analysis {
    pub fn run(self, tree: &Tree, cancel: &AtomicBool) -> Option<AnalysisResult> {
        match self {
            Self::Duplicates => dups::find(tree, cancel).map(AnalysisResult::Duplicates),
            Self::Owners => owners::build(tree, cancel).map(AnalysisResult::Owners),
        }
    }
}

fn scan(root: &Path, progress: &Progress) -> io::Result<Option<Tree>> {
    if progress.cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut names = Names::default();
    let root_name = root.to_string_lossy();
    let (off, len) = names.push(&root_name).unwrap_or((0, 0));
    let sh = Shared {
        nodes: Mutex::new(ScanBuffer { nodes: vec![blank(off, len, NONE, Kind::Dir)], names,
            linked: HashMap::new(), duplicates: false }),
        queue: Mutex::new(vec![Task { node: 0, path: root.to_path_buf() }]),
        cv: Condvar::new(),
        pending: AtomicUsize::new(1),
        progress,
        root_error: Mutex::new(None),
    };
    let workers = (super::cleaner::worker_count() * 2).min(crate::engine::pool::BULK_WORKERS);
    crate::engine::pool::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                crate::engine::cpu::urgent();
                work(&sh)
            });
        }
    });
    if progress.cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if let Some(error) = sh.root_error.locked().take() {
        return Err(error);
    }
    let Shared { nodes, .. } = sh;
    let buffer = nodes.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut nodes, mut names)) = buffer.finish(progress) else { return Ok(None) };
    nodes.shrink_to_fit();
    names.seal();
    let Some(dir_cats) = summarize(&mut nodes, &names, &progress.cancel) else { return Ok(None) };
    Ok((!progress.cancel.load(Ordering::Relaxed)).then(|| Tree {
        nodes,
        dir_cats,
        names,
        root: root.to_path_buf(),
        incomplete: progress.incomplete.load(Ordering::Relaxed),
    }))
}

fn summarize(nodes: &mut [Node], names: &Names, cancel: &AtomicBool) -> Option<Vec<[u64; CATS]>> {
    let mut cached = 0u32;
    for i in (0..nodes.len()).rev() {
        if i.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = nodes[i];
        let weight = if n.kind == Kind::Dir { n.cat.saturating_add(1) } else { 1 };
        if n.parent != NONE {
            let parent = &mut nodes[n.parent as usize];
            parent.size = parent.size.saturating_add(n.size);
            parent.files = parent.files.saturating_add(n.files);
            parent.cat = parent.cat.saturating_add(weight);
        }
        nodes[i].cat = match n.kind {
            Kind::Dir if i == 0 || weight >= CAT_SPAN => {
                let slot = cached;
                cached += 1;
                slot
            }
            Kind::Dir => NONE,
            Kind::File => category_of(names.get(n.off, n.len)) as u32,
            Kind::Small => 7,
        };
    }
    let mut dir_cats = vec![[0; CATS]; cached as usize];
    for (i, n) in nodes.iter().enumerate().rev() {
        if i.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
            return None;
        }
        if n.kind == Kind::Dir && n.cat != NONE {
            let mut categories = [0; CATS];
            for child in n.first..n.first + n.count {
                if child.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
                    return None;
                }
                add_cats(nodes, &dir_cats, child, &mut categories);
            }
            dir_cats[n.cat as usize] = categories;
        }
    }
    (!cancel.load(Ordering::Relaxed)).then_some(dir_cats)
}

fn add_cats(nodes: &[Node], cached: &[[u64; CATS]], idx: u32, c: &mut [u64; CATS]) {
    let n = &nodes[idx as usize];
    match n.kind {
        Kind::Dir if n.cat != NONE => {
            for (total, &part) in c.iter_mut().zip(&cached[n.cat as usize]) {
                *total = total.saturating_add(part);
            }
        }
        Kind::Dir => {
            for child in n.first..n.first + n.count {
                add_cats(nodes, cached, child, c);
            }
        }
        _ => {
            let total = &mut c[n.cat as usize];
            *total = total.saturating_add(n.size);
        }
    }
}
