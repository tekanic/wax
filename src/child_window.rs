use super::*;
use crate::html_view::HtmlView;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildKind {
    Compose,
    Settings,
}

pub struct ChildWindow {
    app: WeakEntity<MailApp>,
    kind: ChildKind,
    html: HtmlView,
    resized: u64,
    _bounds: Subscription,
}

impl ChildKind {
    fn default_size(self) -> Size<Pixels> {
        match self {
            ChildKind::Compose => size(px(1000.), px(760.)),
            ChildKind::Settings => size(px(1100.), px(760.)),
        }
    }

    fn min_size(self) -> Size<Pixels> {
        match self {
            ChildKind::Compose => size(px(520.), px(420.)),
            ChildKind::Settings => size(px(720.), px(480.)),
        }
    }

    fn size_file(self) -> std::path::PathBuf {
        crate::files::data_dir().join(match self {
            ChildKind::Compose => "compose-window.txt",
            ChildKind::Settings => "settings-window.txt",
        })
    }
}

/// "W H" as written by `save_size`, held to the window's minimum.
pub fn decode_size(text: &str, min: Size<Pixels>) -> Option<Size<Pixels>> {
    let n: Vec<f32> = text.split_whitespace().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [w, h] = n[..] else { return None };
    if !(w.is_finite() && h.is_finite()) {
        return None;
    }
    Some(size(px(w.max(min.width.as_f32())), px(h.max(min.height.as_f32()))))
}

fn saved_size(kind: ChildKind) -> Option<Size<Pixels>> {
    decode_size(&std::fs::read_to_string(kind.size_file()).ok()?, kind.min_size())
}

fn save_size(kind: ChildKind, s: Size<Pixels>) {
    let text = format!("{} {}\n", s.width.as_f32().round(), s.height.as_f32().round());
    if std::fs::read_to_string(kind.size_file()).ok().as_deref() != Some(text.as_str()) {
        std::fs::create_dir_all(crate::files::data_dir()).ok();
        std::fs::write(kind.size_file(), text).ok();
    }
}

impl Render for ChildWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.kind;
        let html = &mut self.html;
        self.app
            .update(cx, |app, cx| app.render_child(kind, html, window, cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

pub fn main_window(cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<about::MainWindow>().map(|m| m.0)
}

pub fn close(handle: AnyWindowHandle, cx: &mut App) {
    handle.update(cx, |_, window, _| window.remove_window()).ok();
}

pub fn open(app: WeakEntity<MailApp>, kind: ChildKind, title: String, cx: &mut App) -> Option<AnyWindowHandle> {
    let over = main_window(cx).and_then(|main| {
        main.update(cx, |_, window, cx| {
            let display = window.display(cx);
            (window.bounds(), display.as_ref().map(|d| d.id()), display.map(|d| d.bounds().size))
        })
        .ok()
    });
    let mut dims = saved_size(kind).unwrap_or_else(|| kind.default_size());
    if let Some((_, _, Some(screen))) = over {
        dims = size(dims.width.min(screen.width), dims.height.min(screen.height - px(40.)));
    }
    let bounds = match over {
        Some((main, _, _)) => Bounds::new(main.center() - point(dims.width / 2., dims.height / 2.) + point(px(40.), px(30.)), dims),
        None => Bounds::centered(None, dims, cx),
    };
    let options = WindowOptions {
        display_id: over.and_then(|(_, d, _)| d),
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(kind.min_size()),
        app_id: Some("dev.gpui-mail".into()),
        titlebar: Some(TitlebarOptions { title: Some(title.into()), ..Default::default() }),
        ..Default::default()
    };
    let closing = app.clone();
    gpui_kit::open_window(options, cx, move |window, cx| {
        window.on_window_should_close(cx, move |window, cx| {
            closing.update(cx, |app, cx| app.child_closing(kind, window, cx)).unwrap_or(true)
        });
        cx.new(|cx| {
            // Remember the size the person leaves it at, a moment after they stop dragging.
            let bounds = cx.observe_window_bounds(window, move |this: &mut ChildWindow, window, cx| {
                if !matches!(window.window_bounds(), WindowBounds::Windowed(_)) {
                    return;
                }
                this.resized += 1;
                let generation = this.resized;
                let viewport = window.viewport_size();
                cx.spawn(async move |this: WeakEntity<ChildWindow>, cx: &mut AsyncApp| {
                    cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
                    if this.update(cx, |this, _| this.resized == generation).unwrap_or(false) {
                        cx.background_executor().spawn(async move { save_size(kind, viewport) }).await;
                    }
                })
                .detach();
            });
            ChildWindow { app, kind, html: HtmlView::new(), resized: 0, _bounds: bounds }
        })
    })
    .ok()
    .map(|(handle, _)| handle)
}

#[cfg(test)]
mod tests {
    use super::decode_size;
    use gpui_kit::{px, size};

    #[test]
    fn reads_a_saved_size() {
        let min = size(px(520.), px(420.));
        assert_eq!(decode_size("1180 800\n", min), Some(size(px(1180.), px(800.))));
        assert_eq!(decode_size("300 200", min), Some(min));
        assert_eq!(decode_size("1180", min), None);
        assert_eq!(decode_size("wide tall", min), None);
        assert_eq!(decode_size("", min), None);
    }
}
