#![windows_subsystem = "windows"]

mod action_error;
mod backup_actions;
mod clean_run;
mod engine;
mod i18n;
mod instance;
mod maintenance;
mod native;
mod notice;
mod program_catalog;

use std::ffi::OsString;

use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};

#[derive(PartialEq, Eq)]
enum Mode { Open, Relaunch, Clean }

fn parse_mode(mut args: impl Iterator<Item = OsString>) -> Option<Mode> {
    let Some(arg) = args.next() else { return Some(Mode::Open) };
    if args.next().is_some() {
        return None;
    }
    match arg.to_str()? {
        "--relaunch" => Some(Mode::Relaunch),
        "--clean" => Some(Mode::Clean),
        _ => None,
    }
}

type SilentSelection = (Vec<engine::cleaner::CleanTarget>, Vec<String>, bool);

fn silent_selection(admin: bool) -> std::io::Result<SilentSelection> {
    use engine::{cleaner, data, settings};
    data::prepare_saved_location()?;
    settings::load()?;
    data::flush_checked()?;
    let (mut targets, saved) = (cleaner::targets(), settings::clean_list());
    let shared = clean_run::apply_silent(&mut targets, saved.as_deref(), admin);
    Ok((targets, shared, saved.is_some()))
}

fn silent_clean() -> i32 {
    std::panic::set_hook(Box::new(|info| engine::data::log_panic(&format!("panic {}", info))));
    if !instance::claim_instance(true, 0) {
        return 3;
    }
    let admin = engine::sys::is_admin();
    silent_selection(admin).map_or(1, |selection| clean_silently(selection, admin))
}

fn clean_silently((mut targets, shared, remembered): SilentSelection, admin: bool) -> i32 {
    use engine::{cleaner, data, restorepoint, settings};
    if !shared.is_empty() {
        data::log(&format!("silent clean skipped shared locations that need administrator rights: {}", shared.join(", ")));
    }
    let idx = clean_run::selected(&targets, admin);
    let held: Vec<String> = targets.iter().filter(|target| target.selected && !target.available(admin)).map(|target| target.id.clone()).collect();
    if !held.is_empty() {
        data::log(&format!("silent clean skipped categories that need administrator rights: {}", held.join(", ")));
    }
    let held_saved = remembered && (!held.is_empty() || !shared.is_empty());
    let (incomplete, done) = if idx.is_empty() {
        if !held_saved { data::log("silent clean skipped: nothing selected"); }
        (held_saved, 2)
    } else {
        if admin && settings::restore_point_on() {
            restorepoint::create(&i18n::get("restore.desc.clean"));
        }
        cleaner::run_parallel(&mut targets, Some(&idx), cleaner::scan);
        let outcome = clean_run::run(&mut targets, &idx);
        for error in &outcome.save_errors { data::log(error); }
        let scan_skipped = outcome.scan_skipped.saturating_add(outcome.before_skipped);
        data::log(&format!("silent clean freed {} failed {} scan skipped {}", outcome.freed, outcome.failed, scan_skipped));
        (held_saved || outcome.incomplete(), 0)
    };
    data::flush();
    if incomplete || data::take_log_error().is_some() { 1 } else { done }
}

#[cfg(test)]
#[test]
fn the_notices_list_every_package_that_is_used() {
    let notices = include_str!("../THIRD-PARTY-NOTICES.txt").replace('\r', "");
    let (list, texts) = notices.split_once("\n2. LICENCE TEXTS\n").unwrap();
    let field = |package: &'static str, name| package.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(" = \"")?.strip_suffix('"'));
    let mut used: Vec<_> = include_str!("../Cargo.lock").split("[[package]]").skip(1).filter(|package| field(package, "source").is_some())
        .map(|package| format!("{} {}", field(package, "name").unwrap(), field(package, "version").unwrap())).collect();
    used.extend(["Rust standard library", "rustc-demangle"].map(String::from));
    let mut listed: Vec<_> = list.lines().zip(list.lines().skip(1)).filter(|(_, next)| next.starts_with("    licence: ")).map(|(name, _)| name).collect();
    used.sort();
    listed.sort();
    assert_eq!(listed, used);
    assert!(list.contains(&format!("\n1. PACKAGES ({})\n", used.len())));
    for package in used {
        assert!(texts.lines().any(|line| line.strip_prefix("  ").is_some_and(|names| names.split(", ").any(|name| name == package))), "no licence text for {package}");
    }
}

fn main() {
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
    let mode = parse_mode(std::env::args_os().skip(1)).unwrap_or_else(|| std::process::exit(2));
    if mode == Mode::Clean {
        std::process::exit(silent_clean());
    }
    std::panic::set_hook(Box::new(window_panic));
    let result = std::panic::catch_unwind(move || open_window(mode)).unwrap_or_else(|cause| {
        Err(cause.downcast_ref::<String>().cloned().or_else(|| cause.downcast_ref::<&str>().map(|text| text.to_string())).unwrap_or_else(|| "Unexpected panic".into()))
    });
    if let Err(e) = result {
        engine::data::log(&format!("fatal {}", e));
        notice::fatal(&e);
    }
}

const NO_UNWIND: [&str; 2] = ["panic in a function that cannot unwind", "panic in a destructor during cleanup"];

thread_local! {
    static LAST_PANIC: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn window_panic(info: &std::panic::PanicHookInfo<'_>) {
    let text = info.to_string();
    engine::data::log_panic(&format!("panic {}", text));
    if info.payload_as_str().is_some_and(|payload| NO_UNWIND.contains(&payload)) {
        let first = LAST_PANIC.try_with(std::cell::RefCell::take).unwrap_or_default();
        let message = if first.is_empty() { text } else { first };
        let shown = message.clone();
        let dialog = std::thread::Builder::new().spawn(move || notice::fatal(&shown));
        if !dialog.is_ok_and(|dialog| dialog.join().is_ok()) {
            notice::fatal(&message);
        }
    } else {
        let _ = LAST_PANIC.try_with(|last| last.replace(text));
    }
}

fn forget_panic() {
    let _ = LAST_PANIC.try_with(std::cell::RefCell::take);
}

fn open_window(mode: Mode) -> Result<(), String> {
    if !instance::claim_instance(false, if mode == Mode::Relaunch { 6000 } else { 0 }) {
        if instance::activate_existing(5000) { return Ok(()); }
        if !instance::claim_instance(false, 0) {
            notice::fatal(&i18n::get("instance.busy"));
            return Ok(());
        }
    }
    engine::data::prepare_location().map_err(|error| i18n::fmt("settings.location.failed", &[&action_error::error_text(&error)]))?;
    let copied = engine::data::adopt_copied_folder();
    let load_error = engine::settings::load().err();
    let result = native::start(load_error, copied);
    engine::data::flush();
    result
}
