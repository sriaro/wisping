use std::io;
use std::path::{Path, PathBuf};

use crate::action_error::error_text;
use crate::engine::{backups, data, settings};
use crate::i18n;

pub struct Setting {
    pub id: &'static str,
    pub get: fn() -> bool,
    pub set: fn(bool),
}

pub const SETTINGS: [Setting; 7] = [
    Setting { id: "log", get: settings::log_on, set: settings::set_log },
    Setting { id: "reports", get: settings::reports_on, set: settings::set_reports },
    Setting { id: "history", get: settings::history_on, set: settings::set_history },
    Setting { id: "remember", get: settings::remember_on, set: settings::set_remember },
    Setting { id: "keepbackups", get: settings::backups_on, set: settings::set_backups },
    Setting { id: "restorepoint", get: settings::restore_point_on, set: settings::set_restore_point },
    Setting { id: "lowdisk", get: settings::low_disk_on, set: settings::set_low_disk },
];

pub enum Prepared {
    Restore(backups::BackupTarget),
    Delete(backups::BackupTarget),
    Clear(backups::DeleteBatch),
}

impl Prepared {
    pub fn target(root: &Path, id: String, restore: bool) -> io::Result<Self> {
        let target = backups::BackupTarget::prepare(root, id, !restore)?;
        Ok(if restore { Self::Restore(target) } else { Self::Delete(target) })
    }

    pub fn clear(root: PathBuf) -> io::Result<Self> {
        Ok(Self::Clear(backups::DeleteBatch::prepare(root)?))
    }

    pub fn prompt(&self) -> Option<(String, String, &'static str)> {
        let (title, text, button, value) = match self {
            Self::Restore(target) => ("backups.restore.title", "backups.restore.text", "backups.restore", target.when()),
            Self::Delete(target) => ("backups.delete.title", "backups.delete.text", "backups.delete.btn", target.when()),
            Self::Clear(batch) => {
                let count = batch.count();
                if count == 0 { return None; }
                ("backups.clear.confirm.title", "backups.clear.confirm.text", "backups.clear.btn", count.to_string())
            }
        };
        Some((i18n::get(title), i18n::fmt(text, &[&value]), button))
    }

    pub fn restores_startup(&self) -> bool { matches!(self, Self::Restore(_)) }

    pub fn apply(self) -> Result<String, String> {
        let root = data::backup_root();
        match self {
            Self::Restore(target) => restore_message(target.restore(&root).map_err(|error| error_text(&error))?),
            Self::Delete(target) => target.delete(&root).map(|()| i18n::get("backups.deleted")).map_err(|error| error_text(&error)),
            Self::Clear(batch) => {
                let result = batch.remove(&root).map_err(|error| error_text(&error))?;
                let removed = result.removed.to_string();
                if result.failed == 0 {
                    Ok(i18n::fmt("backups.deleted.many", &[&removed]))
                } else {
                    let key = if result.needs_admin { "backups.deleted.admin" } else { "backups.deleted.partial" };
                    Err(i18n::fmt(key, &[&removed, &result.failed.to_string()]))
                }
            }
        }
    }
}

pub fn restore_message(report: backups::RestoreReport) -> Result<String, String> {
    if report.failures.is_empty() {
        return Ok(i18n::get("backups.restored"));
    }
    let total = report.restored + report.failures.len();
    let mut text = i18n::fmt("backups.restore.failed", &[&report.restored.to_string(), &total.to_string()]);
    if report.possibly_partial {
        text.push('\n');
        text.push_str(&i18n::get("backups.restore.partial"));
    }
    for (file, error) in report.failures.iter().take(5) {
        text.push_str(&format!("\n{} ({})", file, error_text(error)));
    }
    Err(text)
}
