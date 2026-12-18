use std::ffi::OsString;
use std::{fs, io};

use crate::engine::backups::{GroupValidator, backup_names};
use crate::engine::fsx::{self, PinnedDir};
use crate::engine::regbackup::integrity::ReceiptMove;

struct Member {
    name: OsString,
    file: fs::File,
    receipt: ReceiptMove,
}

pub(super) struct BackupGroup {
    source: PinnedDir,
    destination: PinnedDir,
    members: Vec<Member>,
}

impl BackupGroup {
    pub(super) fn prepare(source: &PinnedDir, destination: &PinnedDir) -> io::Result<Option<Self>> {
        let Ok(names) = backup_names(source) else { return Ok(None) };
        if !names.is_empty() && !backup_names(destination)?.is_empty() {
            return Err(io::Error::other("backupcollision"));
        }
        let mut validator = GroupValidator::default();
        let mut members = Vec::with_capacity(names.len());
        for name in names {
            if !name.to_str().is_some_and(|leaf| super::DataArea::Backup.accepts(leaf)) { return Ok(None); }
            let Ok(mut file) = source.open_removable_file(&name, true) else { return Ok(None) };
            fsx::ensure_default_stream(&file)?;
            let path = source.path().join(&name);
            let Some(receipt) = validator.migration_file(&path, &mut file, source, destination)? else { return Ok(None) };
            members.push(Member { name, file, receipt });
        }
        Ok(Some(Self { source: source.clone(), destination: destination.clone(), members }))
    }

    pub(super) fn len(&self) -> usize { self.members.len() }

    pub(super) fn stage(&mut self, copies: &mut Vec<fsx::PendingCopy>) -> io::Result<()> {
        for member in &mut self.members {
            copies.push(self.destination.copy_from(&member.name, &mut member.file)?);
        }
        Ok(())
    }

    pub(super) fn validate(&self) -> io::Result<()> {
        for dir in [&self.source, &self.destination] {
            if !backup_names(dir)?.iter().eq(self.members.iter().map(|member| &member.name)) {
                return Err(io::Error::other("backupcollision"));
            }
        }
        for member in &self.members {
            fsx::ensure_default_stream(&member.file)?;
            member.receipt.validate()?;
        }
        Ok(())
    }

    pub(super) fn hold_for_publish(&mut self) -> io::Result<()> {
        self.source = self.source.clone().hold_for_publish()?;
        self.destination = self.destination.clone().hold_for_publish()?;
        Ok(())
    }

    pub(super) fn commit(&mut self) {
        for member in &mut self.members { member.receipt.commit(); }
    }

    pub(super) fn remove_originals(self) -> io::Result<()> {
        self.validate()?;
        for member in self.members {
            fsx::remove_open_file(member.file)?;
            member.receipt.removed_source();
        }
        Ok(())
    }
}
