use std::fs;
use std::io::{self, Read};
use super::{data, fsx, lock::LockExt, settings, sys};

static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub(super) const FILE: &str = "history.txt";
const MAX_BYTES: u64 = 256 * 1024;

const SHOWN: usize = 200;
const KEPT: usize = 600;

pub struct Entry {
    pub when: String,
    pub kind: String,
    pub a: u64,
    pub b: u64,
    pub c: u64,
}

pub fn record(kind: &str, a: u64, b: u64, c: u64) -> std::io::Result<()> {
    if !settings::history_on() {
        return Ok(());
    }
    let s = sys::now_local();
    let line = format!("{:04}-{:02}-{:02} {:02}:{:02}\t{}\t{}\t{}\t{}\n", s.year, s.month, s.day, s.hour, s.minute, kind, a, b, c);
    let _location = data::use_location();
    append(data::ensure_root()?, &line)
}

fn history_prefix(raw: &[u8]) -> bool {
    let Some((when, fields)) = raw.split_at_checked(16) else { return false };
    (fields.starts_with(b"\tclean\t") || fields.starts_with(b"\tfix\t"))
        && when.iter().zip(b"0000-00-00 00:00").all(|(&b, &m)| if m == b'0' { b.is_ascii_digit() } else { b == m })
}

pub(super) struct Scan {
    pub partial: bool,
    pub recognized: bool,
}

pub(super) fn scan(file: &fs::File, accept: impl FnMut(&[u8], Entry)) -> io::Result<Scan> {
    if fsx::linked_file_identity(file)?.is_some() { return Err(io::Error::other("refused")); }
    fsx::ensure_default_stream(file)?;
    read_rows(file, accept)
}

pub(super) fn read_rows(file: &fs::File, mut accept: impl FnMut(&[u8], Entry)) -> io::Result<Scan> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    let truncated = bytes.len() as u64 > MAX_BYTES;
    let mut result = Scan { partial: truncated, recognized: false };
    if truncated { bytes.truncate(MAX_BYTES as usize); }
    for raw in bytes.split_inclusive(|&b| b == b'\n') {
        if history_prefix(raw) {
            result.recognized = true;
            if (!truncated || raw.ends_with(b"\n")) && let Some(entry) = std::str::from_utf8(raw).ok().and_then(parse) {
                accept(raw, entry);
                continue;
            }
        }
        result.partial = true;
    }
    Ok(result)
}

fn previous(dir: &fsx::PinnedDir) -> io::Result<String> {
    let file = dir.read_file(FILE.as_ref())?;
    let mut text = Vec::new();
    let result = scan(&file, |raw, _| text.extend_from_slice(raw))?;
    if result.partial { return Err(io::Error::other("unrecognized history")); }
    String::from_utf8(text).map_err(io::Error::other)
}

fn append(dir: fsx::PinnedDir, line: &str) -> io::Result<()> {
    let _writer = WRITER.locked();
    let mut text = match previous(&dir) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    if !text.is_empty() && !text.ends_with('\n') { text.push('\n'); }
    text.push_str(line);
    let drop_count = text.lines().count().saturating_sub(KEPT);
    let start = text.split_inclusive('\n').take(drop_count).map(str::len).sum::<usize>();
    dir.replace_file(FILE.as_ref(), &text.as_bytes()[start..])
}

fn parse(line: &str) -> Option<Entry> {
    let mut p = line.split('\t');
    let when = p.next()?.to_string();
    let kind = p.next()?.to_string();
    let a = p.next()?.trim().parse().ok()?;
    let b = p.next()?.trim().parse().ok()?;
    let c = p.next()?.trim().parse().ok()?;
    if p.next().is_some() {
        return None;
    }
    Some(Entry { when, kind, a, b, c })
}

fn read_history(dir: &fsx::PinnedDir) -> io::Result<(Vec<Entry>, u64, bool)> {
    let file = dir.read_file(FILE.as_ref())?;
    let mut entries = Vec::new();
    let partial = scan(&file, |_, entry| entries.push(entry))?.partial;
    let freed = entries.iter().filter(|e| e.kind == "clean").fold(0u64, |total, e| total.saturating_add(e.a));
    entries.reverse();
    entries.truncate(SHOWN);
    Ok((entries, freed, partial))
}

pub fn load() -> (Vec<Entry>, u64, bool) {
    match data::open_root().and_then(|dir| read_history(&dir)) {
        Ok(history) => history,
        Err(error) => (Vec::new(), 0, error.kind() != io::ErrorKind::NotFound),
    }
}

pub fn clear() -> std::io::Result<()> {
    let _location = data::use_location();
    let _writer = WRITER.locked();
    super::ignore_missing(data::open_root().and_then(|dir| {
        if sys::is_admin() && dir.keeps_acls() && !dir.is_private() {
            return Err(io::Error::other("sharedfolder"));
        }
        let file = dir.open_removable_file(FILE.as_ref(), true)?;
        if scan(&file, |_, _| {})?.partial {
            return Err(io::Error::other("unrecognized history"));
        }
        fsx::remove_open_file(file)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_history_keeps_readable_rows_and_blocks_destructive_updates() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("history-partial-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let path = folder.join(FILE);
        let bytes = b"2026-12-19 00:00\tclean\t5\t0\t1\r\ninvalid\n\xff\n2026-12-19 00:01\tclean\t8\t0\t1\n";
        fs::write(&path, bytes)?;
        let dir = fsx::PinnedDir::open(&folder)?;
        let (rows, total, partial) = read_history(&dir)?;
        assert!(partial);
        assert_eq!((rows.len(), rows[0].a, total), (2, 8, 13));
        assert!(previous(&dir).is_err());
        assert!(append(dir, "2026-12-19 00:03\tfix\t1\t1\t0\n").is_err());
        assert_eq!(fs::read(&path)?, bytes);
        fs::remove_file(path)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn history_does_not_recover_a_truncated_counter_or_unrelated_text() -> io::Result<()> {
        let file = std::env::current_exe()?.with_file_name(format!("history-limit-{}", std::process::id()));
        let row = b"2026-12-19 00:01\tclean\t1\t1\t1";
        let mut bytes = vec![b'x'; MAX_BYTES as usize - row.len() - 1];
        bytes.push(b'\n');
        bytes.extend_from_slice(row);
        bytes.extend_from_slice(b"23\n");
        fs::write(&file, bytes)?;
        let scan_file = || scan(&fs::File::open(&file)?, |_, _| panic!());
        let result = scan_file()?;
        assert!(result.recognized && result.partial);
        fs::write(&file, b"2026-12-19 00:01\tclean\t1\tbad\t1\n")?;
        let result = scan_file()?;
        assert!(result.recognized && result.partial);
        fs::write(&file, b"unrelated")?;
        assert!(!scan_file()?.recognized);
        fs::remove_file(file)
    }

    #[test]
    fn failed_replacement_preserves_history_and_retry_keeps_latest_entries() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("history-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let dir = || fsx::PinnedDir::open(&folder);
        let path = folder.join(FILE);
        let line = "2026-12-19 00:00\tclean\t1\t0\t1\n";
        let next = "2026-12-19 00:01\tfix\t2\t2\t0\n";
        fs::write(&path, line.repeat(KEPT))?;
        let held = dir()?.read_file(FILE.as_ref())?;
        assert!(append(dir()?, next).is_err());
        assert_eq!(fs::read_to_string(&path)?, line.repeat(KEPT));
        drop(held);
        append(dir()?, next)?;
        assert_eq!(fs::read_to_string(&path)?, line.repeat(KEPT - 1) + next);
        fs::write(&path, b"personal")?;
        assert!(append(dir()?, next).is_err());
        assert_eq!(fs::read(&path)?, b"personal");
        fs::remove_file(path)?;
        fs::remove_dir(folder)
    }
}
