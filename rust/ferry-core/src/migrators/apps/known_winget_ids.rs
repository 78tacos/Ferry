//! Well-known programs whose winget package id is stable, for when winget itself doesn't connect the installed
//! program to its package (common for apps that updated themselves, or were installed before winget existed).

use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

struct Known {
    name: Regex,
    /// Stands in for a negative lookahead after the name match (the regex crate has none): the rest of the name
    /// must not contain any of these.
    unless_followed_by: Option<Regex>,
    id: &'static str,
}

fn r(pattern: &str) -> Regex {
    RegexBuilder::new(pattern).case_insensitive(true).build().expect("valid pattern")
}

fn map() -> &'static [Known] {
    static MAP: OnceLock<Vec<Known>> = OnceLock::new();
    MAP.get_or_init(|| {
        let k = |pattern: &str, id: &'static str| Known { name: r(pattern), unless_followed_by: None, id };
        vec![
            Known {
                name: r(r"^Mozilla Firefox\b"),
                unless_followed_by: Some(r("ESR|Developer|Nightly|Beta")),
                id: "Mozilla.Firefox",
            },
            k(r"^Mozilla Firefox ESR\b", "Mozilla.Firefox.ESR"),
            k(r"^Mozilla Thunderbird\b", "Mozilla.Thunderbird"),
            k(r"^Google Chrome$", "Google.Chrome"),
            k(r"^Brave$", "Brave.Brave"),
            k(r"^Vivaldi$", "Vivaldi.Vivaldi"),
            k(r"^Opera Stable\b", "Opera.Opera"),
            k(r"^Python (3\.\d+)\.\d+", "Python.Python.$1"),
            k(r"^7-Zip\b", "7zip.7zip"),
            k(r"^VLC media player$", "VideoLAN.VLC"),
            k(r"^Zoom( Workplace)?\b", "Zoom.Zoom"),
            k(r"^Slack$", "SlackTechnologies.Slack"),
            k(r"^Spotify$", "Spotify.Spotify"),
            k(r"^Adobe Acrobat Reader\b", "Adobe.Acrobat.Reader.64-bit"),
            k(r"^Notepad\+\+", "Notepad++.Notepad++"),
            k(r"^WinRAR\b", "RARLab.WinRAR"),
            k(r"^Dropbox$", "Dropbox.Dropbox"),
            k(r"^Discord$", "Discord.Discord"),
            k(r"^Steam$", "Valve.Steam"),
            k(r"^OBS Studio$", "OBSProject.OBSStudio"),
            k(r"^Audacity\b", "Audacity.Audacity"),
            k(r"^GIMP\b", "GIMP.GIMP.3"),
            k(r"^paint\.net$", "dotPDN.PaintDotNet"),
            k(r"^LibreOffice\b", "TheDocumentFoundation.LibreOffice"),
            k(r"^KeePass Password Safe 2", "DominikReichl.KeePass"),
            k(r"^KeePassXC$", "KeePassXCTeam.KeePassXC"),
            k(r"^PuTTY release\b", "PuTTY.PuTTY"),
            k(r"^WinSCP\b", "WinSCP.WinSCP"),
            k(r"^FileZilla\b", "TimKosse.FileZilla.Client"),
            k(r"^TeamViewer\b", "TeamViewer.TeamViewer"),
            k(r"^AnyDesk$", "AnyDesk.AnyDesk"),
            k(r"^Webex$", "Cisco.Webex"),
            k(r"^ShareX$", "ShareX.ShareX"),
            k(r"^Greenshot\b", "Greenshot.Greenshot"),
            k(r"^Everything\b", "voidtools.Everything"),
            k(r"^Signal\b", "OpenWhisperSystems.Signal"),
            k(r"^Telegram Desktop\b", "Telegram.TelegramDesktop"),
            k(r"^Docker Desktop$", "Docker.DockerDesktop"),
            k(r"^Postman\b", "Postman.Postman"),
            k(r"^Wireshark\b", "WiresharkFoundation.Wireshark"),
            k(r"^Foxit PDF Reader\b", "Foxit.FoxitReader"),
            k(r"^Microsoft Teams$", "Microsoft.Teams"),
            k(r"^Microsoft Visual Studio Code\b", "Microsoft.VisualStudioCode"),
            k(r"^PowerShell 7\b", "Microsoft.PowerShell"),
            k(r"^Windows Terminal$", "Microsoft.WindowsTerminal"),
            k(r"^Git$", "Git.Git"),
            k(r"^GitHub Desktop$", "GitHub.GitHubDesktop"),
            k(r"^Node\.js$", "OpenJS.NodeJS"),
            k(r"^Java\(TM\)|^Java \d+ Update", "Oracle.JavaRuntimeEnvironment"),
            k(r"^Logi Options\+$", "Logitech.OptionsPlus"),
            k(r"^Malwarebytes\b", "Malwarebytes.Malwarebytes"),
            k(r"^WhatsApp$", "9NKSQGP7F2NH"),
            k(r"^Evernote\b", "evernote.evernote"),
            k(r"^Obsidian$", "Obsidian.Obsidian"),
            k(r"^Notion$", "Notion.Notion"),
            k(r"^Figma$", "Figma.Figma"),
            k(r"^Blender$", "BlenderFoundation.Blender"),
            k(r"^HandBrake$", "HandBrake.HandBrake"),
            k(r"^qBittorrent\b", "qBittorrent.qBittorrent"),
            k(r"^calibre\b", "calibre.calibre"),
            k(r"^Inkscape\b", "Inkscape.Inkscape"),
            k(r"^Krita\b", "KDE.Krita"),
            k(r"^Microsoft PowerToys\b|^PowerToys\b", "Microsoft.PowerToys"),
        ]
    })
}

/// A winget id and its source for a display name, or None. Store ids (no dot) come with the "msstore" source.
pub fn lookup(display_name: &str) -> Option<(String, &'static str)> {
    for known in map() {
        let Some(caps) = known.name.captures(display_name) else { continue };
        let end = caps.get(0).map_or(0, |m| m.end());
        if known.unless_followed_by.as_ref().is_some_and(|x| x.is_match(&display_name[end..])) {
            continue;
        }
        let mut resolved = String::new();
        caps.expand(known.id, &mut resolved);
        let source = if resolved.contains('.') { "winget" } else { "msstore" };
        return Some((resolved, source));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_programs_map_to_stable_ids() {
        for (name, id) in [
            ("Python 3.14.8", "Python.Python.3.14"),
            ("Mozilla Firefox ESR (x64 en-US)", "Mozilla.Firefox.ESR"),
            ("7-Zip 24.08 (x64)", "7zip.7zip"),
            ("Zoom Workplace (64-bit)", "Zoom.Zoom"),
        ] {
            assert_eq!(lookup(name).map(|(i, _)| i).as_deref(), Some(id), "{name}");
        }
        assert_eq!(lookup("Mozilla Firefox (x64 en-US)").unwrap().0, "Mozilla.Firefox");
        assert!(lookup("Mozilla Firefox Developer Edition").is_none());
        assert_eq!(lookup("WhatsApp"), Some(("9NKSQGP7F2NH".into(), "msstore")));
        assert_eq!(lookup("Notepad++ (64-bit x64)"), Some(("Notepad++.Notepad++".into(), "winget")));
        assert!(lookup("Unknown Thing").is_none());
    }
}
