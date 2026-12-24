//! Native WebKit view (via wry) for HTML email, laid over the reader pane.
//!
//! GPUI has no HTML engine, so the reader reserves a rectangle with a
//! `canvas` element and this view is positioned on top of it every frame.
//!
//! Safety defaults for mail:
//! - JavaScript is off, and a Content-Security-Policy placed ahead of the
//!   mail's own markup blocks every remote load (images, fonts, CSS), so
//!   tracking pixels never fire;
//! - the mail's `http-equiv` meta tags are disabled, so it can't refresh
//!   or redirect itself;
//! - navigation inside the view is refused; http(s)/mailto links open in
//!   the default browser or mail handler instead.

use gpui_kit::*;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wry::{
    dpi::{LogicalPosition, LogicalSize},
    NewWindowResponse, Rect, WebView, WebViewBuilder,
};

/// Blocks scripts and all remote loads.
const CSP_STRICT: &str = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
    style-src 'unsafe-inline'; img-src data:; font-src data:\">";

/// Same, but lets images (only images) load over HTTPS.
const CSP_IMAGES: &str = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
    style-src 'unsafe-inline'; img-src data: https:; font-src data:\">";

const BASE_STYLE: &str = "<style>html{background:#ffffff;color:#111;}\
    body{margin:20px;font:14px -apple-system,BlinkMacSystemFont,Helvetica,sans-serif;\
    word-wrap:break-word;}img{max-width:100%;height:auto;}</style>";

const NO_LINKS_STYLE: &str = "<style>a,a *{pointer-events:none!important;cursor:default!important;\
    color:inherit!important;text-decoration:none!important;}</style>";

pub struct HtmlView {
    webview: Option<Rc<WebView>>,
    /// (mailbox, id, images allowed) of the document currently loaded.
    loaded: Option<(String, String, bool, bool)>,
    last_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    visible: bool,
    links: Arc<AtomicBool>,
}

impl Drop for HtmlView {
    fn drop(&mut self) {
        self.set_shown(false);
    }
}

impl HtmlView {
    pub fn new() -> Self {
        Self {
            webview: None,
            loaded: None,
            last_bounds: Rc::new(Cell::new(None)),
            visible: false,
            links: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Show `html` for message `key`, creating the view on first use.
    pub fn show(&mut self, key: (String, String), html: &str, allow_images: bool, links: bool, window: &Window) {
        let key = (key.0, key.1, allow_images, links);
        self.links.store(links, Ordering::Relaxed);
        let (nav, popup) = (self.links.clone(), self.links.clone());
        match &self.webview {
            None => {
                #[cfg(not(target_os = "macos"))]
                if parent(window).0.window == 0 || !gtk::is_initialized() {
                    return;
                }
                let built = WebViewBuilder::new()
                    .with_html(prepare(html, allow_images, links))
                    .with_bounds(rect(0., 0., 1., 1.))
                    .with_devtools(false)
                    .with_javascript_disabled()
                    .with_navigation_handler(move |url| {
                        if stays_in_view(&url) {
                            return true;
                        }
                        if nav.load(Ordering::Relaxed) {
                            open_external(&url);
                        }
                        false
                    })
                    .with_new_window_req_handler(move |url, _| {
                        if popup.load(Ordering::Relaxed) {
                            open_external(&url);
                        }
                        NewWindowResponse::Deny
                    })
                    .build_as_child(&parent(window));
                match built {
                    Ok(webview) => {
                        #[cfg(not(target_os = "macos"))]
                        pass_keys_on(&webview);
                        self.webview = Some(Rc::new(webview));
                        self.loaded = Some(key);
                        self.last_bounds.set(None);
                        self.set_shown(true);
                    }
                    Err(err) => eprintln!("could not create HTML view: {err}"),
                }
            }
            Some(webview) => {
                if self.loaded.as_ref() != Some(&key) {
                    webview.load_html(&prepare(html, allow_images, links)).ok();
                    self.loaded = Some(key);
                }
                if !self.visible {
                    webview.set_visible(true).ok();
                    self.set_shown(true);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn copy_selection(&self) -> bool {
        use objc2::runtime::AnyObject;
        use objc2::{msg_send, sel};
        use wry::WebViewExtMacOS;
        let Some(webview) = self.webview.as_ref().filter(|_| self.visible) else { return false };
        let wk = webview.webview();
        let window = webview.ns_window();
        unsafe {
            let first: Option<&AnyObject> = msg_send![&*window, firstResponder];
            let Some(first) = first else { return false };
            let is_view: bool = msg_send![first, respondsToSelector: sel!(isDescendantOf:)];
            if !is_view {
                return false;
            }
            let inside: bool = msg_send![first, isDescendantOf: &*wk];
            if !inside {
                return false;
            }
            let _: () = msg_send![&*wk, copy: Option::<&AnyObject>::None];
        }
        true
    }

    /// The message's own selection holds the X11 primary selection from the
    /// moment you make it until you select something elsewhere.
    #[cfg(not(target_os = "macos"))]
    pub fn copy_selection(&self) -> bool {
        use gtk::gdk::ffi::{gdk_atom_intern_static_string, gdk_selection_owner_get};
        use webkit2gtk::WebViewExt;
        use wry::WebViewExtUnix;
        let Some(webview) = self.webview.as_ref().filter(|_| self.visible) else { return false };
        let ours = unsafe { !gdk_selection_owner_get(gdk_atom_intern_static_string(c"PRIMARY".as_ptr())).is_null() };
        if ours {
            webview.webview().execute_editing_command("Copy");
        }
        ours
    }

    /// Track whether the view is on screen.
    fn set_shown(&mut self, visible: bool) {
        #[cfg(not(target_os = "macos"))]
        if visible != self.visible {
            if visible {
                crate::os::WEB_VIEWS.fetch_add(1, Ordering::Relaxed);
            } else {
                crate::os::WEB_VIEWS.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.visible = visible;
    }

    pub fn hide(&mut self) {
        if let (Some(webview), true) = (&self.webview, self.visible) {
            webview.set_visible(false).ok();
            webview.focus_parent().ok();
            self.set_shown(false);
        }
    }

    /// An element that fills its space and keeps the web view over it.
    pub fn placeholder(&self) -> impl IntoElement {
        let webview = self.webview.clone();
        let last = self.last_bounds.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                let Some(webview) = &webview else { return };
                if last.get() != Some(bounds) {
                    last.set(Some(bounds));
                    webview
                        .set_bounds(placed(window, 
                            f32::from(bounds.origin.x) as f64,
                            f32::from(bounds.origin.y) as f64,
                            f32::from(bounds.size.width) as f64,
                            f32::from(bounds.size.height) as f64,
                        ))
                        .ok();
                    #[cfg(target_os = "macos")]
                    let _ = &cx;
                    #[cfg(not(target_os = "macos"))]
                    {
                        webview.zoom(window.scale_factor() as f64).ok();
                        // X11 leaves a hole where the view was until gpui draws
                        // again, so draw once GTK has moved it.
                        window
                            .spawn(cx, async move |cx| {
                                for wait in [60, 250] {
                                    cx.background_executor().timer(std::time::Duration::from_millis(wait)).await;
                                    cx.update(|window, _| window.refresh()).ok();
                                }
                            })
                            .detach();
                    }
                }
            },
        )
        .size_full()
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(w.max(1.), h.max(1.)).into(),
    }
}

/// X11 gives a key to the window under the pointer when it's inside the
/// focused one, so Wax's shortcuts would stop whenever the pointer rests on
/// a message. The view's windows don't ask for keys, so they go to gpui.
#[cfg(not(target_os = "macos"))]
fn pass_keys_on(webview: &WebView) {
    use gtk::gdk::EventMask;
    use gtk::prelude::WidgetExt;
    use wry::WebViewExtUnix;
    // GTK doesn't list the view's window among the outer one's children.
    let view = webview.webview();
    for w in [view.toplevel().and_then(|t| t.window()), view.window()].into_iter().flatten() {
        w.set_events(w.events() & !(EventMask::KEY_PRESS_MASK | EventMask::KEY_RELEASE_MASK));
    }
}

#[cfg(target_os = "macos")]
fn placed(_: &Window, x: f64, y: f64, w: f64, h: f64) -> Rect {
    rect(x, y, w, h)
}

/// GTK runs unscaled (see os.rs), so the view is placed in real pixels.
#[cfg(not(target_os = "macos"))]
fn placed(window: &Window, x: f64, y: f64, w: f64, h: f64) -> Rect {
    let s = window.scale_factor() as f64;
    rect(x * s, y * s, w * s, h * s)
}

#[cfg(target_os = "macos")]
fn parent(window: &Window) -> &Window {
    window
}

/// gpui hands out its X11 window as an XCB handle; wry wants the same
/// window's id as an Xlib one.
#[cfg(not(target_os = "macos"))]
struct XlibParent(wry::raw_window_handle::XlibWindowHandle);

#[cfg(not(target_os = "macos"))]
impl wry::raw_window_handle::HasWindowHandle for XlibParent {
    fn window_handle(&self) -> Result<wry::raw_window_handle::WindowHandle<'_>, wry::raw_window_handle::HandleError> {
        // Valid while gpui's window is, which the view lives inside.
        Ok(unsafe { wry::raw_window_handle::WindowHandle::borrow_raw(self.0.into()) })
    }
}

#[cfg(not(target_os = "macos"))]
fn parent(window: &Window) -> XlibParent {
    use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle, XlibWindowHandle};
    let id = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Xcb(h)) => h.window.get() as _,
        Ok(RawWindowHandle::Xlib(h)) => h.window,
        _ => 0,
    };
    XlibParent(XlibWindowHandle::new(id))
}

/// True when the HTML references remote images that the strict policy blocks.
pub fn has_remote_images(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("src=\"http") || lower.contains("src='http") || lower.contains("url(http")
        || lower.contains("src=http")
}

pub fn plain_html(text: &str, bg: Rgba, fg: Rgba) -> String {
    let css = |c: Rgba| {
        format!("#{:02x}{:02x}{:02x}", (c.r * 255.).round() as u8, (c.g * 255.).round() as u8, (c.b * 255.).round() as u8)
    };
    let body = linkify(text);
    format!(
        "<style>html{{background:{bg};color:{fg};}}body{{margin:4px 8px 24px;max-width:760px;\
         line-height:1.45;white-space:pre-wrap;}}</style><body>{body}</body>",
        bg = css(bg),
        fg = css(fg)
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn link_at(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    let lower = rest.get(..8).unwrap_or(rest).to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.")) {
        return None;
    }
    if text[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '/' || c == '.' || c == '@') {
        return None;
    }
    let mut end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"')).unwrap_or(rest.len());
    while end > 0 && rest[..end].ends_with(['.', ',', ';', ':', '!', '?', ')', ']', '\'']) {
        let opens = rest[..end].matches('(').count();
        if rest[..end].ends_with(')') && opens >= rest[..end].matches(')').count() {
            break;
        }
        end -= 1;
    }
    let min = if lower.starts_with("www.") { 5 } else { lower.find("//").unwrap_or(0) + 3 };
    (end >= min).then_some(end)
}

fn linkify(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut plain = 0;
    let mut i = 0;
    while i < text.len() {
        if let Some(len) = link_at(text, i) {
            let url = &text[i..i + len];
            let href = if url.to_ascii_lowercase().starts_with("www.") { format!("https://{url}") } else { url.to_string() };
            out.push_str(&escape(&text[plain..i]));
            out.push_str(&format!("<a href=\"{}\">{}</a>", escape(&href), escape(url)));
            i += len;
            plain = i;
        } else {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out.push_str(&escape(&text[plain..]));
    out
}

/// Put the CSP and base styles first, ahead of anything in the mail.
fn prepare(html: &str, allow_images: bool, links: bool) -> String {
    let csp = if allow_images { CSP_IMAGES } else { CSP_STRICT };
    let body = defuse(html);
    let trimmed = body.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    let (doctype, rest) = match trimmed.get(..9) {
        Some(start) if start.eq_ignore_ascii_case("<!doctype") => match trimmed.find('>') {
            Some(end) => trimmed.split_at(end + 1),
            None => ("<!DOCTYPE html>", trimmed),
        },
        _ => ("<!DOCTYPE html>", trimmed),
    };
    let no_links = if links { "" } else { NO_LINKS_STYLE };
    format!("{doctype}<html><head><meta charset=\"utf-8\">{csp}{BASE_STYLE}{no_links}{rest}")
}

/// Rename every `http-equiv` in the message, so no `<meta http-equiv>` in
/// the mail can override our Content-Security-Policy or redirect the view.
/// Blunt on purpose: it also changes the word in visible text, which is
/// rare and harmless, while parsing HTML to find only real attributes is
/// where tricks hide.
fn defuse(html: &str) -> String {
    const NAME: &str = "http-equiv";
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut from = 0;
    while let Some(at) = lower[from..].find(NAME) {
        let at = from + at;
        out.push_str(&html[from..at]);
        out.push_str("data-wax-equiv");
        from = at + NAME.len();
    }
    out.push_str(&html[from..]);
    out
}

/// Navigation the viewer allows: the message itself and anchors within it.
/// Everything else (links, redirects, forms) opens in the browser or not
/// at all.
fn stays_in_view(url: &str) -> bool {
    url == "about:blank" || url.starts_with("about:blank#")
}

fn open_external(url: &str) {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:") {
        crate::os::open(url).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::{prepare, stays_in_view};

    fn csp_at(doc: &str) -> usize {
        doc.find("Content-Security-Policy").unwrap()
    }

    #[test]
    fn csp_comes_before_the_mail() {
        for mail in [
            "<!--<head>--><script>x()</script><img src=https://t/p.gif>",
            "<html><body><header>hi</header><img src=https://t/p.gif></body></html>",
            "<img src=https://t/p.gif><html><head></head></html>",
            "plain <b>fragment</b>",
        ] {
            let doc = prepare(mail, false, true);
            assert!(csp_at(&doc) < doc.find(mail).unwrap(), "{doc}");
            assert!(doc.starts_with("<!DOCTYPE html><html><head>"));
        }
    }

    #[test]
    fn keeps_the_mails_doctype_first() {
        let doc = prepare("\u{feff}  <!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0\"><html>x</html>", false, true);
        assert!(doc.starts_with("<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0\"><html><head>"));
        assert_eq!(doc.matches("DOCTYPE").count(), 1);
    }

    #[test]
    fn disables_refresh_and_other_http_equiv() {
        let doc = prepare("<META HTTP-EQUIV=\"refresh\" content=\"0;url=https://x\"><meta http-equiv=Set-Cookie>", false, true);
        assert_eq!(doc.to_ascii_lowercase().matches("http-equiv").count(), 1);
        assert!(doc.contains("<META data-wax-equiv=\"refresh\""));
        assert!(doc.contains("<meta data-wax-equiv=Set-Cookie>"));
    }

    #[test]
    fn only_the_document_itself_stays_in_view() {
        assert!(stays_in_view("about:blank"));
        assert!(stays_in_view("about:blank#section"));
        assert!(!stays_in_view("data:text/html,<p>hi"));
        assert!(!stays_in_view("about:srcdoc"));
        assert!(!stays_in_view("https://example.com"));
    }

    #[test]
    fn plain_text_links_are_clickable() {
        let h = super::linkify("See https://erblue.com/loms, or www.example.com. Not a@www.x.com <b>");
        assert!(h.contains(r#"<a href="https://erblue.com/loms">https://erblue.com/loms</a>,"#), "{h}");
        assert!(h.contains(r#"<a href="https://www.example.com">www.example.com</a>."#), "{h}");
        assert!(!h.contains("www.x.com</a>"), "{h}");
        assert!(h.contains("&lt;b&gt;"), "{h}");
        let h = super::linkify("(https://x.com/a_(b)) and https://");
        assert!(h.contains(r#"href="https://x.com/a_(b)""#), "{h}");
        assert!(!h.contains(r#"href="https://""#), "{h}");
    }

    #[test]
    fn flagged_mail_has_its_links_switched_off() {
        assert!(super::prepare("<a href=\"https://x\">x</a>", false, false).contains("pointer-events:none"));
        assert!(!super::prepare("<a href=\"https://x\">x</a>", false, true).contains("pointer-events:none"));
    }
}
