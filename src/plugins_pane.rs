//! Settings → Plugins: what's installed, what each asks for, on/off.

use super::*;
use crate::settings::{choice, setting_row};
use std::path::PathBuf;
use crate::wasm_host::{self, permission_about, write_grants};

impl MailApp {
    /// Load (or reload) the plugins in the background.
    pub fn reload_plugins(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let host = cx
                .background_executor()
                .spawn(async move {
                    let mut h = wasm_host::Host::new()?;
                    h.store = store;
                    h.load();
                    anyhow::Ok(h)
                })
                .await;
            this.update(cx, |this, cx| {
                match host {
                    Ok(h) => {
                        for p in h.plugins.iter().filter(|p| p.broken.is_some()) {
                            crate::errlog::record("", &format!("Plugin {}: {}", p.name(), p.broken.clone().unwrap_or_default()));
                        }
                        *this.plugin_rows.borrow_mut() = h.plugins.iter().map(|p| p.row()).collect();
                        this.wasm = Some(Arc::new(Mutex::new(h)));
                        this.refresh_commands(cx);
                        this.scan_if_needed(cx);
                    }
                    Err(e) => {
                        this.status = format!("Plugins could not start: {e:#}").into();
                        this.status_is_error = true;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The plugins as the UI shows them. Read from the host when no
    /// plugin is running, else the last copy: a run can hold the host for
    /// as long as its IMAP fetches take.
    pub fn plugin_rows(&self) -> Vec<wasm_host::PluginRow> {
        if let Some(host) = &self.wasm {
            let guard = match host.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(h) = guard {
                *self.plugin_rows.borrow_mut() = h.plugins.iter().map(|p| p.row()).collect();
            }
        }
        self.plugin_rows.borrow().clone()
    }

    fn set_plugin_enabled(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        let Some(host) = self.wasm.clone() else { return };
        let Some(row) = self.plugin_rows().into_iter().find(|p| p.id == id) else { return };
        // Switching on grants what it asked for; off grants nothing.
        let grants = if on { row.requested.clone() } else { Vec::new() };
        if let Err(e) = write_grants(&row.dir, on, &grants, &row.requested) {
            self.status = format!("Could not save {}: {e:#}", row.dir.join("grants.toml").display()).into();
            self.status_is_error = true;
            return cx.notify();
        }
        self.status = format!("{} is {}", row.name, if on { "on" } else { "off" }).into();
        self.status_is_error = false;
        if let Some(r) = self.plugin_rows.borrow_mut().iter_mut().find(|p| p.id == id) {
            r.enabled = on;
            r.running = on && r.broken.is_none() && r.loaded;
            r.changed = false;
        }
        cx.notify();
        // The host may be busy with a run; apply the change once it's free.
        let id = id.to_string();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor()
                .spawn(async move {
                    let mut h = host.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(p) = h.plugins.iter_mut().find(|p| p.id == id) {
                        p.enabled = on;
                        p.changed = false;
                        p.grants = grants;
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                this.plugin_rows();
                if on {
                    this.scan_if_needed(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn render_plugins_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = wasm_host::plugins_dir();
        let show = {
            let folder = folder.clone();
            choice("plugins-folder", "Show folder", false).on_click(cx.listener(move |_, _, _, _| {
                std::fs::create_dir_all(&folder).ok();
                std::process::Command::new("open").arg(&folder).spawn().ok();
            }))
        };
        let mut list = div().max_w(px(760.)).flex().flex_col().child(setting_row(
            "Plugins folder",
            "Each plugin is a folder here holding plugin.wasm. Plugins run sandboxed: no files, no network, limited time and memory, and they only change mail in the ways you allow.",
            show,
        ));
        let plugins: Vec<(String, String, String, bool, Option<String>, Vec<&'static str>, PathBuf, bool, bool)> = self
            .plugin_rows()
            .into_iter()
            .map(|p| (p.id, p.name, p.version, p.enabled, p.broken, p.requested.into_iter().map(permission_about).collect(), p.dir, p.running && p.scans, p.changed))
            .collect();
        if plugins.is_empty() {
            list = list.child(div().pt_4().text_sm().text_color(pal().muted).child(if self.wasm.is_none() {
                "Loading plugins…"
            } else {
                "No plugins yet. Put a plugin's folder in the plugins folder and it shows up here, switched off."
            }));
        }
        for (id, name, version, enabled, broken, asks, dir, scans, changed) in plugins {
            let (on_id, off_id, scan_id) = (id.clone(), id.clone(), id.clone());
            let scanning = self.scan.as_ref().is_some_and(|s| s.plugin == id);
            let config = dir.join("config.toml");
            let toggle = div()
                .flex()
                .gap_1p5()
                .when(scans, |d| {
                    d.child(
                        choice(SharedString::from(format!("plug-scan-{id}")), if scanning { "Checking…" } else { "Check existing mail" }, scanning)
                            .on_click(cx.listener(move |this, _, _, cx| this.start_scan(&scan_id, cx))),
                    )
                })
                .child(choice(SharedString::from(format!("plug-cfg-{id}")), "Edit config", false).on_click(cx.listener(move |_, _, _, _| {
                    if !config.exists() {
                        std::fs::write(&config, "# Settings for this plugin.\n").ok();
                    }
                    std::process::Command::new("open").arg("-t").arg(&config).spawn().ok();
                })))
                .child(choice(SharedString::from(format!("plug-on-{id}")), "On", enabled).on_click(cx.listener(move |this, _, _, cx| this.set_plugin_enabled(&on_id, true, cx))))
                .child(choice(SharedString::from(format!("plug-off-{id}")), "Off", !enabled).on_click(cx.listener(move |this, _, _, cx| this.set_plugin_enabled(&off_id, false, cx))));
            let mut about = div().flex().flex_col().gap_1().min_w_0().child(
                div().flex().items_baseline().gap_2().child(div().text_sm().text_color(pal().text).child(name)).child(div().text_xs().text_color(pal().muted).child(format!("{id} {version}"))),
            );
            about = about.child(div().text_xs().text_color(pal().subtle).child(if asks.is_empty() {
                "Asks for nothing".to_string()
            } else {
                format!("Asks to: {}", asks.join("; "))
            }));
            if changed && !enabled {
                about = about.child(
                    div().text_xs().text_color(pal().error).child("Switched off: its plugin.wasm changed since you switched it on. Switch it on again if you trust the new file."),
                );
            }
            if let Some(why) = broken {
                about = about.child(div().text_xs().text_color(pal().error).child(format!("Not running: {why}")));
            }
            list = list.child(
                div().flex().items_center().justify_between().gap_8().py_4().border_b_1().border_color(pal().border).child(about).child(toggle),
            );
        }
        div().id("plugins-pane").size_full().overflow_y_scroll().px_8().py_4().child(list)
    }
}
