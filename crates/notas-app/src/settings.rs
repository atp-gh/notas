//! Settings form shown inside the settings dialog: page navigation beside the General, Sync, and
//! Encryption pages. The Encryption page hosts the retained [`crate::encryption`] panel.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputContentType, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{SearchableVec, Select, SelectState};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, WeakEntity, Window, div, rems,
};

use notas_core::config::{Config, Language, S3Config, ThemePreference};

use crate::app::NotasApp;
use crate::i18n::t;

/// One destination in the settings navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsPage {
    General,
    Sync,
    Encryption,
}

impl SettingsPage {
    const ALL: [Self; 3] = [Self::General, Self::Sync, Self::Encryption];

    pub(crate) fn nav_id(self) -> &'static str {
        match self {
            Self::General => "settings-nav-general",
            Self::Sync => "settings-nav-sync",
            Self::Encryption => "settings-nav-encryption",
        }
    }

    fn content_id(self) -> &'static str {
        match self {
            Self::General => "settings-page-general",
            Self::Sync => "settings-page-sync",
            Self::Encryption => "settings-page-encryption",
        }
    }

    fn title(self) -> SharedString {
        t(match self {
            Self::General => "settings.general",
            Self::Sync => "settings.sync",
            Self::Encryption => "settings.encryption",
        })
    }

    fn icon(self) -> IconName {
        match self {
            Self::General => IconName::Settings2,
            Self::Sync => IconName::RefreshCw,
            Self::Encryption => IconName::ShieldCheck,
        }
    }
}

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
    app: WeakEntity<NotasApp>,
    pub(crate) page: SettingsPage,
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
    pub(crate) fn new(
        app: WeakEntity<NotasApp>,
        page: SettingsPage,
        config: &Config,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
            app,
            page,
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

    pub(crate) fn show_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    /// Take over the vault and S3 values that a finished security operation saved, so that saving
    /// the form afterwards cannot write the previous prefix back.
    pub(crate) fn adopt_config(
        &mut self,
        config: &Config,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let s3 = &config.s3;
        let vault = config
            .vault
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        for (input, value) in [
            (&self.vault, vault),
            (&self.endpoint, s3.endpoint.clone()),
            (&self.region, s3.region.clone()),
            (&self.bucket, s3.bucket.clone()),
            (&self.prefix, s3.prefix.clone()),
            (&self.access_key_id, s3.access_key_id.clone()),
            (&self.secret_access_key, s3.secret_access_key.clone()),
        ] {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.path_style = s3.path_style;
        self.allow_http = s3.allow_http;
        self.encryption_required = s3.encryption_required;
        cx.notify();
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

impl SettingsForm {
    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let form = cx.entity();
        Sidebar::new("settings-nav")
            .collapsible(false)
            .w(rems(13.5))
            .child(
                SidebarMenu::new().children(SettingsPage::ALL.into_iter().map(|page| {
                    let form = form.clone();
                    let app = self.app.clone();
                    SidebarMenuItem::new(page.title())
                        .id(page.nav_id())
                        .icon(page.icon())
                        .active(self.page == page)
                        .on_click(move |_, window, cx| {
                            let form = form.clone();
                            let _ = app.update(cx, |app, cx| {
                                app.show_settings_page(&form, page, window, cx);
                            });
                        })
                })),
            )
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        Form::new()
            .gap_y_4()
            .child(
                Field::new().label(t("settings.vault")).child(
                    h_flex()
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
                    div().w(rems(16.)).child(
                        Select::new(&self.language)
                            .id("settings-language")
                            .accessibility_label(t("settings.language")),
                    ),
                ),
            )
            .child(
                Field::new().label(t("settings.theme")).child(
                    RadioGroup::horizontal("settings-theme")
                        .pt_1()
                        .gap_6()
                        .child(
                            Radio::new("settings-theme-system").label(t("settings.theme_system")),
                        )
                        .child(Radio::new("settings-theme-light").label(t("settings.theme_light")))
                        .child(Radio::new("settings-theme-dark").label(t("settings.theme_dark")))
                        .selected_index(Some(self.theme_index))
                        .on_change(cx.listener(|this, index, _, cx| {
                            this.theme_index = *index;
                            cx.notify();
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_sync(&self, restoring: bool, cx: &mut Context<Self>) -> AnyElement {
        let test_app = self.app.clone();
        let test_form = cx.entity();
        let sync_app = self.app.clone();
        v_flex()
            .w_full()
            .gap_4()
            .child(setting_row(
                t("settings.sync_enabled"),
                t("settings.sync_enabled_note"),
                Switch::new("settings-sync-enabled")
                    .checked(self.sync_enabled)
                    .accessibility_label(t("settings.sync_enabled"))
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.sync_enabled = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .child(Separator::horizontal())
            .child(
                Form::new()
                    .columns(6)
                    .gap_x_4()
                    .gap_y_3()
                    .child(
                        Field::new()
                            .label(t("settings.endpoint"))
                            .col_span(6)
                            .child(
                                Input::new(&self.endpoint)
                                    .id("settings-endpoint-input")
                                    .aria_label(t("settings.endpoint")),
                            ),
                    )
                    .child(
                        Field::new().label(t("settings.region")).col_span(2).child(
                            Input::new(&self.region)
                                .id("settings-region-input")
                                .aria_label(t("settings.region")),
                        ),
                    )
                    .child(
                        Field::new().label(t("settings.bucket")).col_span(2).child(
                            Input::new(&self.bucket)
                                .id("settings-bucket-input")
                                .aria_label(t("settings.bucket")),
                        ),
                    )
                    .child(
                        Field::new().label(t("settings.prefix")).col_span(2).child(
                            Input::new(&self.prefix)
                                .id("settings-prefix-input")
                                .aria_label(t("settings.prefix")),
                        ),
                    )
                    .child(
                        Field::new()
                            .label(t("settings.access_key_id"))
                            .col_span(3)
                            .child(
                                Input::new(&self.access_key_id)
                                    .id("settings-access-key-input")
                                    .aria_label(t("settings.access_key_id")),
                            ),
                    )
                    .child(
                        Field::new()
                            .label(t("settings.secret_access_key"))
                            .col_span(3)
                            .child(
                                Input::new(&self.secret_access_key)
                                    .id("settings-secret-key-input")
                                    .content_type(InputContentType::Password)
                                    .mask_toggle()
                                    .aria_label(t("settings.secret_access_key")),
                            ),
                    )
                    .child(
                        Field::new().label_indent(false).col_span(6).child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t("settings.credentials_note")),
                        ),
                    )
                    .child(
                        Field::new().label_indent(false).col_span(3).child(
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
                        Field::new().label_indent(false).col_span(3).child(
                            Checkbox::new("settings-allow-http")
                                .label(t("settings.allow_http"))
                                .checked(self.allow_http)
                                .on_change(cx.listener(|this, checked, _, cx| {
                                    this.allow_http = *checked;
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("settings-test")
                            .label(t(if self.testing {
                                "settings.testing"
                            } else {
                                "settings.test_connection"
                            }))
                            .outline()
                            .loading(self.testing)
                            .disabled(restoring || self.testing)
                            .on_click(move |_, window, cx| {
                                let form = test_form.clone();
                                let _ = test_app.update(cx, |app, cx| {
                                    app.test_connection(form, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("settings-sync-now")
                            .label(t("settings.sync_now"))
                            .outline()
                            .disabled(restoring)
                            .on_click(move |_, window, cx| {
                                let _ = sync_app.update(cx, |app, cx| {
                                    app.sync_now(window, cx);
                                });
                            }),
                    ),
            )
            .child(Separator::horizontal())
            .child(self.render_restore(restoring, cx))
            .into_any_element()
    }

    fn render_restore(&self, restoring: bool, cx: &mut Context<Self>) -> impl IntoElement {
        // A restore would replace the vault under a running or half-confirmed security operation.
        let securing = self.app.upgrade().is_some_and(|app| {
            app.read(cx)
                .encryption_panel
                .read(cx)
                .blocks_reconfiguration()
        });
        let restore_app = self.app.clone();
        let restore_form = cx.entity();
        setting_row(
            t("settings.restore"),
            t("settings.restore_note"),
            Button::new("settings-restore")
                .label(t(if restoring {
                    "settings.restoring"
                } else {
                    "settings.restore_action"
                }))
                .outline()
                .loading(restoring)
                .disabled(restoring || securing)
                .on_click(move |_, window, cx| {
                    let form = restore_form.clone();
                    let _ = restore_app.update(cx, |app, cx| {
                        app.restore_vault(form, window, cx);
                    });
                }),
            cx,
        )
    }

    fn render_encryption(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.app.upgrade() {
            Some(app) => app.read(cx).encryption_panel.clone().into_any_element(),
            None => div().into_any_element(),
        }
    }
}

/// A title and its explanation on the leading side, with the control they describe trailing.
pub(crate) fn setting_row(
    title: SharedString,
    note: SharedString,
    control: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_4()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_sm().font_medium().child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(note),
                ),
        )
        .child(div().flex_shrink_0().child(control))
}

impl Render for SettingsForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let restoring = self
            .app
            .upgrade()
            .is_some_and(|app| app.read(cx).restore_in_flight);
        let content = match self.page {
            SettingsPage::General => self.render_general(cx),
            SettingsPage::Sync => self.render_sync(restoring, cx),
            SettingsPage::Encryption => self.render_encryption(cx),
        };
        div().flex().size_full().child(self.render_nav(cx)).child(
            // Keyed by page so that each one keeps its own scroll position.
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_y_scrollbar()
                .id(self.page.content_id())
                .p_4()
                .child(content),
        )
    }
}
