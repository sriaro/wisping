<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/header-dark.png">
    <img alt="Wisping" src="docs/header-light.png" width="499">
  </picture>
</p>

<h3 align="center">Careful system maintenance for Windows.</h3>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#download">Download</a> ·
  <a href="#build">Build</a> ·
  <a href="#files-and-settings">Files and settings</a> ·
  <a href="#licence">Licence</a>
</p>

Wisping is a portable system maintenance utility for Windows 10 and 11. Wisping removes unneeded files, finds what uninstalled programs left behind, and manages startup programs, services and scheduled tasks. A disk usage analyser and a program uninstaller are included. Each feature is described below.

## Features

- **Clean**: temporary files, caches, logs, crash dumps, update downloads, broken shortcuts, browser caches, Explorer and Office history, the Recycle Bin, and the caches of desktop apps, game launchers, developer tools and AI tools. Each item says what it removes and how risky it is. Items that end sign-ins or erase history are off by default, and a 24-hour filter applies to specific temporary files, logs and update downloads. Temporary file cleanup skips Snipping recording recovery files and their pending deletion markers. Attachments opened from Outlook and captures in the Snipping Tool temporary folder are never cleaned. Other items, including crash dumps and browser caches, can include recent files. File details show only entries that still match the analysis. Ordinary file cleanup and registry history cleanup skip new or changed entries. Recycle Bin cleanup checks the list of items again before deleting only the scanned items. A changed or unreadable list stops that part of the cleanup. An unreadable Recycle Bin appears as unavailable. Folders reached through a link or managed by OneDrive Files On-Demand, such as a desktop that OneDrive backs up, are not cleaned.
- **Scheduled cleaning**: `Wisping.exe --clean` cleans without opening a window: the items of the last clean from the window when Remember settings is on, otherwise the default items. For crash dumps and broken shortcuts, a scheduled clean includes system or shared locations only if the selection was saved as administrator. Older selections for these categories cover only the current user until confirmed again. The report, log and history are the same as for a clean from the window, so Windows Task Scheduler can run it. If the data folder or a saved data location is unavailable, the settings cannot be read, or imported settings cannot be saved, the command exits with code 1 before cleaning. It does the same when the chosen items, or the only settings, are in the other default data folder, for example because the window ran as administrator with the same account, the command does not, and only administrators can write to the exe folder. In that case, turn on Remember settings and clean once in a window with the same rights as the command. Settings that the command's account cannot open, for example because the window ran with a different administrator account, are not used: the command then cleans the items chosen in its own account or, without such a choice, the default items. Items that need administrator rights are skipped when it does not run as administrator; when Remember settings is on and such an item was saved, the command still cleans the rest and exits with code 1. Otherwise it exits with code 0 when everything was cleaned, 1 when an item failed, could not be scanned, or an enabled report, log entry or history entry could not be saved, 2 when no item was selected or the command line was not understood, and 3 when Wisping is already running for the same account, including in another Windows session, or its single-instance check failed. Any other code means Wisping stopped unexpectedly.
- **Registry and leftovers**: shared DLLs, app paths, uninstall entries, MUI cache, COM classes, file extensions, Open With lists and tray icons that point to nothing, and folders left behind by removed programs. Registry fixes are written to a .reg backup first unless backups are turned off; folders go to the Recycle Bin.
- **Startup**: apps that start at sign-in, scheduled tasks, right-click menu entries and services, each with a switch and a note on how safe it is to turn off. Windows items are protected and not listed. Only recognised apps from the expected publisher are marked safe to turn off; everything else asks for care. A service can be deleted only when its program is missing, and items marked keep on cannot be deleted while their program exists. When access is restricted, Wisping flags the incomplete task list and shows additional tasks available through Task Scheduler as read-only. Tasks with incomplete information are excluded from safe recommendations.
- **Programs**: installed programs with size and install date. Uninstalling runs the program's own uninstaller.
- **Disk usage**: a map of what takes the space in personal files, app data or a drive, with the largest files, identical copies and the space each program uses. Looking changes nothing.
- **Tools**: switches for Game Bar, diagnostic data, error reporting, manufacturer app downloads and the Windows Security notification icon, and resets for the notification list and tray icons. Mixed indicates that the paired settings disagree. The manufacturer download switch follows the policy. The Game Bar switch is on only when both capture settings are off. Every key is backed up before it is changed while backups are on.
- **Backups**: when Keep backups is on, Wisping saves registry fixes, registry history, existing tool settings, deleted scheduled tasks and removed startup entries before removal or replacement. Registry history backups may contain private information, including after scheduled cleaning. Wisping reads back registry backups and checks every byte. It keeps a verified history backup locked through cleanup. If a required backup cannot be verified, the affected registry history stays in place. Turn off Keep backups before cleaning to avoid retaining a copy. Wisping keeps the 100 newest backup groups. Older groups that hold only registry history are removed first. Changes made with backups off and ordinary file cleanup cannot be undone from Backups. A restore point before cleaning, a log and a history of past cleanups can be turned on; they are off by default.
- **Look**: dark or light, following Windows until one is chosen.

Interactive cleaning asks for confirmation. Scheduled cleaning with `--clean` runs without a prompt. Some system items need administrator rights; the sidebar has a button that restarts Wisping as administrator.

## Download

Get `Wisping-<version>-windows-x64.zip` from the [Releases page](https://github.com/sriaro/wisping/releases), unzip it anywhere and run `Wisping.exe`. There is no installer. The exe is not signed, so SmartScreen may warn the first time it runs.

## Build

Needs Windows 10 or 11, Rust 1.100 or newer and the MSVC build tools.

```
cargo build --release --locked
```

The Rust Windows interface produces `target/release/Wisping.exe`. Run `tools\build-release.ps1` for a release build with local paths remapped. It first runs `tools\check.ps1`, which needs `cargo-audit`, runs the tests, lints and dependency audit in parallel and stops the build if any of them fails. The icons and art in `ui/` and the header in `docs/` are generated by the scripts in `tools/`.

## Files and settings

- Backups, settings, cleaning reports, the log and the history are in the `data` folder beside `Wisping.exe`. When that folder cannot be used, for example because the exe is in a temporary folder, under Windows, Program Files or OneDrive, or in a read-only place, Wisping uses `%LOCALAPPDATA%\Wisping` instead. Changing the location on the Backups page uses a Wisping subfolder of the selected folder. A `wisping-folder.txt` marker identifies a previously selected data folder so it can be reused even if only a cache or old log remains. The move includes unsaved settings, recognized backups, reports, history and logs. If a backup group cannot be moved safely or an original cannot be removed, Wisping identifies the incomplete move so both folders can be checked. Backup groups with the same ID cannot be merged. A locked member keeps the entire group in the original folder. Deleting a backup leaves unrelated files such as `desktop.ini` in place. If old backups cannot be pruned, Wisping reports that separately from saving the new backup. Backups that lack the proof needed for restoration on the destination drive stay in the original folder. Wisping checks the listed backup contents again before restoring or deleting files. Incomplete lists and damaged history are flagged, and readable history entries remain visible. When recovered history returns to its original folder with the same rows and optional new entries, the damaged original is preserved as `history-damaged-*.txt`. The activity log uses a Wisping header in `wisping.log`. Older `cleaner.log` files, unrelated files, legacy inputs and caches stay in place. Wisping does not change the permissions of existing folders, except for `backup`, `reports` and `cache` folders that were copied into a protected data folder. They get the same protection if only the user, SYSTEM and administrators have access to them. A `data` folder beside the exe loses its own permissions when it is copied from another PC or restored from a backup. Opening Wisping then continues with its settings in a new protected `data` folder. The old folder is deleted if it held only the publisher cache and settings that were carried over unchanged. Otherwise it is kept whole as `data-old` (`data-old-2` if that name is taken). If other accounts had access to the copy, Wisping turns backups and Keep recent temporary files back on and forgets the saved cleaning selection. If that changes anything, the old folder is kept. Open the window once before using `--clean` with such a folder. On a drive without file permissions, the copied folder is used as it is. The folder path and its identity are saved in `wisping-location.txt` beside the exe, or in `%LOCALAPPDATA%\Wisping\location.txt` when the exe folder is read-only. Moving the data folder and backing up or restoring startup files require items with a single data stream. Wisping leaves items with additional streams in place.
- If a saved data location is missing or has been replaced, Wisping stops before opening another configuration. An older path-only record needs a recognized folder marker or valid settings for its first upgrade. Reconnect the drive or restore access to that folder and reopen Wisping. If Wisping cannot read the settings, the window opens with fallback settings and leaves the original file untouched. If a save fails, Wisping keeps the latest changes in memory, retries on the next change or when closing, and asks before closing without saving.
- Run as administrator, Wisping keeps a few records under `HKLM\SOFTWARE\Wisping`: the original start type of services turned off from the Startup page, the original values of policies set from the Tools page, and the integrity records of backups made with administrator rights. With administrator rights, a backup can be restored only when it has such a record and is unchanged. Scheduled tasks and startup files for all users can only be restored this way.
- Without administrator rights, a backup can be restored only when no other account can change its folder. A drive without file permissions, such as a FAT32 or exFAT USB drive, cannot ensure that, so Wisping also keeps a record of each backup file under `HKCU\Software\Wisping\BackupIntegrity` and restores a backup from such a drive only when every file has a record and is unchanged. New records identify the backup folder and drive. Use the Backups page to move them with the files. Moving protected records may require administrator rights. Deleting a backup removes its own records and reports any failure to clean them up. Older shared records are preserved because other copies may still need them. Some early backups have no records.
- A restore point, when turned on, is requested from Windows System Restore before each clean or fix when Wisping runs as administrator; Windows allows one a day.

Wisping has no background process, keeps no log unless logging is turned on, and makes no network connections.

## Licence

Copyright (C) 2026 sriaro.

Wisping is free software under the GNU General Public License, version 3 only (GPL-3.0-only). See [LICENSE](LICENSE).

Wisping also carries an additional term under section 7(b) of the GPL: whoever copies, modifies or distributes it must keep the copyright notice and the author attribution "sriaro" in the source, the documentation and the legal notices, and must mark modified versions as modified. See [NOTICE](NOTICE).

Wisping's interface is built in Rust using Windows APIs. The icons in `ui/icons` are drawn from Lucide (ISC). All third-party crates use permissive licences such as MIT, Apache-2.0, BSD, Zlib, Unicode-3.0 or CC0. Notices are in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

This repository is the complete source code of the program.
