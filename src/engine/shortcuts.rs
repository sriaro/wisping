use std::fs;
use std::io;
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::core::PCWSTR;

use super::fsx;

const HEADER: usize = 0x4C;
const CLSID: [u8; 16] = [0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46];
const HAS_ID_LIST: u32 = 0x01;
const HAS_LINK_INFO: u32 = 0x02;
const STRINGS: [u32; 5] = [0x04, 0x08, 0x10, 0x20, 0x40];
const HAS_RELATIVE_PATH: u32 = 0x08;
const IS_UNICODE: u32 = 0x80;
const LOCAL_PATH: u32 = 0x01;
const ENV_BLOCK: u32 = 0xA000_0001;
const DARWIN_BLOCK: u32 = 0xA000_0006;
const ENV_BLOCK_SIZE: usize = 0x314;
const DRIVE_FIXED: u32 = 3;
const MAX_LINK: u64 = 1 << 20;

struct Link {
    env: Option<String>,
    info: Option<(String, bool)>,
    relative: Option<String>,
    relative_unicode: bool,
    darwin: bool,
    uncertain: bool,
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(*b.get(at..)?.first_chunk()?) as usize)
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*b.get(at..)?.first_chunk()?))
}

fn until_nul(bytes: &[u8]) -> Option<&[u8]> {
    Some(&bytes[..bytes.iter().position(|&b| b == 0)?])
}

fn narrow(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) { return None; }
    if bytes.is_ascii() {
        return String::from_utf8(bytes.to_vec()).ok();
    }
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(8);
    let need = unsafe { MultiByteToWideChar(CP_ACP, flags, bytes, None) };
    if need <= 0 {
        return None;
    }
    let mut wide = vec![0u16; need as usize];
    let got = unsafe { MultiByteToWideChar(CP_ACP, flags, bytes, Some(&mut wide)) };
    if got != need { return None; }
    String::from_utf16(&wide).ok()
}

fn wide(bytes: &[u8]) -> Option<String> {
    let (pairs, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() || pairs.contains(&[0, 0]) { return None; }
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    String::from_utf16(&units).ok()
}

fn wide_nul(bytes: &[u8]) -> Option<String> {
    let end = bytes.as_chunks::<2>().0.iter().position(|pair| *pair == [0, 0])?;
    wide(&bytes[..end * 2])
}

fn info_path(info: &[u8]) -> Option<(String, bool)> {
    let head = u32_at(info, 4)? as usize;
    if (head != 0x1c && head < 0x24) || head > info.len() || u32_at(info, 8)? != LOCAL_PATH {
        return None;
    }
    let field = |n: usize| {
        let off = u32_at(info, n)? as usize;
        (off >= head && off < info.len()).then(|| &info[off..])
    };
    if head >= 0x24 && (u32_at(info, 28)? != 0 || u32_at(info, 32)? != 0) {
        let base = wide_nul(field(28)?)?;
        let suffix = wide_nul(field(32)?)?;
        return (!base.is_empty()).then(|| (base + &suffix, true));
    }
    let base = until_nul(field(16)?)?;
    let suffix = until_nul(field(24)?)?;
    if base.is_empty() { return None; }
    Some((narrow(base)? + &narrow(suffix)?, base.is_ascii() && suffix.is_ascii()))
}

fn parse(data: &[u8]) -> Option<Link> {
    if data.len() < HEADER || u32_at(data, 0)? != HEADER as u32 || data[4..20] != CLSID {
        return None;
    }
    let flags = u32_at(data, 20)?;
    let mut at = HEADER;
    if flags & HAS_ID_LIST != 0 {
        at = at.checked_add(2)?.checked_add(u16_at(data, at)?)?;
    }
    let mut link = Link { env: None, info: None, relative: None, relative_unicode: false, darwin: false, uncertain: false };
    if flags & HAS_LINK_INFO != 0 {
        let size = u32_at(data, at)? as usize;
        let end = at.checked_add(size)?;
        link.info = info_path(data.get(at..end)?);
        link.uncertain |= link.info.as_ref().is_none_or(|(_, exact)| !exact);
        at = end;
    }
    let unicode = flags & IS_UNICODE != 0;
    link.relative_unicode = unicode;
    for bit in STRINGS {
        if flags & bit == 0 {
            continue;
        }
        let count = u16_at(data, at)?.checked_mul(if unicode { 2 } else { 1 })?;
        let start = at.checked_add(2)?;
        let end = start.checked_add(count)?;
        let bytes = data.get(start..end)?;
        if bit == HAS_RELATIVE_PATH {
            link.relative = Some(if unicode { wide(bytes)? } else { narrow(bytes)? });
            link.uncertain |= count == 0 || (!unicode && !bytes.is_ascii());
        }
        at = end;
    }
    let mut extra = data.get(at..)?;
    while !extra.is_empty() {
        let size = u32_at(extra, 0)? as usize;
        if size < 4 {
            link.uncertain |= extra[4..].iter().any(|&byte| byte != 0);
            break;
        }
        let (block, rest) = extra.split_at_checked(size)?;
        let sig = u32_at(block, 4)?;
        if sig == DARWIN_BLOCK { link.darwin = true; }
        if sig == ENV_BLOCK {
            if size != ENV_BLOCK_SIZE || link.env.is_some() { return None; }
            let mut env = wide_nul(&block[268..788])?;
            if env.is_empty() {
                let raw = until_nul(&block[8..268])?;
                link.uncertain |= !raw.is_ascii();
                env = narrow(raw)?;
            }
            if env.is_empty() { return None; }
            link.env = Some(env);
        }
        extra = rest;
    }
    Some(link)
}

fn reparse_ancestor(target: &Path) -> bool {
    let mut chain: Vec<&Path> = target.ancestors().skip(1).take_while(|a| a.parent().is_some()).collect();
    chain.reverse();
    chain.into_iter().any(|a| fs::symlink_metadata(a).is_ok_and(|m| fsx::attrs_reparse(m.file_attributes())))
}

fn missing(target: &Path) -> bool {
    let text = target.to_string_lossy();
    let b = text.as_bytes();
    if b.len() <= 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || !matches!(b[2], b'\\' | b'/') || text.contains('%') {
        return false;
    }
    let root = [b[0] as u16, b':' as u16, b'\\' as u16, 0];
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
        return false;
    }
    if reparse_ancestor(target) {
        return false;
    }
    matches!(fs::symlink_metadata(target), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn link_targets(link: Link, dir: &Path) -> (Vec<(PathBuf, bool)>, bool) {
    let mut out = Vec::new();
    let mut certain = !link.uncertain;
    if let Some(env) = link.env {
        let full = fsx::expand_env(&env);
        if full.is_empty() || full.contains('%') {
            certain = false;
        } else {
            out.push((PathBuf::from(full), true));
        }
    }
    if let Some((path, exact)) = link.info {
        out.push((PathBuf::from(path), exact));
    }
    if let Some(rel) = link.relative {
        match fsx::absolute(&dir.join(rel)) {
            Some(full) => out.push((full, link.relative_unicode)),
            None => certain = false,
        }
    }
    (out, certain)
}

fn read_link_bytes(file: &fs::File) -> Option<Vec<u8>> {
    let meta = file.metadata().ok()?;
    if meta.len() > MAX_LINK {
        return None;
    }
    let mut data = Vec::new();
    if file.take(MAX_LINK + 1).read_to_end(&mut data).is_err() || data.len() as u64 > MAX_LINK {
        return None;
    }
    Some(data)
}

pub fn file_targets(link: &Path) -> Vec<PathBuf> {
    let Some(dir) = link.parent() else { return Vec::new() };
    let Some(data) = fsx::open_plain(link).ok().and_then(|file| read_link_bytes(&file)) else { return Vec::new() };
    let Some(link) = parse(&data) else { return Vec::new() };
    link_targets(link, dir).0.into_iter().map(|(path, _)| path).collect()
}

pub fn broken(link: &Path) -> bool {
    fsx::open_plain(link).is_ok_and(|file| broken_open(link, &file))
}

pub(super) fn broken_open(link: &Path, file: &fs::File) -> bool {
    if link.ancestors().any(|a| a.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Startup"))) {
        return false;
    }
    let Some(dir) = link.parent() else { return false };
    let Some(data) = read_link_bytes(file) else { return false };
    let Some(parsed) = parse(&data) else { return false };
    if parsed.darwin {
        return false;
    }
    let (found, certain) = link_targets(parsed, dir);
    certain && found.iter().any(|(_, exact)| *exact) && found.iter().all(|(p, _)| missing(p))
}
