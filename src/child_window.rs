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
    let dims = match kind {
        ChildKind::Compose => size(px(820.), px(720.)),
        ChildKind::Settings => size(px(1100.), px(760.)),
    };
    let over = main_window(cx).and_then(|main| main.update(cx, |_, window, cx| (window.bounds(), window.display(cx).map(|d| d.id()))).ok());
    let bounds = match over {
        Some((main, _)) => Bounds::new(main.center() - point(dims.width / 2., dims.height / 2.) + point(px(40.), px(30.)), dims),
        None => Bounds::centered(None, dims, cx),
    };
    let options = WindowOptions {
        display_id: over.and_then(|(_, d)| d),
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(match kind {
            ChildKind::Compose => size(px(520.), px(420.)),
            ChildKind::Settings => size(px(720.), px(480.)),
        }),
        titlebar: Some(TitlebarOptions { title: Some(title.into()), ..Default::default() }),
        ..Default::default()
    };
    let closing = app.clone();
    gpui_kit::open_window(options, cx, move |window, cx| {
        window.on_window_should_close(cx, move |window, cx| {
            closing.update(cx, |app, cx| app.child_closing(kind, window, cx)).unwrap_or(true)
        });
        cx.new(|_| ChildWindow { app, kind, html: HtmlView::new() })
    })
    .ok()
    .map(|(handle, _)| handle)
}
