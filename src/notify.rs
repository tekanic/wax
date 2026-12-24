//! macOS notifications. Inside the installed app they go through the
//! system's notification centre, so they show as Wax with its icon and
//! obey System Settings → Notifications → Wax. A bare binary (cargo run)
//! has no bundle to post from, so it falls back to AppleScript.

use std::sync::Once;

/// True when running from inside an .app bundle.
pub fn in_bundle() -> bool {
    std::env::current_exe().map(|p| p.to_string_lossy().contains(".app/Contents/MacOS/")).unwrap_or(false)
}

/// Ask once for permission to show alerts, sounds and badges. macOS only
/// shows the prompt the first time; later calls return the saved answer.
pub fn request() {
    static ASKED: Once = Once::new();
    if !in_bundle() {
        return;
    }
    ASKED.call_once(|| {
        #[cfg(target_os = "macos")]
        mac::request();
    });
}

/// Post a notification now.
#[cfg(target_os = "macos")]
pub fn show(title: &str, body: &str) {
    if in_bundle() {
        request();
        mac::show(title, body);
        return;
    }
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let script = format!("display notification {} with title {}", q(body), q(title));
    std::process::Command::new("osascript").args(["-e", &script]).output().ok();
}

/// Post a notification now, through the desktop's notification service.
#[cfg(not(target_os = "macos"))]
pub fn show(title: &str, body: &str) {
    if let Err(e) = post(title, body) {
        static TOLD: Once = Once::new();
        TOLD.call_once(|| {
            crate::errlog::record("", &format!("Notifications can't be shown: {e}"));
        });
    }
}

/// Sent over the session bus rather than with notify-send, whose arguments
/// (who wrote, and about what) every user of the computer could read.
#[cfg(not(target_os = "macos"))]
fn post(title: &str, body: &str) -> Result<(), gtk::glib::Error> {
    use gtk::gio::{bus_get_sync, BusType, Cancellable, DBusCallFlags};
    use gtk::glib::{ToVariant, Variant};
    // The body can carry markup; mail must not.
    let body = body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let hints = std::collections::HashMap::from([("desktop-entry".to_string(), "dev.gpui-mail".to_variant())]);
    let actions: Vec<String> = Vec::new();
    // App name, id to replace, icon, title, body, actions, hints, default timeout.
    let args: Variant = ("Wax", 0u32, "dev.gpui-mail", title, body.as_str(), actions, hints, -1i32).to_variant();
    bus_get_sync(BusType::Session, Cancellable::NONE)?.call_sync(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
        "Notify",
        Some(&args),
        None,
        DBusCallFlags::NONE,
        5000,
        Cancellable::NONE,
    )?;
    Ok(())
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    /// Shows a real notification: cargo test -- --ignored notification
    #[test]
    #[ignore]
    fn posts_a_notification() {
        super::post("Wax test", "Tom & Jerry <b>not bold</b>").unwrap();
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNNotificationSound, UNUserNotificationCenter,
    };

    pub fn request() {
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let done = RcBlock::new(|_granted: Bool, _err: *mut NSError| {});
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound | UNAuthorizationOptions::Badge,
            &done,
        );
    }

    pub fn show(title: &str, body: &str) {
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let id = NSString::from_str(&format!("wax-{stamp}"));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        center.addNotificationRequest_withCompletionHandler(&request, None);
    }
}
