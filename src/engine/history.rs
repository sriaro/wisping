use super::{data, fsx, settings, sys};

const SHOWN: usize = 200;
const KEPT: usize = 600;

pub struct Entry {
    pub when: String,
    pub kind: String,
    pub a: u64,
    pub b: u64,
    pub c: u64,
}

pub fn record(kind: &str, a: u64, b: u64, c: u64) {
    if !settings::history_on() {
        return;
    }
    let s = sys::now_local();
    let line = format!("{:04}-{:02}-{:02} {:02}:{:02}\t{}\t{}\t{}\t{}\n", s.year, s.month, s.day, s.hour, s.minute, kind, a, b, c);
    let _location = data::use_location();
    let root = data::ensure_root();
    let _ = fsx::PinnedDir::create(&root).and_then(|dir| dir.append_lines("history.txt".as_ref(), &line, KEPT));
}

pub fn parse(line: &str) -> Option<Entry> {
    let mut p = line.split('\t');
    let when = p.next()?.to_string();
    let kind = p.next()?.to_string();
    let a = p.next()?.trim().parse().ok()?;
    let b = p.next()?.trim().parse().ok()?;
    let c = p.next()?.trim().parse().ok()?;
    if when.is_empty() || kind.is_empty() {
        return None;
    }
    Some(Entry { when, kind, a, b, c })
}

pub fn load() -> (Vec<Entry>, u64) {
    let mut v: Vec<Entry> = data::read_text(&data::root().join("history.txt"), 256 * 1024).map(|t| t.lines().filter_map(parse).collect()).unwrap_or_default();
    let freed = v.iter().filter(|e| e.kind == "clean").fold(0u64, |total, e| total.saturating_add(e.a));
    v.reverse();
    v.truncate(SHOWN);
    (v, freed)
}

pub fn clear() -> std::io::Result<()> {
    let _location = data::use_location();
    data::ignore_missing(fsx::PinnedDir::open(&data::root()).and_then(|dir| dir.remove_file("history.txt".as_ref())))
}
