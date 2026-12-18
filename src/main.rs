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

use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LOAD_LIBRARY_SEARCH_USER_DIRS, SetDefaultDllDirectories};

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

fn silent_clean() -> i32 {
    use engine::{cleaner, data, restorepoint, settings, sys};
    std::panic::set_hook(Box::new(|info| data::log_panic(&format!("panic {}", info))));
    if !instance::claim_instance(0) {
        return 3;
    }
    if data::prepare_location().and_then(|()| settings::load()).and_then(|()| data::flush_checked()).is_err() { return 1; }
    let admin = sys::is_admin();
    let mut targets = cleaner::targets();
    let saved = settings::clean_list();
    let remembered = saved.is_some();
    if let Some(ids) = saved {
        clean_run::apply_saved(&mut targets, ids);
    }
    let idx = clean_run::selected(&targets, admin);
    let held: Vec<String> = targets.iter().filter(|target| target.selected && !target.available(admin)).map(|target| target.id.clone()).collect();
    if !held.is_empty() {
        data::log(&format!("silent clean skipped categories that need administrator rights: {}", held.join(", ")));
    }
    let held_saved = remembered && !held.is_empty();
    if idx.is_empty() {
        if !held_saved { data::log("silent clean skipped: nothing selected"); }
        data::flush();
        return if held_saved || data::take_log_error().is_some() { 1 } else { 2 };
    }
    if admin && settings::restore_point_on() {
        restorepoint::create(&i18n::get("restore.desc.clean"));
    }
    cleaner::run_parallel(&mut targets, Some(&idx), cleaner::scan);
    let clean_run::Outcome { freed, failed, scan_skipped, before_skipped, save_errors, .. } = clean_run::run(&mut targets, &idx);
    let scan_skipped = scan_skipped.saturating_add(before_skipped);
    for error in &save_errors { data::log(error); }
    data::log(&format!("silent clean freed {} failed {} scan skipped {}", freed, failed, scan_skipped));
    data::flush();
    if failed > 0 || scan_skipped > 0 || held_saved || !save_errors.is_empty() || data::take_log_error().is_some() { 1 } else { 0 }
}

fn main() {
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS) };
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
    let claimed = instance::claim_instance(if mode == Mode::Relaunch { 6000 } else { 0 })
        || (!instance::activate_existing(5000) && instance::claim_instance(0));
    if !claimed {
        return Ok(());
    }
    engine::data::prepare_location().map_err(|error| i18n::fmt("settings.location.failed", &[&action_error::error_text(&error)]))?;
    let load_error = engine::settings::load().err();
    let result = native::start(load_error);
    engine::data::flush();
    result
}
