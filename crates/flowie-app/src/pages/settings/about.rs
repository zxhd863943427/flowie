//! About settings tab: version, language, settings file and data folder, outline
//! statistics, and ways to get in touch.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight};

use crate::command_schema::BindingTarget;
use crate::components::{Button, Choice, SettingRow, SettingsGroup, Switch};
use crate::i18n::{self, t};
use crate::pages::settings::SettingsPage;
use crate::pages::whats_new::running_version;
use crate::pages::PageEvent;
use crate::platform;
use crate::services::updater::UpdateState;
use crate::ui::styled::{h_flex, v_flex};
use crate::ui::theme::ActiveTheme;

impl SettingsPage {
    pub(super) fn render_about(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let host = platform::host(cx);
        let caps = host.capabilities().clone();
        let cfg = self.config.read(cx).config().clone();

        let version = env!("CARGO_PKG_VERSION");
        let commit = option_env!("FLOWIE_COMMIT").unwrap_or("dev");
        let session = self.session.read(cx);
        let db = session.db_path.clone();
        let nodes = session.ws.tree.len();
        let config_path = self.file_service.read(cx).config_path().to_path_buf();
        let files = caps.supports_reveal_in_file_manager;

        let muted = theme.colors.muted;
        let value = move |label: AnyElement| div().text_color(muted).child(label);
        let version_label = self.label("version", format!("{version} ({commit})"), cx);
        let bullets_label = self.label("bullets", format!("{nodes}"), cx);

        let languages = std::iter::once(Choice::new("", t!("settings.about.language.system")))
            .chain(i18n::languages().map(|(code, name)| Choice::new(code, name)));
        let language = self.select("language", cfg.language.clone(), languages, cx, |this, code, cx| {
            let code = code.to_string();
            this.config.update(cx, |store, cx| store.update_mut(cx, |c| c.language = code.clone()));
        });

        // A folder to reveal on desktop; elsewhere the platform names where the outline lives
        // ("OPFS (flowie.sqlite)" in the browser), or that it isn't saved at all.
        let data_control = match db {
            Some(path) if files => Button::secondary("reveal", t!("settings.about.reveal", manager = caps.file_manager_name))
                .on_click(cx.listener(move |_, _, _, cx| platform::host(cx).reveal_in_file_manager(&path, cx)))
                .into_any_element(),
            db => value(host.db_label(db.as_deref(), t!("settings.about.in_memory")).into_any_element()).into_any_element(),
        };

        let hero = h_flex()
            .px(px((2. * theme.ui_scale).round()))
            .gap_3()
            .items_baseline()
            .child(div().text_size(theme.font_size.display).font_weight(FontWeight::BOLD).text_color(theme.colors.text).child("Flowie"))
            .child(
                h_flex()
                    .gap_1p5()
                    .text_size(theme.font_size.caption)
                    .text_color(theme.colors.muted)
                    .child(t!("settings.about.version"))
                    .child(version_label),
            );

        let app = SettingsGroup::new()
            .child(SettingRow::new(t!("settings.about.bullets")).control(value(bullets_label.into_any_element())))
            .child(
                SettingRow::new(t!("settings.about.language.label"))
                    .description(t!("settings.about.language.hint", os = caps.os_display_name))
                    .control(language),
            )
            .when(files, |d| {
                d.child(SettingRow::new(t!("settings.about.settings")).description(t!("settings.about.settings_hint")).control(
                    Button::secondary("open-settings-file", t!("settings.about.open")).on_click(cx.listener(move |this, _, _, cx| {
                        // Write any pending change (or a first file) so the editor shows current settings.
                        this.file_service.update(cx, |files, cx| files.flush_config_sync(cx));
                        platform::host(cx).open_file(&config_path, cx);
                    })),
                ))
            })
            .child(SettingRow::new(t!("settings.about.data")).description(t!("settings.about.data_hint")).control(data_control));

        let main = v_flex().gap(px((12. * theme.ui_scale).round())).child(hero).child(app);

        let updates = caps.supports_updates().then(|| {
            let auto_on = cfg.auto_check_updates;
            let auto_switch = Switch::new("auto-check-updates", auto_on).on_click(cx.listener(move |this, _, _, cx| {
                this.config.update(cx, |store, cx| store.update_mut(cx, |c| c.auto_check_updates = !auto_on));
            }));

            let pre_row = caps.supports_prereleases().then(|| {
                let pre_on = cfg.update_prereleases;
                let updater_for_pre = self.updater.clone();
                let pre_switch = Switch::new("update-prereleases", pre_on).on_click(cx.listener(move |this, _, _, cx| {
                    this.config.update(cx, |store, cx| store.update_mut(cx, |c| c.update_prereleases = !pre_on));
                    if let Some(updater) = updater_for_pre.as_ref() {
                        updater.update(cx, |svc, cx| svc.check(false, running_version(), cx));
                    }
                }));
                SettingRow::new(t!("settings.about.updates.prereleases"))
                    .description(t!("settings.about.updates.prereleases_hint"))
                    .control(pre_switch)
            });

            let state = self.updater.as_ref().map(|u| u.read(cx).state.clone()).unwrap_or(UpdateState::Idle);
            let status_desc: Option<String> = match &state {
                UpdateState::Idle => None,
                UpdateState::Checking => Some(t!("settings.about.updates.checking").to_string()),
                UpdateState::UpToDate { .. } => Some(t!("settings.about.updates.up_to_date").to_string()),
                UpdateState::Available { release, .. } => {
                    Some(t!("settings.about.updates.available", version = release.version).to_string())
                }
                UpdateState::Downloading { downloaded, total, .. } => {
                    let percent = total.filter(|&t| t > 0).map(|t| (downloaded * 100 / t).min(100)).unwrap_or(0);
                    Some(t!("settings.about.updates.downloading", percent = percent).to_string())
                }
                UpdateState::Installing { .. } => Some(t!("settings.about.updates.installing").to_string()),
                UpdateState::Failed { message, .. } => Some(t!("settings.about.updates.failed", error = message).to_string()),
            };

            let status_btn = match &state {
                UpdateState::Checking => Button::secondary("check-updates", t!("settings.about.updates.checking")).disabled(true),
                UpdateState::Available { .. }
                | UpdateState::Downloading { .. }
                | UpdateState::Installing { .. }
                | UpdateState::Failed { release: Some(_), .. } => Button::secondary("view-update", t!("settings.about.updates.view"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::Dispatch(BindingTarget::simple("app.check_updates"))))),
                _ => Button::secondary("check-updates", t!("settings.about.updates.check_now"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::Dispatch(BindingTarget::simple("app.check_updates"))))),
            };

            let mut status_row = SettingRow::new(t!("settings.about.updates.status")).control(status_btn);
            if let Some(desc) = status_desc {
                status_row = status_row.description(desc);
            }

            SettingsGroup::new()
                .title(t!("settings.about.group.updates"))
                .child(
                    SettingRow::new(t!("settings.about.updates.auto_check"))
                        .description(t!("settings.about.updates.auto_check_hint"))
                        .control(auto_switch),
                )
                .when_some(pre_row, |group, row| group.child(row))
                .child(status_row)
        });

        let contact = SettingsGroup::new()
            .title(t!("settings.about.group.contact"))
            .child(
                SettingRow::new(t!("settings.about.feedback")).description(t!("settings.about.feedback_hint")).control(
                    Button::secondary("feedback", t!("settings.about.write"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::Dispatch(BindingTarget::simple("app.feedback"))))),
                ),
            )
            .child(
                SettingRow::new(t!("settings.about.github")).description(t!("settings.about.github_hint")).control(
                    Button::secondary("github", t!("settings.about.open"))
                        .on_click(cx.listener(|_, _, _, cx| platform::host(cx).open_url(platform::REPOSITORY_URL, cx))),
                ),
            );

        let mut sections = vec![main.into_any_element()];
        if let Some(updates) = updates {
            sections.push(updates.into_any_element());
        }
        sections.push(contact.into_any_element());
        self.tab_body("about", cx, sections)
    }
}
