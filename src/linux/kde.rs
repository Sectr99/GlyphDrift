//! The Plasma wallpaper plugin (`linux/plasma-wallpaper`). Plasma draws its wallpaper and
//! icons in one opaque window above our layer surface; the plugin makes that window
//! transparent. Only installed and selected when the user asks, from the settings window,
//! which can also put the previous wallpaper back. A KWin script (`linux/kwin-script.js`),
//! loaded while we run, keeps the desktop above our surface and reports fullscreen apps.

use std::path::PathBuf;

use gtk4::gio;
use gtk4::glib::{self, variant::ToVariant};

use super::gnome::Status;

const ID: &str = "com.sectr99.glyphdrift";
const DEFAULT: &str = "org.kde.image";
const FILES: [(&str, &str); 2] = [
    (
        "metadata.json",
        include_str!("../../linux/plasma-wallpaper/metadata.json"),
    ),
    (
        "contents/ui/main.qml",
        include_str!("../../linux/plasma-wallpaper/contents/ui/main.qml"),
    ),
];

/// Plasma on Wayland, with our layer surface below its desktop.
fn is_plasma() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("kde")))
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("GLYPHDRIFT_BACKEND").map_or(true, |b| b != "x11")
}

fn user_dir() -> PathBuf {
    glib::user_data_dir().join("plasma/wallpapers").join(ID)
}

/// Whether the package or an earlier run put it on disk.
fn installed() -> bool {
    user_dir().join(FILES[1].0).exists()
        || glib::system_data_dirs()
            .iter()
            .any(|d| d.join("plasma/wallpapers").join(ID).exists())
}

fn call(
    name: &str,
    path: &str,
    interface: &str,
    method: &str,
    args: glib::Variant,
) -> Result<glib::Variant, String> {
    gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        .and_then(|bus| {
            bus.call_sync(
                Some(name),
                path,
                interface,
                method,
                Some(&args),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                3000,
                gio::Cancellable::NONE,
            )
        })
        .map(|reply| match reply.n_children() {
            0 => reply,
            _ => reply.child_value(0),
        })
        .map_err(|e| format!("{e}"))
}

/// Run a Plasma desktop script; what it printed.
fn script(text: &str) -> Result<String, String> {
    call(
        "org.kde.plasmashell",
        "/PlasmaShell",
        "org.kde.PlasmaShell",
        "evaluateScript",
        (text,).to_variant(),
    )?
    .get()
    .ok_or_else(|| "unexpected reply from Plasma".into())
}

const KWIN_SCRIPT: &str = include_str!("../../linux/kwin-script.js");
const KWIN_SCRIPT_NAME: &str = "glyphdrift";

fn scripting(method: &str, args: glib::Variant) -> Result<glib::Variant, String> {
    call(
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
        method,
        args,
    )
}

/// Load the KWin script; it stays until `stop` or the end of the session.
pub fn start() {
    if !is_plasma() {
        return;
    }
    let load = || {
        stop(); // one a crash left behind
                // KWin reads it from disk when it starts.
        let path = glib::user_runtime_dir().join("glyphdrift-kwin.js");
        std::fs::write(&path, KWIN_SCRIPT).map_err(|e| format!("{}: {e}", path.display()))?;
        let path = path.to_str().ok_or("unusable runtime folder")?;
        scripting("loadScript", (path, KWIN_SCRIPT_NAME).to_variant())?;
        // Runs every loaded script that isn't running yet. Not our script's own `run`: its
        // address is a number that KWin can give to two scripts after one is unloaded.
        scripting("start", ().to_variant())
    };
    if let Err(e) = load() {
        log!("KWin script: {e}");
    }
}

pub fn stop() {
    if is_plasma() {
        let _ = scripting("unloadScript", (KWIN_SCRIPT_NAME,).to_variant()); // may not be loaded
    }
}

/// Identifies the running plasmashell; a restart or new login changes it.
fn shell() -> Option<String> {
    let bus = |method, arg: &str| {
        call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            (arg,).to_variant(),
        )
        .ok()
    };
    let owner: String = bus("GetNameOwner", "org.kde.plasmashell")?.get()?;
    let pid: u32 = bus("GetConnectionUnixProcessID", &owner)?.get()?;
    Some(format!("{owner}/{pid}"))
}

/// A desktop (one per screen, and per activity) and its wallpaper plugin.
#[derive(Clone, Debug, PartialEq)]
struct Desktop {
    id: u32,
    /// -1 when its screen isn't connected.
    screen: i32,
    plugin: String,
}

fn desktops() -> Result<Vec<Desktop>, String> {
    script(
        "desktops().forEach(d => print(d.id + ' ' + d.screen + ' ' + d.wallpaperPlugin + '\\n'))",
    )
    .map(|s| parse(&s))
}

fn parse(printed: &str) -> Vec<Desktop> {
    printed
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            Some(Desktop {
                id: words.next()?.parse().ok()?,
                screen: words.next()?.parse().ok()?,
                plugin: words.next().unwrap_or(DEFAULT).into(),
            })
        })
        .collect()
}

/// What `install` replaced, kept next to the config.
#[derive(Debug, Default, PartialEq)]
struct Record {
    /// The plasmashell that still needs restarting.
    shell: String,
    /// Each desktop's wallpaper plugin before ours. Plasma keeps their settings itself.
    before: Vec<(u32, String)>,
}

impl Record {
    fn path() -> Option<PathBuf> {
        Some(crate::config::default_path()?.with_file_name("plasma-wallpaper"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(Self::default, |s| Self::parse(&s))
    }

    fn parse(text: &str) -> Self {
        let mut record = Self::default();
        for (key, value) in text.lines().filter_map(|l| l.split_once(' ')) {
            // The names end up in a script.
            let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
            if key == "shell" {
                record.shell = value.into();
            } else if let (Ok(id), true) = (key.parse(), value.chars().all(plain)) {
                record.before.push((id, value.into()));
            }
        }
        record
    }

    fn save(&self) -> Result<(), String> {
        let path = Self::path().ok_or("no config folder")?;
        let mut text = format!("shell {}\n", self.shell);
        for (id, plugin) in &self.before {
            text += &format!("{id} {plugin}\n");
        }
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Note the wallpapers about to be replaced.
    fn add(&mut self, desktops: &[Desktop]) {
        for d in desktops.iter().filter(|d| d.plugin != ID) {
            self.before.retain(|(id, _)| *id != d.id);
            self.before.push((d.id, d.plugin.clone()));
        }
    }

    fn restore_script(&self) -> String {
        let before: Vec<String> = self
            .before
            .iter()
            .map(|(id, plugin)| format!("{id}: '{plugin}'"))
            .collect();
        format!(
            "const before = {{{}}}; desktops().forEach(d => {{ if (d.wallpaperPlugin == '{ID}') \
             d.wallpaperPlugin = before[d.id] || '{DEFAULT}'; }})",
            before.join(", ")
        )
    }
}

pub fn status() -> Status {
    if !is_plasma() {
        return Status::Fine;
    }
    // Plasma 5's wallpaper plugins are written differently.
    if std::env::var("KDE_SESSION_VERSION").is_ok_and(|v| v.parse().is_ok_and(|v: u32| v < 6)) {
        return Status::Unsupported;
    }
    let Ok(desktops) = desktops() else {
        return Status::Fine; // KWin without Plasma's desktop: nothing covers us
    };
    if !installed() || desktops.iter().any(|d| d.screen >= 0 && d.plugin != ID) {
        Status::Missing
    } else if shell().is_some_and(|s| s == Record::load().shell) {
        Status::NeedsLogin
    } else {
        Status::Fine
    }
}

/// Whether some desktop shows our plugin, so there's something to restore.
pub fn in_use() -> bool {
    is_plasma() && desktops().is_ok_and(|d| d.iter().any(|d| d.plugin == ID))
}

/// Install for this user (unless the package did) and select it on every desktop.
pub fn install() -> Result<(), String> {
    if !installed() {
        write_files()?;
    }
    let mut record = Record::load();
    record.add(&desktops()?);
    record.shell = shell().unwrap_or_default();
    record.save()?;
    script(&format!(
        "desktops().forEach(d => {{ d.wallpaperPlugin = '{ID}'; }})"
    ))
    .map(drop)
}

/// Put back the wallpapers `install` replaced.
pub fn restore() -> Result<(), String> {
    script(&Record::load().restore_script())?;
    if let Some(p) = Record::path() {
        let _ = std::fs::remove_file(p); // may not exist
    }
    Ok(())
}

fn write_files() -> Result<(), String> {
    for (name, text) in FILES {
        let path = user_dir().join(name);
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, text))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// Bring a copy we installed for this user up to date; it loads at the next login.
pub fn update() {
    let stale = FILES.iter().any(|(name, text)| {
        std::fs::read_to_string(user_dir().join(name)).is_ok_and(|have| have != *text)
    });
    if stale {
        if let Err(e) = write_files() {
            log!("Plasma wallpaper: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_has_the_id_the_app_selects() {
        assert!(FILES[0].1.contains(&format!("\"Id\": \"{ID}\"")));
        assert!(KWIN_SCRIPT.contains(super::super::BUS_NAME));
    }

    #[test]
    fn remembers_and_restores_wallpapers() {
        let now = parse(&format!(
            "1 0 org.kde.color\n27 1 {ID}\n30 -1 org.kde.image\n"
        ));
        assert_eq!(now.len(), 3);
        assert_eq!(now[2].screen, -1);
        let mut record = Record::parse("shell :1.5/42\n27 org.kde.slideshow\n1 org.kde.image\n");
        assert_eq!(record.shell, ":1.5/42");
        record.add(&now);
        // Ours never replaces what was there before it.
        let script = record.restore_script();
        assert!(script.contains("27: 'org.kde.slideshow'"));
        assert!(script.contains("1: 'org.kde.color'"));
        assert!(!script.contains("1: 'org.kde.image'"));
    }

    #[test]
    fn a_record_cannot_inject_script() {
        assert_eq!(Record::parse("1 a'; evil()\nx org.kde.image\n").before, []);
    }
}
