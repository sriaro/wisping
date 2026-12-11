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
    if data::prepare_silent_location().and_then(|()| settings::load()).is_err() { return 1; }
    data::harden_default();
    let admin = sys::is_admin();
    let mut targets = cleaner::targets();
    if let Some(ids) = settings::clean_list() {
        clean_run::apply_saved(&mut targets, ids);
    }
    let idx = clean_run::selected(&targets, admin);
    if idx.is_empty() {
        data::log("silent clean skipped: nothing selected");
        data::flush();
        return 2;
    }
    if admin && settings::restore_point_on() {
        restorepoint::create(&i18n::get("restore.desc.clean"));
    }
    cleaner::run_parallel(&mut targets, Some(&idx), cleaner::scan);
    let clean_run::Outcome { freed, failed, scan_skipped, before_skipped, .. } = clean_run::run(&mut targets, &idx);
    let scan_skipped = scan_skipped.saturating_add(before_skipped);
    data::log(&format!("silent clean freed {} failed {} scan skipped {}", freed, failed, scan_skipped));
    data::flush();
    if failed > 0 || scan_skipped > 0 { 1 } else { 0 }
}

fn main() {
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS) };
    let mode = parse_mode(std::env::args_os().skip(1)).unwrap_or_else(|| std::process::exit(2));
    if mode == Mode::Clean {
        std::process::exit(silent_clean());
    }
    std::panic::set_hook(Box::new(|info| {
        let text = info.to_string();
        engine::data::log_panic(&format!("panic {}", text));
        notice::fatal(&text);
    }));
    let claimed = instance::claim_instance(if mode == Mode::Relaunch { 6000 } else { 0 })
        || (!instance::activate_existing(5000) && instance::claim_instance(0));
    if !claimed {
        return;
    }
    let _ = engine::settings::load();
    engine::data::harden_default();
    let result = native::start(true);
    engine::data::flush();
    if let Err(e) = result {
        engine::data::log(&format!("fatal {}", e));
        notice::fatal(&e);
    }
}
