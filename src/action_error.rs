use crate::engine::{data, sys};
use crate::i18n;

pub fn error_text(err: &std::io::Error) -> String {
    if let Some(conflict) = err.get_ref().and_then(|error| error.downcast_ref::<data::LocationConflict>()) {
        return i18n::fmt("backups.folder.conflict", &[&conflict.0.display().to_string()]);
    }
    let text = err.to_string();
    let key = match text.as_str() {
        "policy" => "msg.policy",
        "system" => "msg.system",
        "locked" => "msg.locked",
        "nodisable" => "msg.nodisable",
        "nodelete" => "msg.nodelete",
        "readonly" => "msg.readonly",
        "refused" => "msg.refused",
        "skipped" => "msg.skipped",
        "regchanged" => "reg.issue.changed",
        "itemchanged" => "msg.item.changed",
        "taskunverified" => "msg.task.unverified",
        "changed" => "msg.changed",
        "locationbusy" => "msg.locationbusy",
        "reglink" => "msg.reglink",
        "unprotected" => "msg.unprotected",
        "gone" => "msg.gone",
        "norestore" => "msg.norestore",
        "unreadable" => "msg.unreadable",
        "damaged" => "msg.damaged",
        "unsealed" => "msg.unsealed",
        "notask" => "msg.notask",
        "nofolder" => "msg.nofolder",
        "exists" => "msg.exists",
        "undeletable" => "msg.undeletable",
        "nolocal" => "msg.nolocal",
        "notfull" => "msg.notfull",
        "badfolder" => "msg.badfolder",
        "nested" => "msg.nested",
        "nowrite" => "msg.nowrite",
        "noplain" => "msg.noplain",
        "nouninstaller" => "msg.nouninstaller",
        "nostart" => "msg.nostart",
        "the task did not change" => "msg.unchanged",
        "the desktop shell is unavailable" => "msg.noshell",
        "key missing" => "msg.keymissing",
        "backup is too large" => "msg.toolarge",
        "toobig" => "msg.toobig",
        "norecycle" => "msg.norecycle",
        "registry value cannot be backed up" | "registry value name is too long" | "unsupported value type" | "unexpected value type" => "msg.nobackup",
        "could not create a backup folder" | "could not create a backup file" | "backup copy failed" => "msg.backupfailed",
        "nostarttype" => "msg.nostarttype",
        "toolfailed" => "msg.toolfailed",
        "bad entry" | "bad task" | "bad key name" | "bad value name" | "bad dword" | "bad handler" | "unknown tool" => "msg.invalid",
        _ if err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314) => if sys::is_admin() { "msg.denied" } else { "msg.needAdmin" },
        _ => match err.raw_os_error() {
            Some(2 | 3 | 1018) => "msg.notfound",
            Some(32 | 33) => "msg.inuse",
            Some(39 | 112) => "msg.diskfull",
            Some(19) => "msg.writeprotect",
            Some(21) => "msg.notready",
            Some(80 | 183) => "msg.taken",
            Some(225 | 226) => "msg.virus",
            Some(1223) => "msg.cancelled",
            Some(code) => {
                let detail = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
                return i18n::fmt("msg.oserror", &[&code.to_string(), detail]);
            }
            None => match err.get_ref().and_then(|e| e.downcast_ref::<sys::Reported>()) {
                Some(reported) => return i18n::fmt("msg.reported", &[&reported.0]),
                None => return text,
            },
        },
    };
    i18n::get(key)
}
