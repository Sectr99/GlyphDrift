//! Start at login: a per-user XDG autostart entry that runs this executable.

use std::path::{Path, PathBuf};

fn entry_path() -> Option<PathBuf> {
    Some(
        crate::config::default_path()?
            .parent()?
            .with_file_name("autostart")
            .join("glyphdrift.desktop"),
    )
}

/// Quoted for a desktop entry's `Exec` key.
fn quote(path: &str) -> String {
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            // Escaped once for the quoting and once for the string value.
            '"' | '`' | '$' => out.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
            '\\' => out.push_str("\\\\\\\\"),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out + "\""
}

/// The file to start: the AppImage or this executable.
fn executable() -> Option<PathBuf> {
    std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
}

fn entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Glyphdrift\nComment=Live wallpaper\n\
         Exec={} --background\nIcon=glyphdrift\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        quote(&exe.display().to_string())
    )
}

/// True if the entry runs this executable.
pub fn enabled() -> bool {
    let (Some(path), Some(exe)) = (entry_path(), executable()) else {
        return false;
    };
    std::fs::read_to_string(path).is_ok_and(|have| have == entry(&exe))
}

pub fn set(on: bool) -> Result<(), String> {
    let path = entry_path().ok_or("no settings folder")?;
    if on {
        let exe = executable().ok_or("cannot locate own executable")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{e}"))?;
        }
        std::fs::write(&path, entry(&exe)).map_err(|e| format!("{e}"))
    } else {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{e}")),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_is_quoted() {
        assert_eq!(quote("/opt/my apps/g"), "\"/opt/my apps/g\"");
        assert_eq!(quote("/a$b%"), "\"/a\\\\$b%%\"");
        assert!(entry(Path::new("/usr/bin/glyphdrift"))
            .contains("\nExec=\"/usr/bin/glyphdrift\" --background\n"));
    }
}
