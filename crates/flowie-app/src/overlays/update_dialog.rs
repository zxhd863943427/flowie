//! Modal update dialog showing release notes (via an ephemeral `NodePage`, like What's New),
//! download progress, and install/skip actions.

use std::collections::HashMap;

use flowie_core::ROOT;
use flowie_doc::Workspace;
use gpui::{div, prelude::*, px, Context, Entity, EventEmitter, FocusHandle, Render, Subscription, Window};

use crate::components::{Badge, Button, PageTitle, Scrim, Sheet};
use crate::config::{ConfigEvent, ConfigStore};
use crate::i18n::{self, t};
use crate::pages::node_page::NodePage;
use crate::pages::whats_new::{release_body_tree, release_versions_tree};
use crate::platform::{self, UpdateKind};
use crate::services::session::{DocumentSession, SessionEvent};
use crate::services::updater::{UpdateEvent, UpdateRelease, UpdateService, UpdateState};
use crate::ui::styled::{h_flex, v_flex, StyledExt};
use crate::ui::theme::ActiveTheme;

#[derive(Clone, Debug)]
pub enum UpdateDialogEvent {
    Install(UpdateRelease),
    Skip(String),
    Close,
}

pub struct UpdateDialog {
    updater: Entity<UpdateService>,
    release: UpdateRelease,
    current_version: &'static str,
    locale: &'static str,
    notes_session: Entity<DocumentSession>,
    notes_page: Entity<NodePage>,
    notes_empty: bool,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<UpdateDialogEvent> for UpdateDialog {}

impl UpdateDialog {
    pub fn new(
        updater: Entity<UpdateService>,
        release: UpdateRelease,
        current_version: &'static str,
        config: Entity<ConfigStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        let locale = i18n::active();
        let tree = build_notes_tree(&release, locale);
        let notes_empty = tree.children(ROOT).is_empty();
        let notes_session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
        let notes_page = cx.new(|cx| {
            let mut np = NodePage::new(notes_session.clone(), config.clone(), ROOT, HashMap::new(), cx);
            np.ephemeral = true;
            np.reading_mode = true;
            np.compact_capture = true;
            np
        });

        let sub_updater = cx.subscribe(&updater, |this, _, ev: &UpdateEvent, cx| {
            if matches!(ev, UpdateEvent::StateChanged) {
                if let Some(rel) = this.updater.read(cx).available_release().cloned() {
                    if rel != this.release {
                        this.release = rel;
                        this.rebuild_notes(i18n::active(), cx);
                    }
                }
                cx.notify();
            }
        });
        let sub_config = cx.subscribe(&config, |this, _, ev: &ConfigEvent, cx| {
            if matches!(ev, ConfigEvent::Changed { .. } | ConfigEvent::ReloadedFromDisk) {
                let active_loc = i18n::active();
                if this.locale != active_loc {
                    this.rebuild_notes(active_loc, cx);
                }
                cx.notify();
            }
        });

        Self {
            updater,
            release,
            current_version,
            locale,
            notes_session,
            notes_page,
            notes_empty,
            focus,
            _subs: vec![sub_updater, sub_config],
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn rebuild_notes(&mut self, locale: &'static str, cx: &mut Context<Self>) {
        self.locale = locale;
        let tree = build_notes_tree(&self.release, locale);
        self.notes_empty = tree.children(ROOT).is_empty();
        self.notes_page.update(cx, |np, _| {
            np.reading_mode = true;
        });
        self.notes_session.update(cx, |s, cx| {
            s.ws = Workspace::new(tree);
            cx.emit(SessionEvent::WorkspaceReset);
        });
    }
}

fn build_notes_tree(release: &UpdateRelease, locale: &str) -> flowie_core::Tree {
    if release.history.len() > 1 {
        let versions: Vec<(&str, &str, &str)> =
            release.history.iter().map(|h| (h.version.as_str(), h.date.as_str(), h.localized_notes(locale))).collect();
        return release_versions_tree(&versions);
    }
    release_body_tree(release.localized_notes(locale))
}

fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

impl Render for UpdateDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let release = self.release.clone();
        let state = self.updater.read(cx).state.clone();

        let (downloading, installing, failed_msg, progress_frac, progress_label) = match &state {
            UpdateState::Downloading { downloaded, total, .. } => {
                let frac = total.filter(|t| *t > 0).map(|t| (*downloaded as f32 / t as f32).clamp(0.0, 1.0));
                let label = match total {
                    Some(t) if *t > 0 => {
                        let pct = ((*downloaded as f64 / *t as f64) * 100.0).round().clamp(0.0, 100.0) as u64;
                        t!("update_dialog.downloading_pct", done = format_bytes(*downloaded), total = format_bytes(*t), percent = pct)
                    }
                    _ => t!("update_dialog.downloading_bytes", done = format_bytes(*downloaded)),
                };
                (true, false, None, frac, Some(label))
            }
            UpdateState::Installing { .. } => (false, true, None, Some(1.0), Some(t!("update_dialog.installing").to_string())),
            UpdateState::Failed { message, .. } => (false, false, Some(message.clone()), None, None),
            _ => (false, false, None, None, None),
        };

        let busy = downloading || installing;
        let update_kind = platform::host(cx).capabilities().update_kind;
        let is_web = update_kind == UpdateKind::Web;
        let is_app_store = update_kind == UpdateKind::AppStore;
        let has_asset = release.asset.is_some();
        let can_install = is_web || is_app_store || has_asset;

        let mut title_row = h_flex().items_center().gap_2().child(
            PageTitle::new(t!("update_dialog.title", version = release.version.as_str()))
                .hint(Some(t!("update_dialog.subtitle", current = self.current_version, date = release.date.as_str()).into())),
        );
        if release.prerelease {
            title_row = title_row.child(Badge::new(t!("update_dialog.candidate")));
        }

        let notes_box = div()
            .w_full()
            .h(px(270.))
            .rounded(theme.radius.md)
            .bg(theme.colors.input_bg)
            .border_1()
            .border_color(theme.colors.divider)
            .overflow_hidden()
            .child(if self.notes_empty {
                div()
                    .p_3()
                    .text_size(theme.font_size.sub)
                    .text_color(theme.colors.muted)
                    .child(t!("update_dialog.no_notes"))
                    .into_any_element()
            } else {
                div().size_full().py_1().child(self.notes_page.clone()).into_any_element()
            });

        let notes_url = if is_app_store { format!("https://flowie.org/changelog/#{}", release.tag) } else { release.url.clone() };
        let store_url = if release.url.is_empty() { platform::APP_STORE_URL.to_string() } else { release.url.clone() };
        let download_url = format!("{}/download/", "https://flowie.org");

        let links_row = h_flex().justify_between().items_center().child(
            Button::plain("update-open-notes", t!("update_dialog.open_notes")).on_click(cx.listener(move |_, _, _, cx| {
                platform::host(cx).open_url(&notes_url, cx);
            })),
        );

        let status_block = if let Some(label) = progress_label {
            let pct = progress_frac.unwrap_or(0.0);
            Some(
                v_flex()
                    .gap_1p5()
                    .child(div().text_size(theme.font_size.caption).text_color(theme.colors.muted).child(label))
                    .child(
                        div()
                            .w_full()
                            .h(px(6.))
                            .rounded_full()
                            .bg(theme.colors.divider)
                            .overflow_hidden()
                            .child(div().h_full().w(gpui::relative(pct)).bg(theme.colors.accent)),
                    )
                    .into_any_element(),
            )
        } else if let Some(err) = failed_msg {
            let dl_url = download_url.clone();
            Some(
                v_flex()
                    .gap_1p5()
                    .child(div().text_size(theme.font_size.caption).text_color(theme.colors.danger).child(err))
                    .child(
                        h_flex().child(
                            Button::secondary("update-download-fallback", t!("update_dialog.open_download"))
                                .on_click(cx.listener(move |_, _, _, cx| platform::host(cx).open_url(&dl_url, cx))),
                        ),
                    )
                    .into_any_element(),
            )
        } else if !can_install {
            Some(
                div()
                    .text_size(theme.font_size.caption)
                    .text_color(theme.colors.muted)
                    .child(t!("update_dialog.unavailable"))
                    .into_any_element(),
            )
        } else {
            None
        };

        let ver_skip = release.version.clone();
        let rel_install = release.clone();
        let install_label = if is_web {
            t!("update_dialog.refresh_install")
        } else if state_is_failed(&state) {
            t!("update_dialog.retry")
        } else {
            t!("update_dialog.install")
        };

        let primary_btn = if is_app_store {
            Button::primary("update-open-store", t!("update_dialog.open_app_store"))
                .on_click(cx.listener(move |_, _, _, cx| {
                    platform::host(cx).open_url(&store_url, cx);
                    cx.emit(UpdateDialogEvent::Close);
                }))
                .into_any_element()
        } else if can_install {
            Button::primary("update-install", install_label)
                .disabled(busy)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(UpdateDialogEvent::Install(rel_install.clone()));
                }))
                .into_any_element()
        } else {
            let dl_url = download_url.clone();
            Button::primary("update-open-dl", t!("update_dialog.open_download"))
                .on_click(cx.listener(move |_, _, _, cx| {
                    platform::host(cx).open_url(&dl_url, cx);
                    cx.emit(UpdateDialogEvent::Close);
                }))
                .into_any_element()
        };

        let buttons = h_flex()
            .justify_between()
            .items_center()
            .gap_2()
            .child(Button::plain("update-skip", t!("update_dialog.skip")).disabled(busy).on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(UpdateDialogEvent::Skip(ver_skip.clone()));
            })))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::plain("update-later", t!("update_dialog.later")).disabled(installing).on_click(cx.listener(
                        |_, _, _, cx| {
                            cx.emit(UpdateDialogEvent::Close);
                        },
                    )))
                    .child(primary_btn),
            );

        Scrim::new()
            .track_focus(&self.focus)
            .items_center()
            .on_left_mouse_down(cx.listener(move |_, _, _, cx| {
                if !installing {
                    cx.emit(UpdateDialogEvent::Close);
                }
            }))
            .on_key_down(cx.listener(move |_, ev: &gpui::KeyDownEvent, _, cx| {
                if !ev.keystroke.modifiers.modified() && ev.keystroke.key.as_str() == "escape" && !installing {
                    cx.stop_propagation();
                    cx.emit(UpdateDialogEvent::Close);
                }
            }))
            .child(
                Sheet::new("update-dialog-card")
                    .w(px(560.))
                    .max_w(gpui::relative(0.92))
                    .p_5()
                    .v_flex()
                    .gap_3()
                    .child(title_row)
                    .child(notes_box)
                    .child(links_row)
                    .when_some(status_block, |this, el| this.child(el))
                    .child(buttons),
            )
    }
}

fn state_is_failed(state: &UpdateState) -> bool {
    matches!(state, UpdateState::Failed { .. })
}
