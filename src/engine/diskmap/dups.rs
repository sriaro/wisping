use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::Hash;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

use crate::engine::lock::LockExt;
use super::{Kind, NONE, Tree};
use crate::engine::fsx;

const MIN_SIZE: u64 = 1024 * 1024;
const EDGE: usize = 64 * 1024;
const CHUNK: usize = 1024 * 1024;

pub struct Group {
    pub size: u64,
    pub members: Vec<u32>,
}

impl Group {
    pub fn wasted(&self) -> u64 {
        self.size.saturating_mul(self.members.len().saturating_sub(1) as u64)
    }
}

pub struct Report {
    pub groups: Vec<Group>,
    pub incomplete: bool,
}

fn open(path: &std::path::Path, size: u64) -> Option<(File, u128)> {
    let file = fsx::open_plain(path).ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).ok()? };
    let actual_size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if actual_size != size || fsx::attrs_cloud(info.dwFileAttributes) || fsx::attrs_reparse(info.dwFileAttributes) {
        return None;
    }
    let id = ((info.dwVolumeSerialNumber as u128) << 64) | ((info.nFileIndexHigh as u128) << 32) | info.nFileIndexLow as u128;
    Some((file, id))
}

type Digest = [u8; 32];

fn partial_hash(f: &mut File, size: u64, cancel: &AtomicBool, buf: &mut [u8]) -> Option<Digest> {
    let edge = &mut buf[..EDGE];
    let mut h = blake3::Hasher::new();
    h.update(&size.to_le_bytes());
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    f.read_exact(edge).ok()?;
    h.update(edge);
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    f.seek(SeekFrom::Start(size.saturating_sub(EDGE as u64))).ok()?;
    f.read_exact(edge).ok()?;
    h.update(edge);
    Some(*h.finalize().as_bytes())
}

fn written(f: &File) -> Option<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).ok()? };
    Some((u64::from(info.ftLastWriteTime.dwHighDateTime) << 32) | u64::from(info.ftLastWriteTime.dwLowDateTime))
}

fn full_hash(f: &mut File, mut remaining: u64, cancel: &AtomicBool, buf: &mut [u8]) -> Option<Digest> {
    let before = written(f)?;
    let mut h = blake3::Hasher::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = f.read(buf).ok()?;
        if n == 0 {
            return (remaining == 0 && written(f) == Some(before)).then(|| *h.finalize().as_bytes());
        }
        remaining = remaining.checked_sub(n as u64)?;
        h.update(&buf[..n]);
    }
}

fn repeated<K: Copy + Eq + Hash>(values: impl Iterator<Item = (K, u32)>) -> Vec<(K, Vec<u32>)> {
    let mut seen = HashMap::new();
    let mut groups: Vec<(K, Vec<u32>)> = Vec::new();
    for (key, id) in values {
        let (first, group) = seen.entry(key).or_insert((id, NONE));
        if *group != NONE {
            groups[*group as usize].1.push(id);
        } else if *first != id {
            *group = groups.len() as u32;
            groups.push((key, vec![*first, id]));
        }
    }
    groups
}

fn split(tree: &Tree, ids: &[u32], size: u64, cancel: &AtomicBool, incomplete: &AtomicBool, mut hash: impl FnMut(&mut File) -> Option<Digest>) -> Vec<(Digest, Vec<u32>)> {
    let mut linked = HashSet::new();
    repeated(ids.iter().take_while(|_| !cancel.load(Ordering::Relaxed)).filter_map(|&node| {
        let Some((mut file, id)) = open(&tree.path_of(node), size) else {
            incomplete.store(true, Ordering::Relaxed);
            return None;
        };
        if id != 0 && linked.contains(&id) {
            return None;
        }
        let Some(digest) = hash(&mut file) else {
            incomplete.store(true, Ordering::Relaxed);
            return None;
        };
        if id != 0 {
            linked.insert(id);
        }
        Some((digest, node))
    }))
}

pub fn find(tree: &Tree, cancel: &AtomicBool) -> Option<Report> {
    let mut candidates = repeated(tree.nodes.iter().enumerate()
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .filter_map(|(i, n)| (n.kind == Kind::File && n.size >= MIN_SIZE).then_some((n.size, i as u32))));
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if candidates.is_empty() {
        return Some(Report { groups: Vec::new(), incomplete: tree.incomplete });
    }
    let incomplete = AtomicBool::new(tree.incomplete);
    candidates.sort_by_key(|(s, v)| std::cmp::Reverse(s.saturating_mul(v.len() as u64)));
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::new());
    let workers = crate::engine::cpu::compute_threads().div_ceil(2).min(candidates.len());
    crate::engine::pool::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                crate::engine::cpu::urgent();
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k >= candidates.len() || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let (size, ids) = &candidates[k];
                    for (_, part) in split(tree, ids, *size, cancel, &incomplete, |f| partial_hash(f, *size, cancel, &mut buf)) {
                        let groups = split(tree, &part, *size, cancel, &incomplete, |f| full_hash(f, *size, cancel, &mut buf));
                        out.locked().extend(groups.into_iter().map(|(_, members)| Group { size: *size, members }));
                    }
                }
            });
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut groups = out.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    groups.sort_unstable_by_key(|g| (std::cmp::Reverse(g.wasted()), g.members[0]));
    (!cancel.load(Ordering::Relaxed)).then(|| Report { groups, incomplete: incomplete.into_inner() })
}
