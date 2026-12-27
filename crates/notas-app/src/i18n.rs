//! Localized UI lookup and parameterized copy backed by compile-time TOML resources.

use std::borrow::Cow;
use std::cell::Cell;

use gpui_kit::SharedString;
use notas_core::config::Language;
use notas_core::sync::SyncReport;

thread_local! {
    /// GPUI renders and handles events on the UI thread; tests on other threads stay isolated.
    static CURRENT_LANGUAGE: Cell<Language> = const { Cell::new(Language::English) };
}

/// Select the locale used by subsequent UI rendering on this thread.
pub(crate) fn set_language(language: Language) {
    CURRENT_LANGUAGE.with(|current| current.set(language));
}

fn current_language() -> Language {
    CURRENT_LANGUAGE.with(Cell::get)
}

/// Translate a UI string key into the current locale without allocating for static copy.
pub fn t(key: &'static str) -> SharedString {
    match rust_i18n::t!(key, locale = current_language().code()) {
        Cow::Borrowed(text) => SharedString::new_static(text),
        Cow::Owned(text) => SharedString::from(text),
    }
}

/// Confirmation title for deleting a note.
pub fn delete_title(name: &str) -> String {
    rust_i18n::t!(
        "delete.title",
        locale = current_language().code(),
        name = name
    )
    .into_owned()
}

/// Parent location shown in the new-folder dialog.
pub fn new_folder_location(parent: Option<&str>) -> String {
    let locale = current_language().code();
    match parent {
        Some(parent) => rust_i18n::t!("folder.location", locale = locale, parent = parent),
        None => rust_i18n::t!("folder.location_root", locale = locale),
    }
    .into_owned()
}

/// Sync error text with the pending retry delay.
pub fn sync_retry_error(message: &str, retry_in_secs: u64) -> String {
    rust_i18n::t!(
        "sync.retry_error",
        locale = current_language().code(),
        message = message,
        retry_in_secs = retry_in_secs
    )
    .into_owned()
}

/// Classified summary used by sync notifications.
pub fn sync_report_summary(report: &SyncReport) -> String {
    let key = if report.initialized_empty {
        "sync.report.summary_initialized"
    } else {
        "sync.report.summary"
    };
    rust_i18n::t!(
        key,
        locale = current_language().code(),
        uploaded = report.uploaded,
        downloaded = report.downloaded,
        deleted_local = report.deleted_local,
        tombstoned = report.tombstoned,
        conflicts = report.conflicts,
        deletions_kept = report.deletions_kept,
        active_entries = report.active_entries
    )
    .into_owned()
}

/// Title for the deletion confirmation decision.
pub fn deletion_plan_title(deletions: usize, whole_vault: bool) -> String {
    let locale = current_language().code();
    if whole_vault {
        rust_i18n::t!("sync.deletions.plan_title_all", locale = locale).into_owned()
    } else {
        rust_i18n::t!(
            "sync.deletions.plan_title",
            locale = locale,
            deletions = deletions
        )
        .into_owned()
    }
}

/// Error shown inside the search overlay.
pub fn search_error(message: &str) -> String {
    rust_i18n::t!(
        "search.error",
        locale = current_language().code(),
        message = message
    )
    .into_owned()
}

/// Line metadata shown for a full-text search result.
pub fn search_line(line: usize) -> String {
    rust_i18n::t!(
        "search.line",
        locale = current_language().code(),
        line = line
    )
    .into_owned()
}

pub fn encryption_committed_error(message: &str) -> String {
    rust_i18n::t!(
        "encryption.committed_error",
        locale = current_language().code(),
        message = message
    )
    .into_owned()
}

pub fn encryption_qr_error(message: &str) -> String {
    rust_i18n::t!(
        "encryption.qr_error",
        locale = current_language().code(),
        message = message
    )
    .into_owned()
}

pub fn plaintext_backup_warning(prefix: &str) -> String {
    rust_i18n::t!(
        "encryption.plaintext_backup_warning",
        locale = current_language().code(),
        prefix = prefix
    )
    .into_owned()
}

pub fn migration_target(target: &str) -> String {
    rust_i18n::t!(
        "encryption.migration_target",
        locale = current_language().code(),
        target = target
    )
    .into_owned()
}

pub fn migration_settings_retry(target: &str) -> String {
    rust_i18n::t!(
        "encryption.migration_settings_retry",
        locale = current_language().code(),
        target = target
    )
    .into_owned()
}

pub fn pairing_expiry(expires_at: i64) -> String {
    rust_i18n::t!(
        "encryption.pairing_expiry",
        locale = current_language().code(),
        expires_at = expires_at
    )
    .into_owned()
}

pub fn migration_config_save_error(error: &str) -> String {
    rust_i18n::t!(
        "encryption.migration_config_save_error",
        locale = current_language().code(),
        error = error
    )
    .into_owned()
}

pub fn security_context_open_error(error: &str) -> String {
    rust_i18n::t!(
        "encryption.security_context_open_error",
        locale = current_language().code(),
        error = error
    )
    .into_owned()
}

pub fn revoke_warning(alias: &str) -> String {
    rust_i18n::t!(
        "encryption.revoke_warning",
        locale = current_language().code(),
        alias = alias
    )
    .into_owned()
}

/// Locale key naming the credential store behind the system keystore on this platform: Secret
/// Service on Linux and Credential Manager on Windows.
#[cfg(not(target_os = "windows"))]
const SYSTEM_STORE_KEY: &str = "encryption.store_secret_service";
#[cfg(target_os = "windows")]
const SYSTEM_STORE_KEY: &str = "encryption.store_credential_manager";

/// Render `key`, a template whose only placeholder is the localized platform store name.
fn with_system_store(key: &'static str) -> SharedString {
    let locale = current_language().code();
    let store = rust_i18n::t!(SYSTEM_STORE_KEY, locale = locale);
    SharedString::from(rust_i18n::t!(key, locale = locale, store = store).into_owned())
}

/// Status line for vault credentials kept in the operating system's credential store.
pub fn keystore_system_status() -> SharedString {
    with_system_store("encryption.keystore_system")
}

/// Status line shown when only an encrypted password file can hold the vault credentials.
pub fn keystore_password_required() -> SharedString {
    with_system_store("encryption.keystore_password_required")
}

/// Label of the storage password field, which the system keystore makes optional.
pub fn optional_password_label() -> SharedString {
    with_system_store("encryption.optional_password")
}

/// Explanation under the storage password field.
pub fn password_fallback_note() -> SharedString {
    with_system_store("encryption.password_fallback_note")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn locale_messages(locale: &str) -> BTreeMap<String, String> {
        crate::_rust_i18n_backend()
            .messages_for_locale(locale)
            .unwrap_or_default()
            .into_iter()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    fn placeholders(text: &str) -> BTreeSet<&str> {
        let mut placeholders = BTreeSet::new();
        let mut rest = text;
        while let Some(start) = rest.find("%{") {
            rest = &rest[start + 2..];
            let Some(end) = rest.find('}') else {
                break;
            };
            placeholders.insert(&rest[..end]);
            rest = &rest[end + 1..];
        }
        placeholders
    }

    #[test]
    fn resources_include_only_expected_locales_with_matching_keys() {
        let mut locales = crate::_rust_i18n_available_locales()
            .into_iter()
            .map(|locale| locale.into_owned())
            .collect::<Vec<_>>();
        locales.sort();
        assert_eq!(locales, vec!["en-US".to_string(), "zh-CN".to_string()]);

        let english = locale_messages("en-US");
        let chinese = locale_messages("zh-CN");
        assert!(!english.is_empty());
        assert_eq!(
            english.keys().collect::<Vec<_>>(),
            chinese.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn localized_templates_use_matching_placeholders() {
        let english = locale_messages("en-US");
        let chinese = locale_messages("zh-CN");
        for (key, english_text) in &english {
            let chinese_text = &chinese[key];
            assert_eq!(
                placeholders(english_text),
                placeholders(chinese_text),
                "placeholder mismatch in {key}"
            );
        }
    }

    #[test]
    fn chinese_translates_static_and_parameterized_copy() {
        let previous = current_language();
        set_language(Language::Chinese);

        assert_eq!(t("common.save"), "保存");
        assert_eq!(t("sync.report.conflicts"), "冲突副本");
        assert_eq!(delete_title("Roadmap"), "删除“Roadmap”？");
        assert_eq!(sync_retry_error("network", 15), "network（15 秒后重试）");

        set_language(previous);
    }

    #[test]
    fn unknown_keys_remain_visible_in_english() {
        let previous = current_language();
        set_language(Language::English);

        assert_eq!(t("sync.report.conflicts"), "Conflict copies");
        assert_eq!(t("missing.intent.key"), "missing.intent.key");

        set_language(previous);
    }
}
