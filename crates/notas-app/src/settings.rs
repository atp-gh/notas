//! Settings form shown inside the settings dialog: General (vault, theme) and S3 sync fields.

use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputContentType, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{SearchableVec, Select, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IndexPath, StyledExt as _};
use gpui_kit::{
    AppContext as _, Context, Entity, FontWeight, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};

use notas_core::config::{Config, Language, S3Config, ThemePreference};

use crate::i18n::t;

/// Values read from the settings form when saving or testing the connection.
pub(crate) struct SettingsValues {
    pub vault: String,
    pub theme: ThemePreference,
    pub language: Language,
    pub s3: S3Config,
    pub sync_enabled: bool,
}

#[derive(Clone)]
struct LanguageOption(Language);

impl SearchableListItem for LanguageOption {
    type Value = Language;

    fn title(&self) -> SharedString {
        SharedString::from(self.0.native_name())
    }

    fn value(&self) -> &Self::Value {
        &self.0
    }
}

pub(crate) struct SettingsForm {
    pub(crate) vault: Entity<InputState>,
    pub(crate) endpoint: Entity<InputState>,
    pub(crate) region: Entity<InputState>,
    pub(crate) bucket: Entity<InputState>,
    pub(crate) prefix: Entity<InputState>,
    pub(crate) access_key_id: Entity<InputState>,
    pub(crate) secret_access_key: Entity<InputState>,
    pub(crate) path_style: bool,
    pub(crate) allow_http: bool,
    encryption_required: bool,
    sync_enabled: bool,
    pub(crate) theme_index: usize,
    language: Entity<SelectState<SearchableVec<LanguageOption>>>,
    pub(crate) testing: bool,
}

impl SettingsForm {
    pub(crate) fn new(config: &Config, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let vault = cx.new(|cx| {
            let value = config
                .vault
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            InputState::new(window, cx)
                .placeholder(t("onboarding.vault_placeholder"))
                .default_value(value)
        });
        let s3 = &config.s3;
        let endpoint = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t("settings.endpoint_placeholder"))
                .default_value(s3.endpoint.clone())
        });
        let region = cx.new(|cx| InputState::new(window, cx).default_value(s3.region.clone()));
        let bucket = cx.new(|cx| InputState::new(window, cx).default_value(s3.bucket.clone()));
        let prefix = cx.new(|cx| InputState::new(window, cx).default_value(s3.prefix.clone()));
        let access_key_id =
            cx.new(|cx| InputState::new(window, cx).default_value(s3.access_key_id.clone()));
        let secret_access_key = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .default_value(s3.secret_access_key.clone())
        });
        let theme_index = match config.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };
        let language = cx.new(|cx| {
            let selected_index = Language::ALL
                .iter()
                .position(|language| *language == config.language)
                .map(IndexPath::new);
            let options = Language::ALL
                .into_iter()
                .map(LanguageOption)
                .collect::<Vec<_>>();
            SelectState::new(SearchableVec::new(options), selected_index, window, cx)
        });
        Self {
            vault,
            endpoint,
            region,
            bucket,
            prefix,
            access_key_id,
            secret_access_key,
            path_style: s3.path_style,
            allow_http: s3.allow_http,
            encryption_required: s3.encryption_required,
            sync_enabled: config.sync_enabled,
            theme_index,
            language,
            testing: false,
        }
    }

    pub(crate) fn values(&self, cx: &gpui_kit::App) -> SettingsValues {
        let vault = self.vault.read(cx).value().trim().to_string();
        let theme = match self.theme_index {
            1 => ThemePreference::Light,
            2 => ThemePreference::Dark,
            _ => ThemePreference::System,
        };
        let language = self
            .language
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        let s3 = S3Config {
            endpoint: self.endpoint.read(cx).value().trim().to_string(),
            region: self.region.read(cx).value().trim().to_string(),
            bucket: self.bucket.read(cx).value().trim().to_string(),
            prefix: self.prefix.read(cx).value().trim().to_string(),
            access_key_id: self.access_key_id.read(cx).value().trim().to_string(),
            secret_access_key: self.secret_access_key.read(cx).value().to_string(),
            path_style: self.path_style,
            allow_http: self.allow_http,
            encryption_required: self.encryption_required,
        };
        SettingsValues {
            vault,
            theme,
            language,
            s3,
            sync_enabled: self.sync_enabled,
        }
    }

    pub(crate) fn set_testing(&mut self, testing: bool, cx: &mut Context<Self>) {
        if self.testing != testing {
            self.testing = testing;
            cx.notify();
        }
    }

    fn browse_vault(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t("onboarding.vault_chooser")),
        });
        let vault = self.vault.clone();
        cx.spawn_in(window, async move |_this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.first()
            {
                let value = path.display().to_string();
                vault
                    .update_in(cx, |state, window, cx| {
                        state.set_value(value, window, cx);
                    })
                    .ok();
            }
        })
        .detach();
    }
}

impl Render for SettingsForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        div()
            .v_flex()
            .w_full()
            .gap_4()
            .child(
                div()
                    .v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t("settings.general")),
                    )
                    .child(
                        Form::new()
                            .child(
                                Field::new().label(t("settings.vault")).child(
                                    div()
                                        .h_flex()
                                        .w_full()
                                        .gap_2()
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Input::new(&self.vault)
                                                    .id("settings-vault-input")
                                                    .aria_label(t("settings.vault")),
                                            ),
                                        )
                                        .child(
                                            Button::new("settings-vault-browse")
                                                .label(t("onboarding.browse"))
                                                .outline()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.browse_vault(window, cx);
                                                })),
                                        ),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.language")).child(
                                    Select::new(&self.language)
                                        .id("settings-language")
                                        .accessibility_label(t("settings.language")),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.theme")).child(
                                    RadioGroup::new("settings-theme")
                                        .child(
                                            Radio::new("settings-theme-system")
                                                .label(t("settings.theme_system")),
                                        )
                                        .child(
                                            Radio::new("settings-theme-light")
                                                .label(t("settings.theme_light")),
                                        )
                                        .child(
                                            Radio::new("settings-theme-dark")
                                                .label(t("settings.theme_dark")),
                                        )
                                        .selected_index(Some(self.theme_index))
                                        .on_change(cx.listener(|this, index, _, cx| {
                                            this.theme_index = *index;
                                            cx.notify();
                                        })),
                                ),
                            ),
                    ),
            )
            .child(div().h(px(1.)).w_full().bg(cx.theme().border))
            .child(
                div()
                    .v_flex()
                    .gap_2()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("settings.s3")),
                            )
                            .child(
                                Switch::new("settings-sync-enabled")
                                    .checked(self.sync_enabled)
                                    .label(t("settings.sync_enabled"))
                                    .tooltip(t("settings.sync_enabled_note"))
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.sync_enabled = *checked;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t("settings.credentials_note")),
                    )
                    .child(
                        Form::new()
                            .child(
                                Field::new().label(t("settings.endpoint")).child(
                                    Input::new(&self.endpoint)
                                        .id("settings-endpoint-input")
                                        .aria_label(t("settings.endpoint")),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.region")).child(
                                    Input::new(&self.region)
                                        .id("settings-region-input")
                                        .aria_label(t("settings.region")),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.bucket")).child(
                                    Input::new(&self.bucket)
                                        .id("settings-bucket-input")
                                        .aria_label(t("settings.bucket")),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.prefix")).child(
                                    Input::new(&self.prefix)
                                        .id("settings-prefix-input")
                                        .aria_label(t("settings.prefix")),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.access_key_id")).child(
                                    Input::new(&self.access_key_id)
                                        .id("settings-access-key-input")
                                        .aria_label(t("settings.access_key_id")),
                                ),
                            )
                            .child(
                                Field::new().label(t("settings.secret_access_key")).child(
                                    Input::new(&self.secret_access_key)
                                        .id("settings-secret-key-input")
                                        .content_type(InputContentType::Password)
                                        .mask_toggle()
                                        .aria_label(t("settings.secret_access_key")),
                                ),
                            )
                            .child(
                                Field::new().label_indent(false).child(
                                    Checkbox::new("settings-path-style")
                                        .label(t("settings.path_style"))
                                        .checked(self.path_style)
                                        .on_change(cx.listener(|this, checked, _, cx| {
                                            this.path_style = *checked;
                                            cx.notify();
                                        })),
                                ),
                            )
                            .child(
                                Field::new().label_indent(false).child(
                                    Checkbox::new("settings-allow-http")
                                        .label(t("settings.allow_http"))
                                        .checked(self.allow_http)
                                        .on_change(cx.listener(|this, checked, _, cx| {
                                            this.allow_http = *checked;
                                            cx.notify();
                                        })),
                                ),
                            ),
                    ),
            )
    }
}
