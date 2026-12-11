use std::fmt::Write;
use std::io;
use std::sync::{Mutex, OnceLock};

use super::{cleaner, data, fsx};
use super::lock::LockExt;

pub(super) const FILE: &str = "settings.ini";
pub(super) const MAX_BYTES: u64 = 512 * 1024;
const FORMAT: &str = "wisping-settings-1";
const LEGACY_BYTES: u64 = 64 * 1024;

#[derive(Default)]
pub(super) struct Settings {
    log: bool,
    reports_disabled: bool,
    backups_disabled: bool,
    remember: bool,
    restore_point: bool,
    low_disk: bool,
    history: bool,
    include_recent: bool,
    theme: Option<bool>,
    window: Option<WindowState>,
    clean: Option<Vec<String>>,
}

fn current() -> &'static Mutex<Settings> {
    static SETTINGS: OnceLock<Mutex<Settings>> = OnceLock::new();
    SETTINGS.get_or_init(|| Mutex::new(Settings::default()))
}

fn update(change: impl FnOnce(&mut Settings)) {
    let mut settings = current().locked();
    change(&mut settings);
    data::save_settings_later(settings.encode());
}

macro_rules! boolean_settings {
    ($($field:ident, $get:ident $(, $set:ident)?;)+) => {
        $(
            pub fn $get() -> bool { current().locked().$field }

            $(
                pub fn $set(on: bool) { update(|settings| settings.$field = on); }
            )?
        )+
    };
}

boolean_settings! {
    log, log_on, set_log;
    remember, remember_on;
    restore_point, restore_point_on, set_restore_point;
    low_disk, low_disk_on, set_low_disk;
    history, history_on, set_history;
}

fn remembered<T>(f: impl FnOnce(&Settings) -> Option<T>) -> Option<T> {
    let settings = current().locked();
    settings.remember.then(|| f(&settings)).flatten()
}

pub fn reports_on() -> bool { !current().locked().reports_disabled }

pub fn set_reports(on: bool) { update(|settings| settings.reports_disabled = !on); }

pub fn backups_on() -> bool { !current().locked().backups_disabled }

pub fn set_backups(on: bool) { update(|settings| settings.backups_disabled = !on); }

pub(super) fn try_log_on() -> bool {
    current().try_lock().is_ok_and(|settings| settings.log)
}

#[derive(Clone, Copy)]
pub struct WindowState {
    pub page: i32,
    pub width: i32,
    pub height: i32,
}

fn flag(text: &str, key: &str) -> Option<bool> {
    match text_value(text, key)? { "0" => Some(false), "1" => Some(true), _ => None }
}

fn text_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == key).map(|(_, v)| v.trim())
}

pub(super) fn recognized(text: &str) -> bool {
    text_value(text, "format") == Some(FORMAT)
}

impl Settings {
    fn flags(text: &str) -> Self {
        Self {
            log: flag(text, "log") == Some(true),
            reports_disabled: flag(text, "reports") == Some(false),
            backups_disabled: flag(text, "backups") == Some(false),
            remember: flag(text, "remember") == Some(true),
            restore_point: flag(text, "restorepoint") == Some(true),
            low_disk: flag(text, "lowdisk") == Some(true),
            history: flag(text, "history") == Some(true),
            ..Self::default()
        }
    }

    fn decode(text: &str) -> Option<Self> {
        if !recognized(text) || text.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim) != Some("complete=1") {
            return None;
        }
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let valid = match key.trim() {
                "log" | "reports" | "backups" | "remember" | "restorepoint" | "lowdisk" | "history" => matches!(value.trim(), "0" | "1"),
                "keep_recent" => matches!(value.trim(), "all" | "recent"),
                _ => true,
            };
            if !valid { return None; }
        }
        let mut s = Self::flags(text);
        s.include_recent = text_value(text, "keep_recent") == Some("all");
        if s.remember {
            s.theme = text_value(text, "theme").map(|v| v == "dark");
            s.window = parse_state(text);
            let mut entries = text.lines().filter_map(|l| l.split_once('=')).filter(|(k, _)| k.trim() == "clean").map(|(_, v)| v.trim()).peekable();
            if entries.peek().is_some() { s.clean = Some(entries.filter(|id| !id.is_empty()).map(str::to_owned).collect()); }
        }
        Some(s)
    }

    fn encode(&self) -> Vec<u8> {
        let mut text = format!("format={FORMAT}\r\n");
        for (k, v) in [("log", self.log), ("reports", !self.reports_disabled), ("backups", !self.backups_disabled), ("remember", self.remember),
            ("restorepoint", self.restore_point), ("lowdisk", self.low_disk), ("history", self.history)] {
            let _ = write!(text, "{k}={}\r\n", u8::from(v));
        }
        let keep = if self.include_recent { "all" } else { "recent" };
        let _ = write!(text, "keep_recent={keep}\r\n");
        if let Some(dark) = self.theme { let _ = write!(text, "theme={}\r\n", if dark { "dark" } else { "light" }); }
        if let Some(s) = self.window { let _ = write!(text, "page={}\r\nwidth={}\r\nheight={}\r\n", s.page, s.width, s.height); }
        if let Some(ids) = &self.clean {
            if ids.is_empty() { text.push_str("clean=\r\n"); }
            for id in ids { let _ = write!(text, "clean={id}\r\n"); }
        }
        text.push_str("complete=1\r\n");
        text.into_bytes()
    }

    fn legacy(directory: &fsx::PinnedDir) -> (Self, io::Result<bool>) {
        let mut present = Ok(false);
        let mut read = |name: &str| match data::read_file_text(directory, name.as_ref(), LEGACY_BYTES) {
            Ok(text) => { if present.is_ok() { present = Ok(true); } Some(text) }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => { present = Err(error); None }
        };
        let mut s = Self::flags(&read("settings.txt").unwrap_or_default());
        s.include_recent = read("keep-recent.txt").is_some_and(|t| t.trim() == "all");
        if s.remember {
            s.theme = read("theme.txt").map(|t| t.trim() == "dark");
            s.window = read("state.txt").and_then(|t| parse_state(&t));
            s.clean = read("clean.txt").map(|t| t.lines().map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned).collect());
        }
        (s, present)
    }

    fn snapshot(directory: &fsx::PinnedDir) -> io::Result<Option<Self>> {
        match data::read_file_text(directory, FILE.as_ref(), MAX_BYTES) {
            Ok(text) => Self::decode(&text).map(Some).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid settings file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn for_location(directory: &fsx::PinnedDir) -> io::Result<Option<Self>> {
        if let Some(settings) = Self::snapshot(directory)? { return Ok(Some(settings)); }
        let (settings, present) = Self::legacy(directory);
        Ok(present?.then_some(settings))
    }

    pub(super) fn activate(self, commit: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut settings = current().locked();
        commit()?;
        cleaner::set_keep_recent(!self.include_recent);
        *settings = self;
        Ok(())
    }
}

pub fn load() -> io::Result<()> {
    let _location = data::use_location();
    let (loaded, migrate) = match fsx::PinnedDir::open(&data::root()) {
        Ok(dir) => match Settings::snapshot(&dir) {
            Ok(Some(s)) => (s, Ok(false)),
            Ok(None) => Settings::legacy(&dir),
            Err(error) => (Settings::legacy(&dir).0, Err(error)),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound && !data::is_custom() => (Settings::default(), Ok(false)),
        Err(error) => (Settings::default(), Err(error)),
    };
    let mut settings = current().locked();
    cleaner::set_keep_recent(!loaded.include_recent);
    *settings = loaded;
    if migrate? { data::save_settings_later(settings.encode()); }
    Ok(())
}

pub fn set_keep_recent(keep: bool) {
    update(|settings| {
        cleaner::set_keep_recent(keep);
        settings.include_recent = !keep;
    });
}

pub fn set_remember(on: bool) {
    update(|settings| {
        settings.remember = on;
        if !on {
            settings.theme = None;
            settings.window = None;
            settings.clean = None;
        }
    });
}

fn save_remembered(change: impl FnOnce(&mut Settings)) -> bool {
    let mut settings = current().locked();
    if !settings.remember { return false; }
    change(&mut settings);
    data::save_settings_later(settings.encode());
    true
}

pub fn save_theme(dark: bool) {
    save_remembered(|settings| settings.theme = Some(dark));
}

pub fn dark() -> bool {
    remembered(|s| s.theme).unwrap_or_else(|| {
        super::regbackup::Hive::User.open("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize").ok()
            .is_some_and(|key| super::regbackup::read_dword(&key, "AppsUseLightTheme") == Some(0))
    })
}

fn parse_state(text: &str) -> Option<WindowState> {
    let get = |key| text_value(text, key)?.parse::<i32>().ok();
    valid_state(WindowState { page: get("page")?, width: get("width")?, height: get("height")? })
}

fn valid_state(state: WindowState) -> Option<WindowState> {
    ((0..=7).contains(&state.page) && (400..=16000).contains(&state.width) && (300..=16000).contains(&state.height)).then_some(state)
}

pub fn load_state() -> Option<WindowState> { remembered(|s| s.window) }

pub fn save_state(state: WindowState) {
    save_remembered(|settings| settings.window = valid_state(state));
}

pub fn save_clean_list(ids: &[&str]) {
    if save_remembered(|settings| settings.clean = Some(ids.iter().copied().map(str::trim)
        .filter(|id| !id.is_empty() && !id.contains(['\r', '\n'])).map(str::to_owned).collect()))
    {
        data::flush();
    }
}

pub fn clean_list() -> Option<Vec<String>> { remembered(|s| s.clean.clone()) }
