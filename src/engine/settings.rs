use std::fmt::Write;
use std::io;
use std::sync::{Mutex, OnceLock};

use super::{cleaner, data, fsx};
use super::lock::LockExt;

pub(super) const FILE: &str = "settings.ini";
pub(super) const MAX_BYTES: u64 = 512 * 1024;
const FORMAT: &str = "wisping-settings-1";
const FLAGS: [&str; 7] = ["log", "reports", "backups", "remember", "restorepoint", "lowdisk", "history"];
const LEGACY_BYTES: u64 = 64 * 1024;

#[derive(Default)]
pub(super) struct Settings {
    session_only: bool,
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
    settings.queue_save();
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

impl Settings {
    fn queue_save(&self) {
        if let Some(contents) = self.encode() { data::save_settings_later(contents); }
    }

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

    pub(super) fn parse(contents: &[u8]) -> io::Result<Self> {
        if contents.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "settings exceed their size limit"));
        }
        std::str::from_utf8(contents).ok().and_then(Self::decode)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid settings file"))
    }

    fn decode(text: &str) -> Option<Self> {
        let mut fields = std::collections::HashSet::new();
        let mut complete = false;
        let mut selection = None;
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with([';', '#'])) {
            if complete || line.contains('\0') { return None; }
            let (key, value) = line.split_once('=')?;
            let (key, value) = (key.trim(), value.trim());
            if key != "clean" && !fields.insert(key) { return None; }
            match key {
                "format" if value == FORMAT => {}
                flag if FLAGS.contains(&flag) && matches!(value, "0" | "1") => {}
                "keep_recent" if matches!(value, "all" | "recent") => {}
                "theme" if matches!(value, "dark" | "light") => {}
                "page" | "width" | "height" if value.parse::<i32>().is_ok() => {}
                "clean" => match &mut selection {
                    None if value.is_empty() => selection = Some(Vec::new()),
                    None => selection = Some(vec![value.to_owned()]),
                    Some(ids) if !ids.is_empty() && !value.is_empty() => ids.push(value.to_owned()),
                    Some(_) => return None,
                },
                "complete" if value == "1" => complete = true,
                _ => return None,
            }
        }
        if !complete || !fields.contains("format") { return None; }
        let mut s = Self::flags(text);
        s.include_recent = text_value(text, "keep_recent") == Some("all");
        if s.remember {
            s.theme = text_value(text, "theme").map(|v| v == "dark");
            s.window = parse_state(text);
            s.clean = selection;
        }
        Some(s)
    }

    fn encode(&self) -> Option<Vec<u8>> {
        if self.session_only { return None; }
        let mut text = format!("format={FORMAT}\r\n");
        for (k, v) in [("log", self.log), ("reports", !self.reports_disabled), ("backups", !self.backups_disabled), ("remember", self.remember),
            ("restorepoint", self.restore_point), ("lowdisk", self.low_disk), ("history", self.history)] {
            let _ = write!(text, "{k}={}\r\n", u8::from(v));
        }
        let keep = if self.include_recent { "all" } else { "recent" };
        let _ = write!(text, "keep_recent={keep}\r\n");
        if self.remember && let Some(dark) = self.theme { let _ = write!(text, "theme={}\r\n", if dark { "dark" } else { "light" }); }
        if let Some(s) = self.window { let _ = write!(text, "page={}\r\nwidth={}\r\nheight={}\r\n", s.page, s.width, s.height); }
        if let Some(ids) = &self.clean {
            if ids.is_empty() { text.push_str("clean=\r\n"); }
            for id in ids { let _ = write!(text, "clean={id}\r\n"); }
        }
        text.push_str("complete=1\r\n");
        Some(text.into_bytes())
    }

    fn legacy(directory: &fsx::PinnedDir, fallback: Option<&fsx::PinnedDir>) -> (Self, io::Result<bool>) {
        let mut present = Ok(false);
        let load = |name: &str| {
            let result = data::read_file_text(directory, name.as_ref(), LEGACY_BYTES);
            if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) && let Some(other) = fallback {
                return data::read_file_text(other, name.as_ref(), LEGACY_BYTES);
            }
            result
        };
        let mut read = |name: &str| match load(name) {
            Ok(text) => { if present.is_ok() { present = Ok(true); } Some(text) }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => { present = Err(error); None }
        };
        let flags = read("settings.txt").unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for line in flags.lines() {
            let (key, value) = line.split_once('=').unwrap_or((line, ""));
            let key = key.trim();
            if FLAGS.contains(&key) && (!seen.insert(key) || !matches!(value.trim(), "0" | "1")) {
                return (Self::default(), Err(io::Error::new(io::ErrorKind::InvalidData, "invalid legacy settings")));
            }
        }
        let mut s = Self::flags(&flags);
        s.include_recent = read("keep-recent.txt").is_some_and(|t| t.trim() == "all");
        if s.remember {
            s.theme = read("theme.txt").map(|t| t.trim() == "dark");
            s.window = read("state.txt").and_then(|t| parse_state(&t));
            s.clean = read("clean.txt").map(|t| t.lines().map(str::trim).filter(|id| !id.is_empty() && !id.contains('\0')).map(str::to_owned).collect());
        }
        match present {
            Err(error) => (Self::default(), Err(error)),
            Ok(value) => (s, Ok(value)),
        }
    }

    pub(super) fn holds_selection(&self) -> bool { self.clean.is_some() }

    pub(super) fn snapshot(directory: &fsx::PinnedDir) -> io::Result<Option<Self>> {
        super::optional(data::read_file_text(directory, FILE.as_ref(), MAX_BYTES))?
            .map(|text| Self::parse(text.as_bytes())).transpose()
    }

    pub(super) fn for_location(directory: &fsx::PinnedDir, source: Option<&fsx::PinnedDir>) -> io::Result<Option<Self>> {
        if let Some(settings) = Self::snapshot(directory)? { return Ok(Some(settings)); }
        let (settings, present) = Self::legacy(directory, source);
        Ok(present?.then_some(settings))
    }

    pub(super) fn carried_over(self, reset: bool) -> io::Result<(Vec<u8>, bool)> {
        let reset = reset && (self.backups_disabled || self.include_recent || self.clean.is_some());
        let kept = if reset { Self { backups_disabled: false, include_recent: false, clean: None, ..self } } else { self };
        let contents = kept.encode().ok_or_else(|| io::Error::other("changed"))?;
        Self::parse(&contents)?;
        Ok((contents, reset))
    }

    pub(super) fn activate<T>(self, commit: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let mut settings = current().locked();
        let published = commit()?;
        cleaner::set_keep_recent(!self.include_recent);
        *settings = Self { theme: self.theme.or(settings.theme), ..self };
        Ok(published)
    }
}

pub fn load() -> io::Result<()> {
    let _location = data::use_location();
    let (loaded, migrate) = match data::open_root() {
        Ok(dir) if super::sys::is_admin() && dir.keeps_acls() && !dir.is_private() => {
            (Settings::default(), Err(io::Error::other("sharedfolder")))
        }
        Ok(dir) => match Settings::snapshot(&dir) {
            Ok(Some(s)) => (s, Ok(false)),
            Ok(None) => Settings::legacy(&dir, None),
            Err(error) => (Settings::default(), Err(error)),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound && !data::is_custom() => (Settings::default(), Ok(false)),
        Err(error) => (Settings::default(), Err(error)),
    };
    let mut settings = current().locked();
    cleaner::set_keep_recent(!loaded.include_recent);
    *settings = Settings { session_only: migrate.is_err(), ..loaded };
    if migrate? { settings.queue_save(); }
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
            settings.window = None;
            settings.clean = None;
        }
    });
}

fn save_remembered(change: impl FnOnce(&mut Settings)) -> bool {
    let mut settings = current().locked();
    if !settings.remember { return false; }
    change(&mut settings);
    settings.queue_save();
    true
}

pub fn save_theme(dark: bool) {
    let mut settings = current().locked();
    settings.theme = Some(dark);
    if settings.remember { settings.queue_save(); }
}

pub fn dark() -> bool {
    let chosen = current().locked().theme;
    chosen.unwrap_or_else(|| {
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

pub fn save_clean_list(ids: &[String]) {
    if save_remembered(|settings| settings.clean = Some(ids.iter().map(|id| id.trim())
        .filter(|id| !id.is_empty() && !id.contains(['\r', '\n'])).map(str::to_owned).collect()))
    {
        data::flush();
    }
}

pub fn clean_list() -> Option<Vec<String>> { remembered(|s| s.clean.clone()) }

#[cfg(test)]
mod tests {
    use super::Settings;

    #[test]
    fn saved_scope_round_trips_with_legacy_categories() {
        let settings = Settings {
            remember: true,
            clean: Some(vec!["crash:user".into(), "shortcuts:admin".into(), "wintemp".into()]),
            ..Settings::default()
        };
        let decoded = Settings::parse(&settings.encode().unwrap()).unwrap();
        assert_eq!(decoded.clean, settings.clean);
    }

    #[test]
    fn a_theme_is_written_only_while_settings_are_remembered() {
        for remember in [false, true] {
            let settings = Settings { remember, theme: Some(true), ..Settings::default() };
            let decoded = Settings::parse(&settings.encode().unwrap()).unwrap();
            assert_eq!(decoded.theme, remember.then_some(true));
        }
    }

    #[test]
    fn fallback_settings_cannot_replace_a_saved_configuration() {
        let mut settings = Settings { session_only: true, ..Settings::default() };
        settings.backups_disabled = true;
        assert!(settings.encode().is_none());
        settings.session_only = false;
        let bytes = settings.encode().unwrap();
        let decoded = Settings::parse(&bytes).unwrap();
        assert!(decoded.backups_disabled);
    }

    #[test]
    fn invalid_legacy_settings_keep_safe_defaults() -> std::io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("legacy-bad-{}", std::process::id()));
        std::fs::create_dir(&folder)?;
        std::fs::write(folder.join("settings.txt"), b"backups=0\nbackups=1\n")?;
        std::fs::write(folder.join("keep-recent.txt"), b"all")?;
        let dir = super::fsx::PinnedDir::open(&folder)?;
        let (loaded, result) = Settings::legacy(&dir, None);
        assert!(result.is_err());
        assert!(!loaded.backups_disabled);
        assert!(!loaded.include_recent);
        drop(dir);
        std::fs::remove_file(folder.join("settings.txt"))?;
        std::fs::remove_file(folder.join("keep-recent.txt"))?;
        std::fs::remove_dir(folder)
    }
}
