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
    "antivirus", "anti-virus", "defender", "anticheat", "anti-cheat", "easyanticheat", "battleye", "vanguard", "kaspersky", "norton", "mcafee", "avast", "avg ", "bitdefender", "malwarebytes", "eset", "firewall", "windows security", "securityhealth",
];

const HARDWARE: &[&str] = &[
    "nvidia", "advanced micro devices", "amd ", "intel", "realtek", "logitech", "razer", "corsair", "steelseries", "asus", "msi ", "micro-star", "gigabyte", "synaptics", "elan ", "dell ", "hewlett", "lenovo", "wacom", "bluetooth", "audio", "driver", "touchpad", "thunderbolt", "qualcomm", "mediatek", "nahimic",
];

const UPDATER: &[&str] = &["update", "updater", "maintenance", "elevation service", "autoupdate", "upgrade"];

const KNOWN_SERVICES: &[(Role, Advice, &[&str])] = &[
    (Updater, Safe, &[
        "microsoft edge update service", "microsoft edge elevation service", "edgeupdate", "edgeupdatem", "microsoftedgeelevationservice",
        "mozilla maintenance service", "google update service", "gupdate", "gupdatem", "googlechromeelevationservice",
        "adobe acrobat update service", "adobearmservice", "onedrive updater service", "dropbox update service",
        "logitech g hub updater service", "intel(r) driver & support assistant", "skype updater",
    ]),
    (App, Caution, &[
        "steam client service", "vmware authorization service", "vmware usb arbitration service",
        "vmware nat service", "docker desktop service", "bonjour service", "apple mobile device service",
    ]),
    (App, Safe, &["adobe genuine monitor service", "adobe genuine software integrity service"]),
    (Security, Keep, &[
        "anticheatexpert protection", "easyanticheat", "easyanticheat_eos", "battleye service", "beservice", "vgc", "vgk",
    ]),
    (Hardware, Keep, &[
        "nvidia display container ls", "nvdisplay.containerlocalsystem", "realtek audio universal service", "rtkaudiouniversalservice",
    ]),
    (Hardware, Caution, &[
        "nvidia localsystem container", "nvcontainer", "nvidia broadcast container", "amd external events utility",
        "razer synapse service", "razer chroma sdk service", "intel(r) content protection heci service",
        "intel(r) dynamic application loader host interface service",
    ]),
    (Hardware, Safe, &[
        "nvidia frameview sdk service", "nvidia telemetry container", "nvidia networkservice container", "amd crash defender service",
    ]),
];

const KNOWN_STARTUP: &[(Role, Advice, &[&str])] = &[
    (App, Safe, &[
        "spotify", "discord", "steam", "slack", "zoom", "zoomopener", "dropbox", "skype", "google drive", "googledrivefs",
        "adobe creative cloud", "creative cloud", "ccxprocess", "epicgameslauncher", "battle.net", "ubisoft connect",
        "gog galaxy", "ea desktop", "ituneshelper", "itunes helper",
    ]),
    (Microsoft, Safe, &["onedrive", "microsoft teams", "teams", "microsoft edge", "microsoft.windowsterminal"]),
    (Hardware, Caution, &["lghub", "logitech g hub", "razer synapse", "rtkngui64", "realtek hd audio manager", "nvidia geforce experience"]),
    (Hardware, Safe, &["nvbackend"]),
    (Security, Keep, &["securityhealth", "windows security notification icon"]),
];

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
    let table = if e.kind == StartupKind::Service { KNOWN_SERVICES } else { KNOWN_STARTUP };
    table.iter().find(|(_, _, names)| names.iter().any(|n| keys.iter().any(|k| k == n))).map(|(r, a, _)| (*r, *a))
}

fn has(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}

pub fn classify(e: &StartupEntry) -> (Role, Advice) {
    if e.kind == StartupKind::Advanced {
        return (if e.system { Windows } else { guess(e).0 }, Advice::Review);
    }
    if e.system {
        return (Windows, Keep);
    }
    if e.kind == StartupKind::Context {
        return (Menu, Safe);
    }
    guess(e)
}

fn guess(e: &StartupEntry) -> (Role, Advice) {
    if let Some(hit) = lookup(e) {
        return hit;
    }
    let service = e.kind == StartupKind::Service;
    let text = format!("{} {} {}", e.publisher, e.name, e.command).to_lowercase();
    if has(&text, SECURITY) {
        return (Security, Keep);
    }
    if has(&e.name.to_lowercase(), UPDATER) {
        return (Updater, Safe);
    }
    if has(&text, HARDWARE) {
        return (Hardware, Caution);
    }
    let role = if e.publisher.to_lowercase().contains("microsoft") { Microsoft } else { App };
    (role, if service { Caution } else { Safe })
}
