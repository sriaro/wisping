use Advice::{Caution, Keep, Safe};
use Role::{App, Hardware, Menu, Microsoft, Security, Updater, Windows};

use super::startup::{StartupEntry, StartupKind};

#[derive(Clone, Copy)]
pub enum Role { Windows, Security, Hardware, Updater, Microsoft, Menu, App }

#[derive(Clone, Copy, PartialEq)]
pub enum Advice { Safe, Caution, Keep, Review }

impl Role {
    pub fn key(self) -> &'static str {
        ["windows", "security", "hardware", "updater", "microsoft", "menu", "app"][self as usize]
    }
}

impl Advice {
    pub fn key(self) -> &'static str {
        ["safe", "caution", "keep", "review"][self as usize]
    }

    pub fn tone(self) -> i32 {
        self as i32
    }
}

const SECURITY: &[&str] = &[
    "antivirus", "anti virus", "defender", "anticheat", "anti cheat", "easyanticheat", "battleye", "vanguard", "kaspersky", "norton", "mcafee", "avast", " avg ", "bitdefender", "malwarebytes", " eset", "firewall", "windows security", "securityhealth",
];

const HARDWARE: &[&str] = &[
    "nvidia", "advanced micro devices", " amd ", " intel ", "realtek", "logitech", "razer", "corsair", "steelseries", " asus", " msi ", "micro star", "gigabyte", "synaptics", " elan ", " dell ", "hewlett", "lenovo", "wacom", "bluetooth", "audio", "driver", "touchpad", "thunderbolt", "qualcomm", "mediatek", "nahimic",
];

const UPDATER: &[&str] = &["update", "updater", "maintenance", "elevation service", "autoupdate", "upgrade"];

const KNOWN_SERVICES: &[(Role, Advice, &[&str])] = &[
    (Updater, Caution, &[
        "microsoft edge update service", "microsoft edge elevation service", "edgeupdate", "edgeupdatem", "microsoftedgeelevationservice",
        "mozilla maintenance service", "google update service", "gupdate", "gupdatem", "googlechromeelevationservice",
        "adobe acrobat update service", "adobearmservice", "onedrive updater service", "dropbox update service",
        "logitech g hub updater service", "intel(r) driver & support assistant", "skype updater",
        "visual studio installer elevation service", "vsinstallerelevationservice",
    ]),
    (App, Caution, &[
        "steam client service", "vmware authorization service", "vmware usb arbitration service",
        "vmware nat service", "docker desktop service", "bonjour service", "apple mobile device service",
        "adobe genuine monitor service", "adobe genuine software integrity service",
    ]),
    (Security, Keep, &[
        "anticheatexpert protection", "easyanticheat", "easyanticheat_eos", "battleye service", "beservice", "vgc", "vgk",
    ]),
    (Hardware, Keep, &[
        "nvidia display container ls", "nvdisplay.containerlocalsystem", "realtek audio universal service", "rtkaudiouniversalservice",
    ]),
    (Hardware, Caution, &[
        "nvidia localsystem container", "nvcontainer", "nvidia broadcast container", "amd external events utility",
        "razer synapse service", "razer chroma sdk service", "intel(r) content protection heci service",
        "intel(r) dynamic application loader host interface service", "asusupdatecheck",
        "nvidia frameview sdk service", "nvidia telemetry container", "nvidia networkservice container", "amd crash defender service",
    ]),
];

const KNOWN_STARTUP: &[(Role, Advice, &[&str])] = &[
    (App, Caution, &["dropbox", "google drive", "googledrivefs"]),
    (Microsoft, Caution, &["onedrive"]),
    (Hardware, Caution, &["lghub", "logitech g hub", "razer synapse", "rtkngui64", "realtek hd audio manager", "nvidia geforce experience", "nvbackend"]),
    (Security, Keep, &["securityhealth", "windows security notification icon"]),
];

const SAFE_STARTUP: &[(&str, &[&str])] = &[
    ("spotify", &["spotify"]),
    ("discord", &["discord"]),
    ("valve", &["steam"]),
    ("slack", &["slack"]),
    ("zoom", &["zoom", "zoomopener"]),
    ("skype", &["skype"]),
    ("adobe", &["adobe creative cloud", "creative cloud", "ccxprocess"]),
    ("epic games", &["epicgameslauncher"]),
    ("blizzard", &["battle.net"]),
    ("ubisoft", &["ubisoft connect"]),
    ("gog", &["gog galaxy"]),
    ("electronic arts", &["ea desktop"]),
    ("apple", &["ituneshelper", "itunes helper"]),
    ("microsoft", &["microsoft teams", "teams", "microsoft edge", "microsoft.windowsterminal"]),
];

const MICROSOFT_PACKAGES: &str = "_8wekyb3d8bbwe";

fn lookup(e: &StartupEntry) -> Option<(Role, Advice)> {
    let lower = e.name.to_lowercase();
    let mut keys = vec![lower.clone()];
    let mut parts: Vec<&str> = lower.split(" / ").collect();
    if parts.len() > 1 {
        parts.iter().for_each(|p| keys.push(p.trim().to_string()));
    }
    for p in std::mem::take(&mut parts) {
        if let Some((base, rest)) = p.split_once(" (") {
            keys.push(base.trim().to_string());
            keys.push(rest.trim_end_matches(')').trim().to_string());
        }
    }
    let known = |names: &[&str]| names.iter().any(|n| keys.iter().any(|k| k == n));
    let table = if e.kind == StartupKind::Service { KNOWN_SERVICES } else { KNOWN_STARTUP };
    if let Some((role, advice, _)) = table.iter().find(|(_, _, names)| known(names)) { return Some((*role, *advice)); }
    if !matches!(e.kind, StartupKind::Run | StartupKind::Folder | StartupKind::Packaged) { return None; }
    let publisher = e.publisher.to_lowercase();
    SAFE_STARTUP.iter().find(|(vendor, names)| known(names) && (publisher.contains(vendor)
        || (*vendor == "microsoft" && e.kind == StartupKind::Packaged && e.command.to_lowercase().ends_with(MICROSOFT_PACKAGES))))
        .map(|(vendor, _)| (if *vendor == "microsoft" { Microsoft } else { App }, Safe))
}

fn is_account(author: &str) -> bool {
    author.split_once('\\').is_some_and(|(domain, name)| !domain.is_empty() && !name.is_empty() && !domain.contains(['$', '%', ':', '@']) && !name.contains('\\'))
}

fn without_account_names(command: &str) -> String {
    const USERS: &str = "\\users\\";
    let command = &command.replace('/', "\\");
    let lower = command.to_ascii_lowercase();
    let (mut out, mut from) = (String::with_capacity(command.len()), 0);
    while let Some(at) = lower[from..].find(USERS) {
        let name = from + at + USERS.len();
        out.push_str(&command[from..name]);
        let rest = &lower.as_bytes()[name..];
        from = name + rest.iter().enumerate()
            .position(|(at, unit)| b"\\\":;|=,+*?<>".contains(unit) || (*unit == b' ' && matches!(rest.get(at + 1), Some(b'-' | b'\\'))))
            .unwrap_or(rest.len());
    }
    out.push_str(&command[from..]);
    out
}

#[cfg(test)]
#[test]
fn account_names_do_not_change_the_role() {
    let entry = |command: &str| StartupEntry { kind: StartupKind::Run, name: "Notion".into(), command: command.into(), ..StartupEntry::default() };
    let roles = |command: &str| classify(&entry(command));
    for name in ["Alex", "Norton", "Avast", "Dell", "Vanguard", "\u{e9}lan"] {
        assert!(matches!(roles(&format!("\"C:\\Users\\{name}\\AppData\\Local\\Notion\\Notion.exe\" --hidden")), (App, Caution)), "{name}");
    }
    assert!(roles("C:\\Users\\Alex\\AppData\\Local\\Norton\\agent.exe").1 == Keep);
    assert!(roles("C:\\Program Files\\Norton\\agent.exe").1 == Keep);
    assert_eq!(without_account_names("a \\Users\\x"), "a \\Users\\");
    for name in ["Norton", "Dell"] {
        assert!(matches!(roles(&format!("C:/Users/{name}/AppData/Local/Notion/Notion.exe")), (App, Caution)), "{name}");
        let task = |author: String| classify(&StartupEntry { kind: StartupKind::Task, name: "Backup".into(), command: "D:\\Scripts\\backup.exe".into(), publisher: author, enabled: Some(true), ..StartupEntry::default() });
        assert!(matches!(task("MicrosoftAccount\\alex".into()), (App, Caution)));
        assert!(matches!(task(format!("PC\\{name}")), (App, Caution)) && matches!(task(format!("{name}-PC\\Alex")), (App, Caution)), "{name}");
    }
    assert!(roles("\"C:\\Tools\\guard.exe\" -profile C:\\Users\\Public -product Norton").1 == Keep);
    assert!(roles("C:\\Tools\\guard.exe --home C:\\Users\\Bob --plugin kaspersky --log C:\\x").1 == Keep);
    let vendor = StartupEntry { kind: StartupKind::Task, name: "Scan".into(), publisher: "Norton".into(), ..StartupEntry::default() };
    assert!(classify(&vendor).1 == Keep);
}

fn has(text: &str, words: &[&str]) -> bool {
    let words_only: String = text.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    let text = format!(" {} ", words_only.to_lowercase());
    words.iter().any(|w| text.contains(w))
}

#[cfg(test)]
#[test]
fn vendor_names_match_whole_words() {
    for (text, security, hardware) in [
        ("JetBrains s.r.o. IntelliJ IDEA C:\\idea64.exe", false, false),
        ("Preset Reset Tool C:\\Tools\\pegasus.exe", false, false),
        ("ESET, spol. s r.o. ekrn", true, false),
        ("AVG Technologies", true, false),
        ("Example Anti-Virus", true, false),
        ("Intel(R) Corporation", false, true),
        ("ASUSTeK COMPUTER INC.", false, true),
        ("Micro-Star INT'L CO., LTD.", false, true),
        ("Advanced Micro Devices, Inc", false, true),
    ] {
        assert_eq!((has(text, SECURITY), has(text, HARDWARE)), (security, hardware), "{text}");
    }
    assert!(has("GoogleUpdateTaskMachine", UPDATER));
}

#[cfg(test)]
#[test]
fn only_confirmed_startup_apps_are_called_safe() {
    let entry = |kind, name: &str, publisher: &str, command: &str| StartupEntry {
        kind, name: name.into(), publisher: publisher.into(), command: command.into(), enabled: Some(true), ..Default::default()
    };
    let advice = |e: &StartupEntry| classify(e).1;
    for (kind, name, publisher, command, safe) in [
        (StartupKind::Run, "Spotify", "Spotify AB", "C:\\Apps\\Spotify.exe", true),
        (StartupKind::Run, "Spotify", "", "C:\\Apps\\Spotify.exe", false),
        (StartupKind::Run, "Steam", "Valve Corp.", "C:\\Steam\\steam.exe", true),
        (StartupKind::Run, "Steam", "Other", "C:\\Other\\steam.exe", false),
        (StartupKind::Run, "OneDrive", "Microsoft Corporation", "C:\\OneDrive.exe", false),
        (StartupKind::Run, "Unknown", "Example Ltd", "C:\\Example\\app.exe", false),
        (StartupKind::Run, "Example Updater", "Example Ltd", "C:\\Example\\update.exe", false),
        (StartupKind::Packaged, "Microsoft.WindowsTerminal / StartTerminalOnLoginTask", "", "Microsoft.WindowsTerminal_8wekyb3d8bbwe", true),
        (StartupKind::Packaged, "Microsoft.WindowsTerminal / StartTerminalOnLoginTask", "", "Microsoft.WindowsTerminal_other", false),
        (StartupKind::Task, "Steam", "Valve Corp.", "C:\\Steam\\steam.exe", false),
        (StartupKind::Context, "Steam", "Valve Corp.", "C:\\Steam\\steam.exe", false),
    ] {
        assert_eq!(advice(&entry(kind, name, publisher, command)) == Safe, safe, "{name} {publisher}");
    }
    for (_, advice, names) in KNOWN_SERVICES.iter().chain(KNOWN_STARTUP) { assert!(*advice != Safe, "{names:?}"); }
    for name in ["edgeupdate", "Mozilla Maintenance Service", "AsusUpdateCheck", "Example Update Service", "Unknown"] {
        assert!(advice(&entry(StartupKind::Service, name, "Example", "C:\\Example\\app.exe")) == Caution, "{name}");
    }
}

pub fn classify(e: &StartupEntry) -> (Role, Advice) {
    if e.system {
        return (Windows, Keep);
    }
    if e.kind == StartupKind::Context {
        return (Menu, Caution);
    }
    let (role, advice) = guess(e);
    if e.kind == StartupKind::Task && (e.task_read_only || e.enabled.is_none() || e.command.trim().is_empty()) && advice != Keep {
        return (role, Advice::Review);
    }
    (role, advice)
}

fn guess(e: &StartupEntry) -> (Role, Advice) {
    if let Some(hit) = lookup(e) {
        return hit;
    }
    let publisher = if e.kind == StartupKind::Task && is_account(&e.publisher) { "" } else { &e.publisher };
    let text = format!("{publisher} {} {}", e.name, without_account_names(&e.command));
    if has(&text, SECURITY) {
        return (Security, Keep);
    }
    if has(&e.name, UPDATER) {
        return (Updater, Caution);
    }
    if has(&text, HARDWARE) {
        return (Hardware, Caution);
    }
    let role = if publisher.to_lowercase().contains("microsoft") { Microsoft } else { App };
    (role, Caution)
}
