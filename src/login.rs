//! Open at login: a LaunchAgent in ~/Library/LaunchAgents that opens the
//! installed app when you sign in. Turning it off removes the file. On
//! Linux, an entry in ~/.config/autostart does the same.

use anyhow::Result;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
use anyhow::anyhow;

#[cfg(target_os = "macos")]
const LABEL: &str = "dev.gpui-mail.open-at-login";

#[cfg(target_os = "macos")]
fn agent_file() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

#[cfg(not(target_os = "macos"))]
fn agent_file() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let base = base.unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("autostart/dev.gpui-mail.desktop")
}

/// The .app this binary runs from, if any.
#[cfg(target_os = "macos")]
pub fn app_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(PathBuf::from)
}

pub fn enabled() -> bool {
    agent_file().exists()
}

pub fn set(on: bool) -> Result<()> {
    let file = agent_file();
    if !on {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&file, entry()?)?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn entry() -> Result<String> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    // An update replaced the file this copy runs from; the new one has its name.
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
    // Quoted as the desktop entry spec asks.
    let exe = exe.replace('\\', r"\\\\").replace('"', r#"\\""#).replace('$', r"\\$").replace('`', r"\\`").replace('%', "%%");
    Ok(format!("[Desktop Entry]\nType=Application\nName=Wax\nExec=\"{exe}\"\nIcon=dev.gpui-mail\nTerminal=false\n"))
}

#[cfg(target_os = "macos")]
fn entry() -> Result<String> {
    let app = app_path().ok_or_else(|| anyhow!("Open at login works from the installed app (scripts/install.sh)"))?;
    let app = app.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;");
    Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array><string>/usr/bin/open</string><string>-a</string><string>{app}</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
    ))
}
