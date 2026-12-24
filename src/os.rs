//! What differs between the Mac and Linux: opening files and links, secrets,
//! where data lives, fonts and how shortcuts are written. The rest of Wax
//! asks this module instead of the system.
//!
//! On Linux the reader's web view (WebKitGTK, through wry) can only sit
//! inside an X11 window, so Wax runs through XWayland there. Programs it
//! starts get the session's own environment back.

use anyhow::Result;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
pub use mac::*;
#[cfg(not(target_os = "macos"))]
pub use linux::*;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use anyhow::bail;
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub const DEVICE: &str = "Mac";
    pub const FILES_APP: &str = "Finder";
    pub const SECRETS: &str = "Keychain";

    pub fn prepare() {}

    /// macOS keeps an app to one running copy by itself.
    pub fn already_running() -> bool {
        false
    }

    pub fn start(_: &mut gpui_kit::App) {}

    pub fn data_dir() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join("Library/Application Support/gpui-mail")
    }

    /// Already private to this user.
    pub fn temp_dir() -> PathBuf {
        std::env::temp_dir()
    }

    /// Open a file, folder or link in its usual app.
    pub fn open(what: impl AsRef<OsStr>) -> Result<()> {
        Command::new("/usr/bin/open").arg(what).spawn()?;
        Ok(())
    }

    /// Open a text file in the text editor.
    pub fn edit(path: &Path) -> Result<()> {
        Command::new("/usr/bin/open").arg("-t").arg(path).spawn()?;
        Ok(())
    }

    /// Show a file in its folder.
    pub fn reveal(path: &Path) -> Result<()> {
        Command::new("/usr/bin/open").arg("-R").arg(path).spawn()?;
        Ok(())
    }

    /// Stored through "security -i" so the secret never appears in a process list.
    pub fn secret_set(service: &str, account: &str, label: &str, secret: &str) -> Result<()> {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let mut child = Command::new("security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        writeln!(
            child.stdin.take().unwrap(),
            "add-generic-password -U -s \"{}\" -a \"{}\" -l \"{}\" -w \"{}\"",
            esc(service),
            esc(account),
            esc(label),
            esc(secret)
        )?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("Keychain: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    pub fn secret_lookup(service: &str, account: &str) -> Result<Option<String>> {
        Ok(secret_get(service, account))
    }

    pub fn secret_get(service: &str, account: &str) -> Option<String> {
        let out = Command::new("security").args(["find-generic-password", "-s", service, "-a", account, "-w"]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    }

    pub fn secret_delete(service: &str, account: &str) {
        Command::new("security").args(["delete-generic-password", "-s", service, "-a", account]).output().ok();
    }

    pub fn mono() -> gpui_kit::SharedString {
        "Menlo".into()
    }

    pub fn sans() -> gpui_kit::SharedString {
        "Helvetica".into()
    }

    /// Keystrokes as gpui binds them.
    pub fn keystrokes(keys: &str) -> String {
        keys.to_string()
    }

    /// Shortcut symbols as this system writes them.
    pub fn keys(symbols: &'static str) -> &'static str {
        symbols
    }

    pub fn keys_text(symbols: &str) -> String {
        symbols.to_string()
    }
}

#[cfg(not(target_os = "macos"))]
mod linux {
    use super::*;
    use anyhow::{bail, Context as _};
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    pub const DEVICE: &str = "computer";
    pub const FILES_APP: &str = "your file manager";
    pub const SECRETS: &str = "keyring";

    /// What Wax changes in its own environment, to give back to programs it starts.
    const CHANGED: [&str; 4] = ["WAYLAND_DISPLAY", "GDK_BACKEND", "GDK_SCALE", "GDK_DPI_SCALE"];
    static ORIGINAL: OnceLock<Vec<(&'static str, Option<OsString>)>> = OnceLock::new();

    /// Web views on screen; GTK is polled quickly only while there are some.
    pub static WEB_VIEWS: AtomicUsize = AtomicUsize::new(0);

    /// Choose X11 for gpui and GTK. Call first in main, before any thread starts.
    pub fn prepare() {
        ORIGINAL.set(CHANGED.iter().map(|k| (*k, std::env::var_os(k))).collect()).ok();
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("GDK_DPI_SCALE");
        std::env::set_var("GDK_BACKEND", "x11");
        // The web view is placed in real pixels and zoomed to gpui's scale.
        std::env::set_var("GDK_SCALE", "1");
    }

    /// A command with the session's environment, not Wax's X11 one.
    pub fn command(program: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(program);
        for (key, value) in ORIGINAL.get().into_iter().flatten() {
            match value {
                Some(v) => c.env(key, v),
                None => c.env_remove(key),
            };
        }
        c
    }

    /// Held by the one running copy, and where others ask it to come forward.
    static RUNNING: OnceLock<(std::fs::File, UnixListener)> = OnceLock::new();

    /// True if Wax is already open with this data folder; its window is
    /// asked to come forward. Otherwise this copy becomes the running one.
    pub fn already_running() -> bool {
        match claim(&data_dir()) {
            Ok(Some(held)) => {
                RUNNING.set(held).ok();
                false
            }
            Ok(None) => true,
            // Better a second copy than none.
            Err(e) => {
                eprintln!("could not check for a running Wax: {e}");
                false
            }
        }
    }

    /// The lock and socket in `dir`, or None after asking their holder to show itself.
    fn claim(dir: &Path) -> std::io::Result<Option<(std::fs::File, UnixListener)>> {
        private_dir(dir)?;
        let socket = dir.join("wax.sock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("wax.lock"))?;
        match lock.try_lock() {
            Ok(()) => {
                // Left behind by a copy that has ended.
                std::fs::remove_file(&socket).ok();
                let listener = UnixListener::bind(&socket)?;
                listener.set_nonblocking(true)?;
                Ok(Some((lock, listener)))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                // It may have only just started and not be listening yet.
                for _ in 0..20 {
                    if UnixStream::connect(&socket).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(None)
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Bring the main window forward when another copy was started.
    fn listen(cx: &mut gpui_kit::App) {
        let Some((_, listener)) = RUNNING.get() else { return };
        cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let mut asked = false;
            while listener.accept().is_ok() {
                asked = true;
            }
            if asked {
                cx.update(|cx| {
                    if let Some(main) = crate::child_window::main_window(cx) {
                        main.update(cx, |_, window, _| window.activate_window()).ok();
                    }
                });
            }
        })
        .detach();
    }

    unsafe extern "C" fn x_error(_: *mut x11_dl::xlib::Display, event: *mut x11_dl::xlib::XErrorEvent) -> i32 {
        if std::env::var_os("GPUI_MAIL_DEBUG").is_some() {
            let e = unsafe { &*event };
            eprintln!("X error {} on request {}", e.error_code, e.request_code);
        }
        0
    }

    /// Start GTK (for the web view) and run its events alongside gpui's.
    pub fn start(cx: &mut gpui_kit::App) {
        listen(cx);
        // The rest of the windows only show what the main one holds.
        cx.on_window_closed(|cx, _| {
            let main = crate::child_window::main_window(cx);
            if main.is_some_and(|m| !cx.windows().iter().any(|w| w.window_id() == m.window_id())) {
                cx.quit();
            }
        })
        .detach();
        if std::env::var_os("DISPLAY").is_none() {
            crate::errlog::record("", "HTML mail can't be shown: it needs XWayland, and DISPLAY isn't set");
        }
        if let Err(e) = gtk::init() {
            crate::errlog::record("", &format!("HTML mail can't be shown: GTK didn't start ({e})"));
            return;
        }
        // Closing a window takes the web view's X window with it, and GTK
        // would end the program when that window is then destroyed again.
        if let Ok(xlib) = x11_dl::xlib::Xlib::open() {
            unsafe { (xlib.XSetErrorHandler)(Some(x_error)) };
            std::mem::forget(xlib);
        }
        cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| loop {
            let wait = if WEB_VIEWS.load(Ordering::Relaxed) > 0 { 8 } else { 100 };
            cx.background_executor().timer(Duration::from_millis(wait)).await;
            // Bounded, so a busy page can't hold up the app.
            for _ in 0..64 {
                if !gtk::events_pending() {
                    break;
                }
                gtk::main_iteration_do(false);
            }
        })
        .detach();
    }

    pub fn data_dir() -> PathBuf {
        let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".local/share")
        });
        base.join("gpui-mail")
    }

    /// Where received files go to be opened. /tmp is shared with every user
    /// of the computer; the session's runtime folder is this user's alone.
    pub fn temp_dir() -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| data_dir().join("tmp"))
    }

    /// Create a folder only this user can open, or make it so.
    fn private_dir(dir: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }

    /// Start a program and collect it when it ends.
    fn launch(mut c: Command) -> Result<()> {
        let name = c.get_program().to_string_lossy().to_string();
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().with_context(|| format!("could not run {name}"))?;
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    /// Open a file, folder or link in its usual app.
    pub fn open(what: impl AsRef<OsStr>) -> Result<()> {
        let mut c = command("xdg-open");
        c.arg(what);
        launch(c)
    }

    /// Open a text file in the text editor, whatever its extension opens with.
    pub fn edit(path: &Path) -> Result<()> {
        let editor = command("xdg-mime").args(["query", "default", "text/plain"]).output().ok();
        let editor = editor.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        if editor.is_empty() {
            return open(path);
        }
        let mut c = command("gtk-launch");
        c.arg(editor).arg(path);
        launch(c).or_else(|_| open(path))
    }

    /// Show a file's folder.
    pub fn reveal(path: &Path) -> Result<()> {
        open(path.parent().unwrap_or(path))
    }

    /// Secrets go to the desktop's keyring (GNOME Keyring, KWallet…) with
    /// secret-tool, which reads them from its input, not its arguments.
    pub fn secret_set(service: &str, account: &str, label: &str, secret: &str) -> Result<()> {
        let mut child = command("secret-tool")
            .args(["store", "--label", label, "service", service, "account", account])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("secret-tool (libsecret) isn't installed")?;
        child.stdin.take().unwrap().write_all(secret.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("Keyring: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// Ok(None) when there's no such secret; an error when the keyring is
    /// locked or can't be reached, which doesn't mean you're signed out.
    pub fn secret_lookup(service: &str, account: &str) -> Result<Option<String>> {
        let out = command("secret-tool")
            .args(["lookup", "service", service, "account", account])
            .output()
            .context("secret-tool (libsecret) isn't installed")?;
        let problem = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() && !problem.is_empty() {
            bail!("Keyring: {problem}");
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| out.status.success() && !s.is_empty()))
    }

    pub fn secret_get(service: &str, account: &str) -> Option<String> {
        secret_lookup(service, account).ok().flatten()
    }

    pub fn secret_delete(service: &str, account: &str) {
        command("secret-tool").args(["clear", "service", service, "account", account]).output().ok();
    }

    /// The family fontconfig picks for a generic name.
    fn family(generic: &str, fallback: &str) -> gpui_kit::SharedString {
        let out = command("fc-match").args(["-f", "%{family[0]}", generic]).output().ok();
        let name = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
        name.unwrap_or_else(|| fallback.to_string()).into()
    }

    pub fn mono() -> gpui_kit::SharedString {
        static F: OnceLock<gpui_kit::SharedString> = OnceLock::new();
        F.get_or_init(|| family("monospace", "DejaVu Sans Mono")).clone()
    }

    pub fn sans() -> gpui_kit::SharedString {
        static F: OnceLock<gpui_kit::SharedString> = OnceLock::new();
        F.get_or_init(|| family("sans-serif", "DejaVu Sans")).clone()
    }

    /// Keystrokes as gpui binds them: the Mac's cmd is ctrl here, since
    /// desktops keep the Super key for themselves.
    pub fn keystrokes(keys: &str) -> String {
        keys.split(' ')
            .map(|stroke| {
                let parts: Vec<&str> = stroke.split('-').collect();
                let last = parts.len() - 1;
                parts.iter().enumerate().map(|(i, p)| if i < last && *p == "cmd" { "ctrl" } else { p }).collect::<Vec<_>>().join("-")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// "⌘⇧A" → "Ctrl+Shift+A".
    pub fn keys_text(symbols: &str) -> String {
        symbols.replace("⇧⌘", "⌘⇧").replace("⌥⌘", "⌘⌥").replace(['⌘', '⌃'], "Ctrl+").replace('⇧', "Shift+").replace('⌥', "Alt+")
    }

    pub fn keys(symbols: &'static str) -> &'static str {
        static SEEN: OnceLock<Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
        let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        *seen.entry(symbols).or_insert_with(|| Box::leak(keys_text(symbols).into_boxed_str()))
    }

    #[cfg(test)]
    mod tests {
        use super::{claim, keys_text, keystrokes};

        #[test]
        fn a_second_copy_calls_the_first() {
            let dir = std::env::temp_dir().join(format!("wax-one-copy-{}", std::process::id()));
            let first = claim(&dir).unwrap().expect("the first copy runs");
            assert!(claim(&dir).unwrap().is_none());
            assert!(first.1.accept().is_ok(), "the first copy was asked to show itself");
            drop(first);
            assert!(claim(&dir).unwrap().is_some(), "a leftover socket doesn't get in the way");
            std::fs::remove_dir_all(&dir).ok();
        }

        #[test]
        fn mac_shortcuts_become_ctrl() {
            assert_eq!(keystrokes("cmd-shift-a"), "ctrl-shift-a");
            assert_eq!(keystrokes("shift-cmd-backspace"), "shift-ctrl-backspace");
            assert_eq!(keystrokes("cmd-="), "ctrl-=");
            assert_eq!(keystrokes("g i"), "g i");
            assert_eq!(keys_text("⇧⌘⌫"), "Ctrl+Shift+⌫");
            assert_eq!(keys_text("⌘B/⌘I"), "Ctrl+B/Ctrl+I");
            assert_eq!(keys_text("j/k"), "j/k");
        }
    }
}
