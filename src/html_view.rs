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

pub struct HtmlView {
    webview: Option<Rc<WebView>>,
    /// (mailbox, id, images allowed) of the document currently loaded.
    loaded: Option<(String, String, bool)>,
    last_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    visible: bool,
}

impl HtmlView {
    pub fn new() -> Self {
        Self { webview: None, loaded: None, last_bounds: Rc::new(Cell::new(None)), visible: false }
    }

    /// Show `html` for message `key`, creating the view on first use.
    pub fn show(&mut self, key: (String, String), html: &str, allow_images: bool, window: &Window) {
        let key = (key.0, key.1, allow_images);
        match &self.webview {
            None => {
                let built = WebViewBuilder::new()
                    .with_html(prepare(html, allow_images))
                    .with_bounds(rect(0., 0., 1., 1.))
                    .with_devtools(false)
                    .with_javascript_disabled()
                    .with_navigation_handler(|url| {
                        if stays_in_view(&url) {
                            return true;
                        }
                        open_external(&url);
                        false
                    })
                    .with_new_window_req_handler(|url, _| {
                        open_external(&url);
                        NewWindowResponse::Deny
                    })
                    .build_as_child(window);
                match built {
                    Ok(webview) => {
                        self.webview = Some(Rc::new(webview));
                        self.loaded = Some(key);
                        self.last_bounds.set(None);
                        self.visible = true;
                    }
                    Err(err) => eprintln!("could not create HTML view: {err}"),
                }
            }
            Some(webview) => {
                if self.loaded.as_ref() != Some(&key) {
                    webview.load_html(&prepare(html, allow_images)).ok();
                    self.loaded = Some(key);
                }
                if !self.visible {
                    webview.set_visible(true).ok();
                    self.visible = true;
                }
            }
        }
    }

    pub fn hide(&mut self) {
        if let (Some(webview), true) = (&self.webview, self.visible) {
            webview.set_visible(false).ok();
            webview.focus_parent().ok();
            self.visible = false;
        }
    }

    /// An element that fills its space and keeps the web view over it.
    pub fn placeholder(&self) -> impl IntoElement {
        let webview = self.webview.clone();
        let last = self.last_bounds.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, _, _| {
                let Some(webview) = &webview else { return };
                if last.get() != Some(bounds) {
                    last.set(Some(bounds));
                    webview
                        .set_bounds(rect(
                            f32::from(bounds.origin.x) as f64,
                            f32::from(bounds.origin.y) as f64,
                            f32::from(bounds.size.width) as f64,
                            f32::from(bounds.size.height) as f64,
                        ))
                        .ok();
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

/// True when the HTML references remote images that the strict policy blocks.
pub fn has_remote_images(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("src=\"http") || lower.contains("src='http") || lower.contains("url(http")
        || lower.contains("src=http")
}

/// Put the CSP and base styles first, ahead of anything in the mail.
fn prepare(html: &str, allow_images: bool) -> String {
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
    format!("{doctype}<html><head><meta charset=\"utf-8\">{csp}{BASE_STYLE}{rest}")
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
        std::process::Command::new("open").arg(url).spawn().ok();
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
            let doc = prepare(mail, false);
            assert!(csp_at(&doc) < doc.find(mail).unwrap(), "{doc}");
            assert!(doc.starts_with("<!DOCTYPE html><html><head>"));
        }
    }

    #[test]
    fn keeps_the_mails_doctype_first() {
        let doc = prepare("\u{feff}  <!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0\"><html>x</html>", false);
        assert!(doc.starts_with("<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0\"><html><head>"));
        assert_eq!(doc.matches("DOCTYPE").count(), 1);
    }

    #[test]
    fn disables_refresh_and_other_http_equiv() {
        let doc = prepare("<META HTTP-EQUIV=\"refresh\" content=\"0;url=https://x\"><meta http-equiv=Set-Cookie>", false);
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
}
