use std::io;

fn optional<T>(value: io::Result<T>) -> io::Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    optional(result).map(|_| ())
}

#[test]
fn optional_reads_only_treat_missing_values_as_absent() {
    use io::ErrorKind::*;
    assert_eq!(optional(Ok(0)).unwrap(), Some(0));
    assert_eq!(optional::<()>(Err(NotFound.into())).unwrap(), None);
    assert!(ignore_missing(Err(NotFound.into())).is_ok());
    for kind in [PermissionDenied, InvalidData, WouldBlock, UnexpectedEof, AlreadyExists] {
        assert_eq!(optional::<()>(Err(kind.into())).unwrap_err().kind(), kind);
        assert_eq!(ignore_missing(Err(kind.into())).unwrap_err().kind(), kind);
    }
}

pub mod backups;
pub mod classify;
pub mod cpu;
pub mod cleaner;
pub mod data;
mod delivery;
pub mod diskmap;
pub mod drives;
mod encoding;
pub mod fileinfo;
pub mod fsx;
pub mod history;
pub mod leftovers;
pub mod lock;
pub mod memory;
pub mod pool;
pub mod programs;
pub mod regbackup;
pub mod report;
pub mod registry;
pub mod regscan;
pub mod restorepoint;
pub mod services;
pub mod settings;
pub mod shellmenu;
pub mod shortcuts;
pub mod startup;
pub mod tasks;
pub mod tools;
pub mod sys;
mod volume;
pub mod winenv;
