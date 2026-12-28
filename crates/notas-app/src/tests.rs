//! UI integration tests for the Notas application shell and core workflows.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::text::CaretAffinity;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, ClipboardEntry, ClipboardItem, ElementId, Entity,
    ExternalPaths, Image, ImageFormat, InputEvent, MouseButton, ScrollDelta, ScrollEvent,
    TestAppContext, WindowBounds, WindowOptions, point, px, size,
};
use notas_core::config::{self, AppPaths, Config, Language, S3Config, ThemePreference};
use notas_core::index::Index;
use notas_core::sync::{
    DeletionDirection, DeletionResolution, ENCRYPTED_MANIFEST_SCHEMA_VERSION, LocalSyncState,
    PlannedDeletion, STATE_SCHEMA_VERSION, SyncPlan, SyncReport, save_sync_state,
};
use tempfile::TempDir;

use crate::app::{NotasApp, apply_theme};
use crate::index_worker::IndexEvent;
use crate::mermaid::MermaidState;
use crate::mermaid_engine::DiagramErrorKind;
use crate::model::{
    DEFAULT_ZOOM_PERCENT, MAX_ZOOM_PERCENT, MIN_ZOOM_PERCENT, SaveState, SyncStatus, ViewMode,
    load_ui_state,
};
use crate::search::SearchScope;
use crate::settings::SettingsPage;
use crate::sync_worker::{
    DeviceSnapshot, KeystoreStatus, PairingRole, SecurityCommand, SecurityEvent, SecurityOperation,
    SecurityProtocol, SecurityRequest, SecuritySnapshot, SyncCommand, SyncContext, SyncEvent,
    VaultLockState,
};
use zeroize::Zeroizing;

fn paths_for(temp: &TempDir) -> AppPaths {
    AppPaths::new(temp.path().join("config"), temp.path().join("data"))
}

/// The root the application reports for an existing vault directory. It canonicalizes the path
/// when opening the vault, and temporary directories on Windows use 8.3 short names.
fn opened_root(path: &Path) -> std::path::PathBuf {
    dunce::canonicalize(path).unwrap()
}

async fn launch(cx: &mut TestAppContext, paths: AppPaths) -> (AnyWindowHandle, Entity<NotasApp>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::bind_keys(cx);
    });
    cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1280.), px(800.)),
                ))),
                ..Default::default()
            },
            cx,
            move |window, cx| cx.new(|cx| NotasApp::with_paths(paths, window, cx)),
        )
    })
    .await
    .expect("open test window")
}

fn write_note(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn flush(cx: &mut TestAppContext) {
    cx.run_until_parked();
}

fn settle_dialog(cx: &mut TestAppContext) {
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
}

fn app_read<R>(cx: &TestAppContext, app: &Entity<NotasApp>, f: impl FnOnce(&NotasApp) -> R) -> R {
    cx.read(|cx| f(app.read(cx)))
}
fn current_editor_value(cx: &TestAppContext, app: &Entity<NotasApp>) -> String {
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        state
            .current
            .as_ref()
            .map(|note| note.editor.read(app_cx).value())
            .unwrap_or_default()
            .to_string()
    })
}

fn test_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    image::ImageBuffer::from_pixel(1, 1, image::Rgba([10u8, 20, 30, 255]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

fn drain_sync_commands(cx: &TestAppContext, app: &Entity<NotasApp>) -> Vec<SyncCommand> {
    app_read(cx, app, |state| {
        let receiver = state
            .sync_command_rx
            .as_ref()
            .expect("headless app retains its sync command receiver");
        let mut commands = Vec::new();
        while let Ok(command) = receiver.try_recv() {
            commands.push(command);
        }
        commands
    })
}

fn test_s3() -> S3Config {
    S3Config {
        endpoint: "https://s3.example.test".into(),
        region: "us-east-1".into(),
        bucket: "notes-bucket".into(),
        prefix: "notas".into(),
        access_key_id: "test-access".into(),
        secret_access_key: "test-secret".into(),
        path_style: true,
        allow_http: false,
        encryption_required: false,
    }
}

fn security_snapshot(protocol: SecurityProtocol, lock_state: VaultLockState) -> SecuritySnapshot {
    SecuritySnapshot {
        protocol,
        lock_state,
        keystore: if protocol == SecurityProtocol::Legacy {
            KeystoreStatus::None
        } else {
            KeystoreStatus::PasswordRequired
        },
        prefix: Some("notas".into()),
        vault_id: Some("4d3d2f1e-0f7b-4f6f-b0d5-4b7eeef5f0a1".into()),
        keyset_id: Some("keyset-test".into()),
        key_generation: 1,
        device_alias: Some("device-current".into()),
        can_unlock: true,
        devices: vec![DeviceSnapshot {
            alias: "device-current".into(),
            device_id: "current-device-id".into(),
            paired_at: 42,
            current: true,
        }],
        ..Default::default()
    }
}

fn inject_security_event(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    app: &Entity<NotasApp>,
    event: SecurityEvent,
) {
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(SyncEvent::Security(event), window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
}

/// Navigation rows are identified by their own id under the sidebar's only menu.
fn settings_nav_id(page: SettingsPage) -> ElementId {
    ElementId::NamedChild(Arc::new(page.nav_id().into()), "0".into())
}

fn show_settings_page(page: SettingsPage, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.render_frame(cx);
    window.click(settings_nav_id(page), cx);
    window.render_frame(cx);
}

fn open_encryption_from_settings(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.click("open-settings", cx);
    show_settings_page(SettingsPage::Encryption, window, cx);
    assert!(window.try_find("encryption-enabled").is_some());
}

/// Dismiss the settings and come back to the Encryption page, as a user resuming a flow would.
fn reopen_encryption(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_, window, cx| window.click("settings-cancel", cx))
        .unwrap();
    settle_dialog(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        open_encryption_from_settings(window, cx);
    })
    .unwrap();
}

fn only_security_request(commands: &[SyncCommand]) -> &SecurityRequest {
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::Security(request) => request,
        _ => panic!("expected a security command"),
    }
}

fn test_recovery_phrase() -> Zeroizing<String> {
    let mut words = vec!["abandon"; 23];
    words.push("art");
    Zeroizing::new(words.join(" "))
}

fn mixed_deletion_plan() -> SyncPlan {
    SyncPlan {
        fingerprint: "plan-a".into(),
        planned_at: 42,
        deletions: vec![
            PlannedDeletion {
                path: "Local.md".into(),
                direction: DeletionDirection::Local,
            },
            PlannedDeletion {
                path: "Remote.md".into(),
                direction: DeletionDirection::Remote,
            },
        ],
        report: SyncReport {
            active_entries: 1,
            ..Default::default()
        },
    }
}

#[gpui_kit::test]
async fn onboarding_opens_a_vault_and_persists_config(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Welcome.md", "# Welcome\n");

    let (handle, app) = launch(cx, paths.clone()).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(app.read(cx).vault.is_none());

        // Opening without a vault path shows an inline validation error.
        window.click("onboarding-open", cx);
        assert!(app.read(cx).onboarding_error.is_some());
        assert!(app.read(cx).vault.is_none());

        window.click("onboarding-vault-input", cx);
        window.input(vault.to_string_lossy().as_ref(), cx);
        window.click("onboarding-open", cx);
    })
    .unwrap();
    flush(cx);

    app_read(cx, &app, |state| {
        let opened = state.vault.as_ref().expect("vault opened");
        assert_eq!(opened.root, dunce::canonicalize(&vault).unwrap());
        assert!(state.onboarding_error.is_none());
        assert_eq!(state.notes.len(), 1);
        assert_eq!(state.notes[0].rel_path, "Welcome.md");
    });

    let saved = config::load_config(&paths).unwrap();
    assert_eq!(saved.vault, Some(dunce::canonicalize(&vault).unwrap()));
    #[cfg(unix)]
    {
        let mode = fs::metadata(paths.config_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[gpui_kit::test]
async fn editing_autosaves_and_mode_shortcuts_work(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Welcome.md", "Hello world\n\n- [ ] task\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        app.update(cx, |app, cx| {
            assert!(app.open_note("Welcome.md", None, window, cx));
        });
        window.render_frame(cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(
            state.current.as_ref().map(|note| note.rel_path.as_str()),
            Some("Welcome.md")
        );
        assert_eq!(state.save_state, SaveState::Saved);
    });

    // The editor has focus after opening; typing marks the note dirty.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("INSIGHT ", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.current.as_ref().unwrap().dirty);
        assert_eq!(state.save_state, SaveState::Dirty);
    });

    // Mode actions are bound on the root view.
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-2", cx);
    })
    .unwrap();
    app_read(cx, &app, |state| assert_eq!(state.mode, ViewMode::Split));
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-3", cx);
    })
    .unwrap();
    app_read(cx, &app, |state| assert_eq!(state.mode, ViewMode::Preview));
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-1", cx);
    })
    .unwrap();
    app_read(cx, &app, |state| assert_eq!(state.mode, ViewMode::Source));

    // The 500 ms autosave debounce fires on the test clock.
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(!state.current.as_ref().unwrap().dirty);
        assert_eq!(state.save_state, SaveState::Saved);
    });
    let on_disk = fs::read_to_string(vault.join("Welcome.md")).unwrap();
    assert!(
        on_disk.starts_with("INSIGHT "),
        "unexpected disk content: {on_disk:?}"
    );

    // Ctrl+S saves immediately.
    cx.update_window(handle, |_, window, cx| {
        window.input("!", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.save_state, SaveState::Dirty);
    });
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-s", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.save_state, SaveState::Saved);
    });
    assert!(
        fs::read_to_string(vault.join("Welcome.md"))
            .unwrap()
            .starts_with("INSIGHT !")
    );
}

#[gpui_kit::test]
async fn editor_auto_pairs_brackets_and_quotes(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (handle, app) = launch_note(cx, &temp, &[("Pairs.md", "")], ViewMode::Source).await;

    for (opener, closer) in [("(", ")"), ("[", "]"), ("{", "}"), ("\"", "\""), ("'", "'")] {
        set_source(cx, handle, &app, "");
        cx.update_window(handle, |_, window, cx| {
            let editor = app.read(cx).current.as_ref().unwrap().editor.clone();
            editor.update(cx, |state, cx| state.set_selected_range(0..0, cx));
            window.render_frame(cx);
        })
        .unwrap();

        cx.update_window(handle, |_, window, cx| window.input(opener, cx))
            .unwrap();
        cx.read(|cx| {
            let note = app.read(cx).current.as_ref().unwrap();
            let editor = note.editor.read(cx);
            assert_eq!(editor.value().to_string(), format!("{opener}{closer}"));
            assert_eq!(editor.selected_range(), 1..1);
        });

        // Typing the closer moves past the inserted closer instead of duplicating it.
        cx.update_window(handle, |_, window, cx| window.input(closer, cx))
            .unwrap();
        cx.read(|cx| {
            let note = app.read(cx).current.as_ref().unwrap();
            let editor = note.editor.read(cx);
            assert_eq!(editor.value().to_string(), format!("{opener}{closer}"));
            assert_eq!(editor.selected_range(), 2..2);
        });
    }
}

#[gpui_kit::test]
async fn zoom_shortcuts_scale_editor_and_preview_and_persist(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let source = "# Heading\n\nBody text for zoom.\n\n```rust\nfn main() {}\n```\n";
    let (handle, app) = launch_note(cx, &temp, &[("Zoom.md", source)], ViewMode::Split).await;
    let body_offset = source.find("Body text").unwrap();
    let code_offset = source.find("fn main").unwrap();
    let press = |cx: &mut TestAppContext, key: &str| {
        cx.update_window(handle, |_, window, cx| window.press(key, cx))
            .unwrap();
    };
    let measure = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.read(|cx| {
            let app = app.read(cx);
            let note = app.current.as_ref().unwrap();
            let editor = f32::from(note.editor.read(cx).line_height().expect("editor laid out"));
            let body = note
                .preview
                .read(cx)
                .bounds_for_source_offset(body_offset, CaretAffinity::Downstream)
                .expect("body text painted");
            let code = note
                .preview
                .read(cx)
                .bounds_for_source_offset(code_offset, CaretAffinity::Downstream)
                .expect("code block painted");
            (
                editor,
                f32::from(body.size.height),
                f32::from(code.size.height),
            )
        })
    };
    let assert_scaled = |what: &str, actual: f32, baseline: f32, scale: f32| {
        let expected = baseline * scale;
        assert!(
            (actual - expected).abs() <= 1.0,
            "{what}: expected {expected} at {scale}x, got {actual} (baseline {baseline})"
        );
    };

    app_read(cx, &app, |state| {
        assert_eq!(state.zoom_percent, DEFAULT_ZOOM_PERCENT)
    });
    let baseline = measure(cx);
    assert!(baseline.0 > 0.0 && baseline.1 > 0.0 && baseline.2 > 0.0);

    press(cx, "ctrl-=");
    app_read(cx, &app, |state| assert_eq!(state.zoom_percent, 110));
    let zoomed = measure(cx);
    assert_scaled("editor", zoomed.0, baseline.0, 1.1);
    assert_scaled("preview body", zoomed.1, baseline.1, 1.1);
    assert_scaled("preview code", zoomed.2, baseline.2, 1.1);

    press(cx, "ctrl-+");
    app_read(cx, &app, |state| assert_eq!(state.zoom_percent, 120));
    press(cx, "ctrl--");
    app_read(cx, &app, |state| assert_eq!(state.zoom_percent, 110));
    let ui_state_path = paths_for(&temp).vault_ui_state_path(&temp.path().join("vault"));
    assert_eq!(load_ui_state(&ui_state_path).zoom_percent, 110);

    press(cx, "ctrl-0");
    app_read(cx, &app, |state| {
        assert_eq!(state.zoom_percent, DEFAULT_ZOOM_PERCENT)
    });
    for _ in 0..2 {
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
    }
    let reset = measure(cx);
    assert!((reset.0 - baseline.0).abs() <= 0.01);
    assert!((reset.1 - baseline.1).abs() <= 0.01);
    assert!((reset.2 - baseline.2).abs() <= 0.01);

    for _ in 0..6 {
        press(cx, "ctrl--");
    }
    app_read(cx, &app, |state| {
        assert_eq!(state.zoom_percent, MIN_ZOOM_PERCENT)
    });
    cx.update(|cx| app.update(cx, |app, cx| app.set_zoom_percent(240, cx)));
    press(cx, "ctrl-=");
    app_read(cx, &app, |state| {
        assert_eq!(state.zoom_percent, MAX_ZOOM_PERCENT)
    });
    press(cx, "ctrl-=");
    app_read(cx, &app, |state| {
        assert_eq!(state.zoom_percent, MAX_ZOOM_PERCENT)
    });
}

#[gpui_kit::test]
async fn rapid_zoom_updates_editor_now_and_coalesces_preview_layout(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let source = "# Heading\n\nBody text for zoom.\n";
    let (handle, app) = launch_note(cx, &temp, &[("Zoom.md", source)], ViewMode::Split).await;
    let body_offset = source.find("Body text").unwrap();
    let press = |cx: &mut TestAppContext, key: &str| {
        cx.update_window(handle, |_, window, cx| window.press(key, cx))
            .unwrap();
    };
    let measure = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.read(|cx| {
            let app = app.read(cx);
            let note = app.current.as_ref().unwrap();
            let editor = f32::from(note.editor.read(cx).line_height().expect("editor laid out"));
            let body = note
                .preview
                .read(cx)
                .bounds_for_source_offset(body_offset, CaretAffinity::Downstream)
                .expect("body text painted");
            (editor, f32::from(body.size.height))
        })
    };

    let baseline = measure(cx);
    press(cx, "ctrl-=");
    let first = measure(cx);
    assert!((first.0 - baseline.0 * 1.1).abs() <= 1.0);
    assert!((first.1 - baseline.1 * 1.1).abs() <= 1.0);

    // The next repeat updates the editor immediately but keeps the preview's
    // expensive full reflow from running until the burst pauses.
    press(cx, "ctrl-=");
    let second = measure(cx);
    assert!((second.0 - baseline.0 * 1.2).abs() <= 1.0);
    assert!((second.1 - baseline.1 * 1.1).abs() <= 1.0);

    for _ in 0..2 {
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
    }
    let settled = measure(cx);
    assert!((settled.0 - baseline.0 * 1.2).abs() <= 1.0);
    assert!((settled.1 - baseline.1 * 1.2).abs() <= 1.0);
}

#[gpui_kit::test]
async fn persisted_zoom_percent_is_clamped_when_opening_a_vault(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Welcome.md", "Hello");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let ui_state_path = paths.vault_ui_state_path(&vault);
    fs::create_dir_all(ui_state_path.parent().unwrap()).unwrap();
    fs::write(&ui_state_path, br#"{"zoom_percent":1}"#).unwrap();

    let (_handle, app) = launch(cx, paths).await;
    app_read(cx, &app, |state| {
        assert_eq!(state.zoom_percent, MIN_ZOOM_PERCENT)
    });
}

#[gpui_kit::test]
async fn markdown_toolbar_formats_selection_and_restores_source_mode(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Welcome.md", "Hello world\nSecond line");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Welcome.md", None, window, cx));
        });
        window.render_frame(cx);

        let bold = window.find("markdown-bold");
        let italic = window.find("markdown-italic");
        assert_eq!(bold.bounds().origin.y, italic.bounds().origin.y);
        assert!(bold.bounds().origin.x < italic.bounds().origin.x);
        assert!(bold.bounds().top() > window.find("note-title").bounds().bottom());

        let editor = app.read(cx).current.as_ref().unwrap().editor.clone();
        editor.update(cx, |state, cx| state.set_selected_range(0..5, cx));
        window.click("markdown-bold", cx);

        let state = app.read(cx);
        let note = state.current.as_ref().unwrap();
        assert_eq!(note.editor.read(cx).value(), "**Hello** world\nSecond line");
        assert_eq!(note.editor.read(cx).selected_range(), 2..7);
        assert!(note.dirty);
    })
    .unwrap();
    flush(cx);
    assert_eq!(
        current_editor_value(cx, &app),
        "**Hello** world\nSecond line"
    );

    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-3", cx);
    })
    .unwrap();
    app_read(cx, &app, |state| assert_eq!(state.mode, ViewMode::Preview));

    cx.update_window(handle, |_, window, cx| {
        window.click("markdown-italic", cx);
        let state = app.read(cx);
        assert_eq!(state.mode, ViewMode::Source);
        let note = state.current.as_ref().unwrap();
        assert_eq!(
            note.editor.read(cx).value(),
            "***Hello*** world\nSecond line"
        );
        assert_eq!(note.editor.read(cx).selected_range(), 3..8);
    })
    .unwrap();
    flush(cx);
    assert_eq!(
        current_editor_value(cx, &app),
        "***Hello*** world\nSecond line"
    );
}

#[gpui_kit::test]
async fn markdown_toolbar_inserts_heading_levels(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Headings.md", "Title\nSection\nDetail");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Headings.md", None, window, cx));
        });
        window.render_frame(cx);

        let heading1 = window.find("markdown-heading-1");
        let heading2 = window.find("markdown-heading-2");
        let heading3 = window.find("markdown-heading-3");
        assert_eq!(heading1.bounds().origin.y, heading2.bounds().origin.y);
        assert_eq!(heading2.bounds().origin.y, heading3.bounds().origin.y);
        assert!(heading1.bounds().origin.x < heading2.bounds().origin.x);
        assert!(heading2.bounds().origin.x < heading3.bounds().origin.x);

        let editor = app.read(cx).current.as_ref().unwrap().editor.clone();
        for (id, range, expected) in [
            ("markdown-heading-3", 14..20, "Title\nSection\n### Detail"),
            ("markdown-heading-2", 6..13, "Title\n## Section\n### Detail"),
            (
                "markdown-heading-1",
                0..5,
                "# Title\n## Section\n### Detail",
            ),
        ] {
            editor.update(cx, |state, cx| state.set_selected_range(range, cx));
            window.click(id, cx);
            assert_eq!(editor.read(cx).value(), expected);
        }
    })
    .unwrap();
    flush(cx);
}

#[gpui_kit::test]
async fn search_finds_and_opens_a_fuzzy_title_match(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Welcome.md", "# Welcome\n");
    write_note(&vault, "Notes/Project Plan.md", "# Project Plan\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-search", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(
            state
                .search
                .as_ref()
                .is_some_and(|overlay| overlay.scope == SearchScope::All)
        );
    });

    cx.update_window(handle, |_, window, cx| {
        window.input("pp", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.search.as_ref().map(|s| s.query.as_str()), Some("pp"));
        assert_eq!(state.title_hits.len(), 1);
        assert_eq!(state.title_hits[0].path, "Notes/Project Plan.md");
        assert_eq!(state.search_rows.len(), 1);
        assert_eq!(state.search_rows[0].folder.text, "Notes");
        assert!(!state.search_rows[0].title.ranges.is_empty());
        assert!(!state.search_rows[0].content);
    });

    cx.update_window(handle, |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.search.is_none());
        assert_eq!(
            state.current.as_ref().map(|note| note.rel_path.as_str()),
            Some("Notes/Project Plan.md")
        );
    });
}

#[gpui_kit::test]
async fn encrypted_local_state_persists_requirement_before_configuration(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let state_path = paths.vault_sync_state_path(&vault);
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    save_sync_state(
        &state_path,
        &LocalSyncState {
            schema_version: STATE_SCHEMA_VERSION,
            protocol_version: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
            vault_id: Some("4d3d2f1e-0f7b-4f6f-b0d5-4b7eeef5f0a1".into()),
            key_generation: 1,
            keyset_id: Some("keyset-test".into()),
            device_alias: Some("device-test".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let (_handle, app) = launch(cx, paths.clone()).await;

    assert!(config::load_config(&paths).unwrap().s3.encryption_required);
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::Configure(context) => {
            assert!(context.s3.as_ref().unwrap().encryption_required);
        }
        _ => panic!("expected sync configuration"),
    }
}

#[gpui_kit::test]
async fn encrypted_snapshot_persists_requirement_without_replacing_settings(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let initial_s3 = test_s3();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            s3: initial_s3.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);

    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );

    let saved = config::load_config(&paths).unwrap();
    assert_eq!(
        saved.s3,
        S3Config {
            encryption_required: true,
            ..initial_s3
        }
    );
}

#[gpui_kit::test]
async fn settings_language_dropdown_switches_between_english_and_chinese(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let (handle, _app) = launch(cx, paths.clone()).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("onboarding-s3", cx);
        show_settings_page(SettingsPage::General, window, cx);
        window.click("settings-language", cx);
        window.press("down", cx);
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("settings-language").value(), Some("简体中文"));
        window.click("settings-save", cx);
    })
    .unwrap();
    flush(cx);

    assert_eq!(
        config::load_config(&paths).unwrap().language,
        Language::Chinese
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("onboarding-open").label(), Some("打开仓库"));
        window.click("onboarding-s3", cx);
        show_settings_page(SettingsPage::General, window, cx);
        window.click("settings-language", cx);
        window.press("up", cx);
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("settings-language").value(), Some("English"));
        window.click("settings-save", cx);
    })
    .unwrap();
    flush(cx);

    assert_eq!(
        config::load_config(&paths).unwrap().language,
        Language::English
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("onboarding-open").label(), Some("Open vault"));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn settings_pages_keep_edits_and_reveal_the_field_that_blocks_saving(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let missing = temp.path().join("missing");
    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("onboarding-s3", cx);
        window.render_frame(cx);
        // The onboarding entry is about S3, so it opens on the Sync page.
        assert!(window.try_find("settings-vault-input").is_none());
        window.click("settings-bucket-input", cx);
        window.input("typed-bucket", cx);

        show_settings_page(SettingsPage::General, window, cx);
        assert!(window.try_find("settings-bucket-input").is_none());
        window.click("settings-vault-input", cx);
        window.press("secondary-a", cx);
        window.input(&missing.display().to_string(), cx);

        show_settings_page(SettingsPage::Sync, window, cx);
        assert_eq!(
            window.find("settings-bucket-input").value(),
            Some("typed-bucket")
        );
        let save = window.find("settings-save").bounds();
        show_settings_page(SettingsPage::Encryption, window, cx);
        assert_eq!(window.find("settings-save").bounds(), save);

        window.click("settings-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-vault-input").is_some());

        // Restoring without a vault folder leads to the page that holds it.
        window.click("settings-vault-input", cx);
        window.press("secondary-a", cx);
        window.press("backspace", cx);
        show_settings_page(SettingsPage::Sync, window, cx);
        window.click("settings-restore", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-vault-input").is_some());
    })
    .unwrap();
    assert!(drain_sync_commands(cx, &app).is_empty());
}

#[gpui_kit::test]
async fn settings_dialog_preserves_encryption_requirement_when_saving_s3_credentials(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            s3: S3Config {
                encryption_required: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths.clone()).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.settings_form.is_some());
    });

    cx.update_window(handle, |_, window, cx| {
        show_settings_page(SettingsPage::Sync, window, cx);
        window.click("settings-endpoint-input", cx);
        window.input("http://127.0.0.1:9000", cx);
        window.click("settings-bucket-input", cx);
        window.input("notes-bucket", cx);
        window.click("settings-access-key-input", cx);
        window.input("access", cx);
        window.click("settings-secret-key-input", cx);
        window.input("secret", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-save", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.settings_form.is_some());
    });

    let saved = config::load_config(&paths).unwrap();
    assert_eq!(saved.s3.endpoint, "http://127.0.0.1:9000");
    assert_eq!(saved.s3.bucket, "notes-bucket");
    assert_eq!(saved.s3.access_key_id, "access");
    assert_eq!(saved.s3.secret_access_key, "secret");
    assert_eq!(saved.s3.region, "us-east-1");
    assert_eq!(saved.s3.prefix, "notas");
    assert!(!saved.s3.allow_http);
    assert!(saved.s3.encryption_required);
    #[cfg(unix)]
    {
        let mode = fs::metadata(paths.config_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[gpui_kit::test]
async fn status_bar_sync_switch_pauses_and_resumes_configured_sync(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("status-sync-enabled").is_some());
        window.click("status-sync-enabled", cx);
    })
    .unwrap();
    flush(cx);

    app_read(cx, &app, |state| {
        assert!(!state.config.sync_enabled);
        assert!(!state.config.sync_active());
        assert_eq!(state.sync_status, SyncStatus::Disabled);
    });
    assert!(!config::load_config(&paths).unwrap().sync_enabled);
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    assert!(matches!(
        &commands[0],
        SyncCommand::Configure(context) if context.s3.is_none()
    ));

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| app.sync_now(window, cx));
    })
    .unwrap();
    flush(cx);
    assert!(drain_sync_commands(cx, &app).is_empty());
    app_read(cx, &app, |state| {
        assert_eq!(state.sync_status, SyncStatus::Disabled)
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("status-sync-enabled", cx);
    })
    .unwrap();
    flush(cx);

    let expected_vault = dunce::canonicalize(&vault).unwrap();
    let expected_s3 = test_s3();
    app_read(cx, &app, |state| {
        assert!(state.config.sync_enabled);
        assert!(state.config.sync_active());
        assert!(matches!(
            state.sync_status,
            SyncStatus::Idle {
                last_synced_at: None
            }
        ));
    });
    assert!(config::load_config(&paths).unwrap().sync_enabled);
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::Configure(context) => {
            assert_eq!(context.s3.as_ref(), Some(&expected_s3));
            assert_eq!(
                context.vault_root.as_deref(),
                Some(expected_vault.as_path())
            );
        }
        _ => panic!("expected a configure command"),
    }
}

#[gpui_kit::test]
async fn settings_sync_switch_persists_through_save(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        show_settings_page(SettingsPage::Sync, window, cx);
        assert!(window.try_find("settings-sync-enabled").is_some());
        window.click("settings-sync-enabled", cx);
        window.render_frame(cx);
        window.click("settings-save", cx);
    })
    .unwrap();
    flush(cx);

    assert!(!config::load_config(&paths).unwrap().sync_enabled);
    app_read(cx, &app, |state| {
        assert!(!state.config.sync_enabled);
        assert_eq!(state.sync_status, SyncStatus::Disabled);
    });
    let commands = drain_sync_commands(cx, &app);
    assert!(matches!(
        commands.as_slice(),
        [SyncCommand::Configure(context)] if context.s3.is_none()
    ));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        show_settings_page(SettingsPage::Sync, window, cx);
        assert_eq!(window.find("settings-sync-enabled").checked(), Some(false));
        window.click("settings-sync-enabled", cx);
        window.render_frame(cx);
        window.click("settings-save", cx);
    })
    .unwrap();
    flush(cx);

    let expected_s3 = test_s3();
    assert!(config::load_config(&paths).unwrap().sync_enabled);
    app_read(cx, &app, |state| {
        assert!(state.config.sync_enabled);
        assert!(matches!(
            state.sync_status,
            SyncStatus::Idle {
                last_synced_at: None
            }
        ));
    });
    let commands = drain_sync_commands(cx, &app);
    assert!(matches!(
        commands.as_slice(),
        [SyncCommand::Configure(context)] if context.s3.as_ref() == Some(&expected_s3)
    ));
}

#[gpui_kit::test]
async fn status_bar_sync_switch_is_disabled_without_s3_configuration(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("status-sync-enabled").is_some());
        window.click("status-sync-enabled", cx);
    })
    .unwrap();
    flush(cx);

    app_read(cx, &app, |state| {
        assert!(!state.config.sync_enabled);
        assert!(!state.config.sync_active());
        assert_eq!(state.sync_status, SyncStatus::Disabled);
    });
    assert!(!config::load_config(&paths).unwrap().sync_enabled);
    assert!(drain_sync_commands(cx, &app).is_empty());
}

#[gpui_kit::test]
async fn fresh_launch_defaults_sync_off(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);

    app_read(cx, &app, |state| {
        assert!(!state.config.sync_enabled);
        assert!(!state.config.sync_active());
        assert_eq!(state.sync_status, SyncStatus::Disabled);
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("onboarding-s3", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("settings-sync-enabled").checked(), Some(false));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn full_text_search_opens_the_note_at_the_match(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(
        &vault,
        "Alpha.md",
        "# Alpha\n\nThe quick brown fox jumps.\n",
    );
    write_note(&vault, "Beta.md", "# Beta\n\nNothing to see here.\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-shift-f", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(
            state
                .search
                .as_ref()
                .is_some_and(|overlay| overlay.scope == SearchScope::Content)
        );
    });

    cx.update_window(handle, |_, window, cx| {
        window.input("quick", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.search.as_ref().unwrap().loading);
        assert!(state.title_hits.is_empty());
        assert!(state.search_rows.is_empty());
    });

    // Index workers are disabled in the test constructor; feed the real index result.
    let mut index = Index::open_in_memory().unwrap();
    index.sync_with_vault(&vault, false).unwrap();
    let hits = index.search("quick", 50).unwrap();
    assert_eq!(hits.len(), 1);
    let expected_offset = hits[0].byte_offset;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.search_generation;
            app.handle_index_event(
                IndexEvent::SearchResults {
                    generation,
                    query: "quick".into(),
                    hits,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.content_hits.len(), 1);
        assert_eq!(state.content_hits[0].path, "Alpha.md");
        assert!(!state.search.as_ref().unwrap().loading);
        assert_eq!(state.search_rows.len(), 1);
        assert_eq!(state.search_rows[0].line, Some(3));
        assert!(!state.search_rows[0].snippet.ranges.is_empty());
    });

    cx.update_window(handle, |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        assert!(state.search.is_none());
        let note = state.current.as_ref().unwrap();
        assert_eq!(note.rel_path, "Alpha.md");
        assert_eq!(
            note.editor.read(app_cx).selected_range().start,
            expected_offset
        );
    });
}

#[gpui_kit::test]
async fn search_switches_scopes_and_caches_content_results(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Projects/Project Plan.md", "# Project Plan\n");
    write_note(&vault, "Welcome.md", "# Welcome\n\nA pp marker line.\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-p", cx);
        window.input("pp", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.title_hits.len(), 1);
        assert_eq!(state.search_rows.len(), 1);
        assert!(state.search.as_ref().unwrap().loading);
    });

    // Switch to titles-only: same fuzzy row, spinner hidden, input refocused.
    cx.update_window(handle, |_, window, cx| {
        window.click("search-scope-titles", cx);
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        assert_eq!(state.search.as_ref().unwrap().scope, SearchScope::Titles);
        assert_eq!(state.search_rows.len(), 1);
        assert!(!state.search_rows[0].content);
        assert!(!state.search_state.read(app_cx).is_loading());
    });

    // Switching back to content shows the pending search again.
    cx.update_window(handle, |_, window, cx| {
        window.click("search-scope-content", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.search.as_ref().unwrap().scope, SearchScope::Content);
        assert!(state.search.as_ref().unwrap().loading);
        assert!(state.search_rows.is_empty());
    });

    let mut index = Index::open_in_memory().unwrap();
    index.sync_with_vault(&vault, false).unwrap();
    let hits = index.search("pp", 50).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "Welcome.md");
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.search_generation;
            app.handle_index_event(
                IndexEvent::SearchResults {
                    generation,
                    query: "pp".into(),
                    hits,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(!state.search.as_ref().unwrap().loading);
        assert_eq!(state.content_hits.len(), 1);
        assert_eq!(state.search_rows.len(), 1);
        assert!(state.search_rows[0].content);
        assert_eq!(state.search_rows[0].line, Some(3));
        assert!(!state.search_rows[0].snippet.ranges.is_empty());
    });

    // Titles remain usable after the cached content result arrives.
    cx.update_window(handle, |_, window, cx| {
        window.click("search-scope-titles", cx);
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        assert_eq!(state.search.as_ref().unwrap().scope, SearchScope::Titles);
        assert_eq!(state.search_rows.len(), 1);
        assert!(!state.search_rows[0].content);
        assert!(!state.search_state.read(app_cx).is_loading());
    });
}

#[gpui_kit::test]
async fn search_all_scope_merges_title_and_content_hits(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Quick.md", "# Note\n\nunrelated words\n");
    write_note(
        &vault,
        "Notes/Alpha.md",
        "# Alpha\n\nThe quick brown fox.\n",
    );
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-p", cx);
        window.input("quick", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.title_hits.len(), 1);
        assert_eq!(state.title_hits[0].path, "Quick.md");
        assert_eq!(state.search_rows.len(), 1);
    });

    let mut index = Index::open_in_memory().unwrap();
    index.sync_with_vault(&vault, false).unwrap();
    let hits = index.search("quick", 50).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].path, "Quick.md");
    assert_eq!(hits[1].path, "Notes/Alpha.md");
    let expected_offset = hits[1].byte_offset;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.search_generation;
            app.handle_index_event(
                IndexEvent::SearchResults {
                    generation,
                    query: "quick".into(),
                    hits,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        // The title hit comes first and is not duplicated by the full-text result.
        assert_eq!(state.search_rows.len(), 2);
        assert_eq!(state.search_rows[0].path, "Quick.md");
        assert!(!state.search_rows[0].content);
        assert_eq!(state.search_rows[1].path, "Notes/Alpha.md");
        assert!(state.search_rows[1].content);
        assert_eq!(state.search_rows[1].folder.text, "Notes");
        assert_eq!(state.search_rows[1].line, Some(3));
        assert!(!state.search_rows[1].snippet.ranges.is_empty());
    });

    cx.update_window(handle, |_, window, cx| {
        window.press("down", cx);
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        assert!(state.search.is_none());
        let note = state.current.as_ref().unwrap();
        assert_eq!(note.rel_path, "Notes/Alpha.md");
        assert_eq!(
            note.editor.read(app_cx).selected_range().start,
            expected_offset
        );
    });
}

#[gpui_kit::test]
async fn search_content_error_clears_loading_and_shows_the_error(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Alpha.md", "# Alpha\n\nThe quick brown fox.\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-shift-f", cx);
        window.input("quick", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.search.as_ref().unwrap().loading);
    });

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.search_generation;
            app.handle_index_event(
                IndexEvent::SearchFailed {
                    generation,
                    query: "quick".into(),
                    message: "database closed".into(),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        let overlay = state.search.as_ref().unwrap();
        assert!(!overlay.loading);
        assert_eq!(overlay.error.as_deref(), Some("database closed"));
        assert!(!state.search_state.read(app_cx).is_loading());
        assert!(state.content_hits.is_empty());
        assert!(state.search_rows.is_empty());
    });

    // A new query clears the error and starts a fresh search.
    cx.update_window(handle, |_, window, cx| {
        window.input("fox", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.search.as_ref().unwrap().error, None);
        assert!(state.search.as_ref().unwrap().loading);
    });
}

#[gpui_kit::test]
async fn external_changes_reload_and_resolve_conflicts(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Note.md", "Original\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        app.update(cx, |app, cx| {
            assert!(app.open_note("Note.md", None, window, cx));
        });
        window.render_frame(cx);
    })
    .unwrap();
    flush(cx);

    // A clean buffer reloads when the file changes on disk.
    write_note(&vault, "Note.md", "Changed on disk\n");
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.vault_generation;
            app.on_external_changes(generation, vec!["Note.md".into()], window, cx);
        });
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        let note = state.current.as_ref().unwrap();
        assert_eq!(note.editor.read(app_cx).value(), "Changed on disk\n");
        assert!(!note.dirty);
        assert_eq!(state.save_state, SaveState::Saved);
    });

    // A dirty buffer opens the conflict dialog instead of overwriting.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("local ", cx);
    })
    .unwrap();
    flush(cx);
    write_note(&vault, "Note.md", "Remote edit\n");
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.vault_generation;
            app.on_external_changes(generation, vec!["Note.md".into()], window, cx);
        });
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.external_conflict_open);
        assert!(state.current.as_ref().unwrap().dirty);
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("conflict-both", cx);
    })
    .unwrap();
    flush(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    flush(cx);

    cx.read(|app_cx| {
        let state = app.read(app_cx);
        assert!(!state.external_conflict_open);
        let note = state.current.as_ref().unwrap();
        assert_eq!(note.editor.read(app_cx).value(), "Remote edit\n");
        assert!(!note.dirty);
        assert_eq!(state.save_state, SaveState::Saved);
    });
    let conflict: Vec<_> = fs::read_dir(&vault)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains("(conflict "))
        .collect();
    assert_eq!(conflict.len(), 1, "expected one conflict copy");
    let conflict_content = fs::read_to_string(conflict[0].path()).unwrap();
    assert!(
        conflict_content.contains("local "),
        "unexpected conflict copy: {conflict_content:?}"
    );

    // External deletion keeps the buffer and marks the state.
    fs::remove_file(vault.join("Note.md")).unwrap();
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let generation = app.vault_generation;
            app.on_external_changes(generation, vec!["Note.md".into()], window, cx);
        });
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        let note = state.current.as_ref().unwrap();
        assert!(note.deleted_on_disk);
        assert_eq!(note.editor.read(app_cx).value(), "Remote edit\n");
        assert_eq!(state.save_state, SaveState::DeletedOnDisk);
    });
}

#[gpui_kit::test]
fn long_preview_consumes_vertical_wheel(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let content = (0..160)
        .map(|section| {
            format!(
                "## Section {section}\n\nParagraph {section} with preview scrolling content.\n\n"
            )
        })
        .collect::<String>();
    write_note(&vault, "Long.md", &content);
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            ..Default::default()
        },
    )
    .unwrap();

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::bind_keys(cx);
    });
    let (app, cx) = cx.add_window_view(|window, cx| NotasApp::with_paths(paths, window, cx));
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Long.md", None, window, cx));
            app.set_mode(ViewMode::Preview, window, cx);
        });
        window.draw(cx).clear(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let position = cx.update(|window, _| window.bounds().center());
    let before = app.read_with(cx, |app, cx| {
        let offset = app
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(cx)
            .list_state()
            .logical_scroll_top();
        (offset.item_ix, offset.offset_in_item)
    });
    cx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.), px(-600.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let after = app.read_with(cx, |app, cx| {
        let offset = app
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(cx)
            .list_state()
            .logical_scroll_top();
        (offset.item_ix, offset.offset_in_item)
    });

    assert_ne!(
        after, before,
        "the preview must consume vertical wheel input"
    );
}

#[gpui_kit::test]
fn split_wheel_scroll_sync_is_continuous_in_both_directions(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let content = (0..160)
        .map(|section| {
            format!("## Section {section}\n\nParagraph {section} with split scrolling content.\n\n")
        })
        .collect::<String>();
    write_note(&vault, "Long.md", &content);
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            ..Default::default()
        },
    )
    .unwrap();

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::bind_keys(cx);
    });
    let (app, cx) = cx.add_window_view(|window, cx| NotasApp::with_paths(paths, window, cx));
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.sidebar_visible = false;
            assert!(app.open_note("Long.md", None, window, cx));
            app.set_mode(ViewMode::Split, window, cx);
            app.scroll_sync.suppress_until = None;
        });
        window.draw(cx).clear(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    app.update(cx, |app, cx| app.sync_scroll_step(cx));

    let source_position = cx.update(|window, _| {
        let bounds = window.bounds();
        point(
            bounds.left() + bounds.size.width * 0.25,
            bounds.top() + bounds.size.height * 0.5,
        )
    });
    let source_before = app.read_with(cx, |app, cx| {
        app.current
            .as_ref()
            .unwrap()
            .editor
            .read(cx)
            .visible_row_range()
            .unwrap()
            .start
    });
    cx.simulate_event(ScrollEvent {
        position: source_position,
        delta: ScrollDelta::Pixels(point(px(0.), px(-2400.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let source_after = app.read_with(cx, |app, cx| {
        app.current
            .as_ref()
            .unwrap()
            .editor
            .read(cx)
            .visible_row_range()
            .unwrap()
            .start
    });
    assert!(
        source_after > source_before,
        "the source pane must scroll first"
    );

    let preview_before = app.read_with(cx, |app, cx| {
        let offset = app
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(cx)
            .list_state()
            .logical_scroll_top();
        (offset.item_ix, offset.offset_in_item)
    });
    app.update(cx, |app, cx| app.sync_scroll_step(cx));
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
    let preview_after = app.read_with(cx, |app, cx| {
        let offset = app
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(cx)
            .list_state()
            .logical_scroll_top();
        (offset.item_ix, offset.offset_in_item)
    });

    assert_ne!(
        preview_after, preview_before,
        "scrolling the source must move the preview"
    );

    // A precise trackpad packet within one source row must not wait for the echo timeout.
    cx.simulate_event(ScrollEvent {
        position: source_position,
        delta: ScrollDelta::Pixels(point(px(0.), px(-8.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
    let preview_after_trackpad = app.read_with(cx, |app, cx| {
        let offset = app
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(cx)
            .list_state()
            .logical_scroll_top();
        (offset.item_ix, offset.offset_in_item)
    });
    assert_ne!(
        preview_after_trackpad, preview_after,
        "each precise source scroll must update the preview on the next tick"
    );

    let preview_position = cx.update(|window, _| {
        let bounds = window.bounds();
        point(
            bounds.left() + bounds.size.width * 0.75,
            bounds.top() + bounds.size.height * 0.5,
        )
    });
    let source_before = app.read_with(cx, |app, cx| {
        app.current.as_ref().unwrap().editor.read(cx).scroll_y_f64()
    });
    cx.simulate_event(ScrollEvent {
        position: preview_position,
        delta: ScrollDelta::Pixels(point(px(0.), px(-2400.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    app.update(cx, |app, cx| app.sync_scroll_step(cx));
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
    let source_after = app.read_with(cx, |app, cx| {
        app.current.as_ref().unwrap().editor.read(cx).scroll_y_f64()
    });
    assert_ne!(
        source_after, source_before,
        "scrolling the preview must move the source"
    );

    cx.simulate_event(ScrollEvent {
        position: preview_position,
        delta: ScrollDelta::Pixels(point(px(0.), px(-8.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
    let source_after_trackpad = app.read_with(cx, |app, cx| {
        app.current.as_ref().unwrap().editor.read(cx).scroll_y_f64()
    });
    assert_ne!(
        source_after_trackpad, source_after,
        "each precise preview scroll must update the source on the next tick"
    );
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

#[cfg(not(windows))]
fn rss_megabytes() -> f64 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|kilobytes| kilobytes.parse::<f64>().ok())
        .map(|kilobytes| kilobytes / 1024.0)
        .unwrap_or(0.0)
}

#[cfg(windows)]
fn rss_megabytes() -> f64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap_or_default(),
        ..Default::default()
    };
    // SAFETY: `counters` is a valid output buffer whose `cb` holds its own size.
    let retrieved =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if retrieved == 0 {
        return 0.0;
    }
    counters.WorkingSetSize as f64 / (1024.0 * 1024.0)
}

/// Settle the preview and return the slowest frame produced while doing so.
fn settle_preview_for_benchmark(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    app: &Entity<NotasApp>,
) -> f64 {
    let mut peak_frame_ms = 0.0_f64;
    cx.run_until_parked();
    for _ in 0..200 {
        let parsing = cx.read(|app_cx| {
            app.read(app_cx)
                .current
                .as_ref()
                .unwrap()
                .preview
                .read(app_cx)
                .is_parsing()
        });
        if !parsing {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(10));
        cx.run_until_parked();
        let elapsed = cx
            .update_window(handle, |_, window, cx| {
                let start = Instant::now();
                window.render_frame(cx);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .unwrap();
        peak_frame_ms = peak_frame_ms.max(elapsed);
    }
    assert!(!cx.read(|app_cx| {
        app.read(app_cx)
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(app_cx)
            .is_parsing()
    }));
    let elapsed = cx
        .update_window(handle, |_, window, cx| {
            let start = Instant::now();
            window.render_frame(cx);
            start.elapsed().as_secs_f64() * 1000.0
        })
        .unwrap();
    peak_frame_ms.max(elapsed)
}

fn measure_scroll_frames(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    sync_app: Option<&Entity<NotasApp>>,
) -> Vec<f64> {
    let mut frames = Vec::with_capacity(24);
    for iteration in 0..24 {
        let delta_y = if iteration % 2 == 0 { -240. } else { 240. };
        let elapsed = cx
            .update_window(handle, |_, window, cx| {
                let start = Instant::now();
                window.dispatch_event(
                    ScrollEvent {
                        position,
                        delta: ScrollDelta::Pixels(point(px(0.), px(delta_y))),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                if let Some(app) = sync_app {
                    app.update(cx, |app, cx| app.sync_scroll_step(cx));
                }
                window.render_frame(cx);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .unwrap();
        frames.push(elapsed);
    }
    frames.sort_by(|a, b| a.partial_cmp(b).unwrap());
    frames
}

#[gpui_kit::test]
#[ignore = "performance benchmark; run with --release --ignored --nocapture"]
async fn bench_large_code_block_preview(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let content = format!(
        "```rust\n{}```\n",
        include_str!("../../notas-core/src/sync/client.rs")
    );
    write_note(&vault, "Code.md", &content);
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Code.md", None, window, cx));
            app.set_mode(ViewMode::Preview, window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle_preview_for_benchmark(cx, handle, &app);

    let position = cx
        .update_window(handle, |_, window, _| window.bounds().center())
        .unwrap();
    let scroll_frames = measure_scroll_frames(cx, handle, position, None);

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.set_mode(ViewMode::Split, window, cx);
            let editor = app.current.as_ref().unwrap().editor.clone();
            editor.update(cx, |state, cx| {
                state.set_selected_range(1000..1000, cx);
                state.focus(window, cx);
            });
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle_preview_for_benchmark(cx, handle, &app);

    let mut split_input = Vec::new();
    let mut preview_update = Vec::new();
    let mut edit_peak_frames = Vec::new();
    for _ in 0..12 {
        let input = cx
            .update_window(handle, |_, window, cx| {
                let start = Instant::now();
                window.input("x", cx);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .unwrap();
        split_input.push(input);
        let preview = cx
            .update_window(handle, |_, window, cx| {
                let revision = app.read(cx).current.as_ref().unwrap().preview_revision;
                let start = Instant::now();
                app.update(cx, |app, cx| app.apply_preview_update(revision, cx));
                window.render_frame(cx);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .unwrap();
        preview_update.push(preview);

        let peak = settle_preview_for_benchmark(cx, handle, &app);
        edit_peak_frames.push(peak);
    }
    split_input.sort_by(|a, b| a.partial_cmp(b).unwrap());
    preview_update.sort_by(|a, b| a.partial_cmp(b).unwrap());
    edit_peak_frames.sort_by(|a, b| a.partial_cmp(b).unwrap());

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| app.set_mode(ViewMode::Source, window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    let mut source_input = Vec::new();
    for _ in 0..12 {
        let input = cx
            .update_window(handle, |_, window, cx| {
                let start = Instant::now();
                window.input("x", cx);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .unwrap();
        source_input.push(input);
    }
    source_input.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let source_scroll_frames = measure_scroll_frames(cx, handle, position, None);

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| app.set_mode(ViewMode::Split, window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    let split_preview_position = cx.read(|app_cx| {
        app.read(app_cx)
            .current
            .as_ref()
            .unwrap()
            .preview
            .read(app_cx)
            .list_state()
            .viewport_bounds()
            .center()
    });
    let split_source_scroll_frames = measure_scroll_frames(cx, handle, position, Some(&app));
    let split_preview_scroll_frames =
        measure_scroll_frames(cx, handle, split_preview_position, Some(&app));

    println!("bench_code source_bytes={}", content.len());
    println!(
        "bench_code preview_scroll_p95_ms={:.2}",
        percentile(&scroll_frames, 0.95)
    );
    println!(
        "bench_code source_scroll_p95_ms={:.2}",
        percentile(&source_scroll_frames, 0.95)
    );
    println!(
        "bench_code split_source_scroll_p95_ms={:.2}",
        percentile(&split_source_scroll_frames, 0.95)
    );
    println!(
        "bench_code split_preview_scroll_p95_ms={:.2}",
        percentile(&split_preview_scroll_frames, 0.95)
    );
    println!(
        "bench_code split_input_p95_ms={:.2}",
        percentile(&split_input, 0.95)
    );
    println!(
        "bench_code preview_update_p95_ms={:.2}",
        percentile(&preview_update, 0.95)
    );
    println!(
        "bench_code edit_peak_frame_p95_ms={:.2}",
        percentile(&edit_peak_frames, 0.95)
    );
    println!(
        "bench_code source_input_p95_ms={:.2}",
        percentile(&source_input, 0.95)
    );
}

#[gpui_kit::test]
#[ignore = "performance benchmark; run with --release --ignored --nocapture"]
async fn bench_app_budgets(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(vault.join("Notes")).unwrap();

    // 10,000 notes across nested folders.
    for folder in 0..200 {
        let dir = vault.join("Notes").join(format!("folder-{folder:03}"));
        fs::create_dir_all(&dir).unwrap();
        for note in 0..50 {
            let id = folder * 50 + note;
            let content = format!(
                "# Note {id}\n\nUnique search token n{id} in folder {folder}.\n\n\
                 Local-first notes with common words alpha beta gamma delta.\n"
            );
            fs::write(dir.join(format!("note-{note:02}.md")), content).unwrap();
        }
    }

    // One 1 MB Markdown document with a realistic long-form mix of headings, prose,
    // lists, tasks, occasional tables, and a code block every 50 sections.
    let mut big = String::with_capacity(1_100_000);
    let mut section = 0usize;
    while big.len() < 1_048_576 {
        section += 1;
        big.push_str(&format!(
            "## Section {section}\n\nParagraph {section} with **bold** text, *emphasis*, and a [link](https://example.com). \
             Local-first notes keep Markdown files on disk while sync runs quietly in the background. \
             The quick brown fox jumps over the lazy dog while a second sentence adds enough prose to wrap across a line.\n\n\
             - item one for section {section}\n- item two for section {section}\n- [ ] task {section}\n\n"
        ));
        if section.is_multiple_of(50) {
            big.push_str(&format!(
                "```rust\nfn section_{section}() -> usize {{ {section} }}\n```\n\n"
            ));
        }
        if section.is_multiple_of(100) {
            big.push_str(
                "| Mode | Shortcut | Purpose |\n| --- | --- | --- |\n| Source | Ctrl+1 | Edit |\n| Split | Ctrl+2 | Sync |\n| Preview | Ctrl+3 | Read |\n\n",
            );
        }
    }
    big.truncate(1_048_576);
    fs::write(vault.join("Big.md"), &big).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let cold_start = Instant::now();
    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    flush(cx);
    let cold_start_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    app_read(cx, &app, |state| {
        assert_eq!(state.notes.len(), 10_001);
    });

    let open_dispatch_start = Instant::now();
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Big.md", None, window, cx));
        });
    })
    .unwrap();
    let open_1mb_dispatch_ms = open_dispatch_start.elapsed().as_secs_f64() * 1000.0;
    let open_render_start = Instant::now();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    let open_1mb_render_ms = open_render_start.elapsed().as_secs_f64() * 1000.0;
    let open_settle_start = Instant::now();
    flush(cx);
    let open_1mb_settle_ms = open_settle_start.elapsed().as_secs_f64() * 1000.0;
    let open_1mb_ms = open_dispatch_start.elapsed().as_secs_f64() * 1000.0;

    // Keystroke to rendered frame.
    let mut keystrokes = Vec::new();
    for _ in 0..30 {
        let mut elapsed = 0.0;
        cx.update_window(handle, |_, window, cx| {
            let start = Instant::now();
            window.input("x", cx);
            elapsed = start.elapsed().as_secs_f64() * 1000.0;
        })
        .unwrap();
        keystrokes.push(elapsed);
    }
    keystrokes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let keystroke_p95_ms = percentile(&keystrokes, 0.95);

    // UI-thread preview refresh cost: copy the source, submit it to the preview state, and
    // render the frame. Large Markdown parses run on the background executor after this.
    let mut preview_dispatch = Vec::new();
    for _ in 0..12 {
        let mut elapsed = 0.0;
        cx.update_window(handle, |_, window, cx| {
            window.input("y", cx);
            let revision = app.read(cx).current.as_ref().unwrap().preview_revision;
            let start = Instant::now();
            app.update(cx, |app, cx| app.apply_preview_update(revision, cx));
            window.render_frame(cx);
            elapsed = start.elapsed().as_secs_f64() * 1000.0;
        })
        .unwrap();
        preview_dispatch.push(elapsed);
    }
    preview_dispatch.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let preview_dispatch_p95_ms = percentile(&preview_dispatch, 0.95);

    // Background parse completion of the 1 MB preview (informational, off the UI thread).
    let parse_start = Instant::now();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    for _ in 0..200 {
        let parsing = cx.read(|app_cx| {
            app.read(app_cx)
                .current
                .as_ref()
                .unwrap()
                .preview
                .read(app_cx)
                .is_parsing()
        });
        if !parsing {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(10));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
    }
    let preview_parse_ms = parse_start.elapsed().as_secs_f64() * 1000.0;

    // Index sync + first full-text search for the 10k-note vault.
    let mut index = Index::open_in_memory().unwrap();
    let index_start = Instant::now();
    index.sync_with_vault(&vault, false).unwrap();
    let index_sync_ms = index_start.elapsed().as_secs_f64() * 1000.0;
    let search_start = Instant::now();
    let hits = index.search("n9999", 50).unwrap();
    let search_ms = search_start.elapsed().as_secs_f64() * 1000.0;
    assert!(!hits.is_empty());

    // Incremental fuzzy title search over the 10k-note in-memory list, as typed into the palette.
    let title_query = "folder-199 note-49";
    let mut title_search = Vec::new();
    for length in 1..=title_query.len() {
        let query = &title_query[..length];
        let start = Instant::now();
        cx.read(|app_cx| {
            let state = app.read(app_cx);
            let hits =
                crate::search::fuzzy_title_hits(&state.notes, &state.non_utf8_notes, query, 50);
            assert!(!hits.is_empty());
        });
        title_search.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let common_start = Instant::now();
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        let hits = crate::search::fuzzy_title_hits(&state.notes, &state.non_utf8_notes, "note", 50);
        assert_eq!(hits.len(), 50);
    });
    let title_search_common_ms = common_start.elapsed().as_secs_f64() * 1000.0;
    title_search.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let title_search_p95_ms = percentile(&title_search, 0.95);

    println!("bench_app cold_start_ms={cold_start_ms:.1}");
    println!("bench_app open_1mb_ms={open_1mb_ms:.1}");
    println!("bench_app open_1mb_dispatch_ms={open_1mb_dispatch_ms:.1}");
    println!("bench_app open_1mb_render_ms={open_1mb_render_ms:.1}");
    println!("bench_app open_1mb_settle_ms={open_1mb_settle_ms:.1}");
    println!("bench_app keystroke_p95_ms={keystroke_p95_ms:.2}");
    println!("bench_app preview_dispatch_p95_ms={preview_dispatch_p95_ms:.2}");
    println!("bench_app preview_parse_ms={preview_parse_ms:.1}");
    println!("bench_app index_sync_ms={index_sync_ms:.1}");
    println!("bench_app search_ms={search_ms:.2}");
    println!("bench_app title_search_p95_ms={title_search_p95_ms:.2}");
    println!("bench_app title_search_common_ms={title_search_common_ms:.2}");
    println!("bench_app rss_mb={:.1}", rss_megabytes());

    // Keep the vault path referenced so the tempdir outlives the app.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    let _ = vault;
}

#[gpui_kit::test]
async fn rename_note_updates_disk_and_selection(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Old.md", "# Old\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        app.update(cx, |app, cx| {
            app.open_note("Old.md", None, window, cx);
        });
        window.render_frame(cx);
        window.click("note-title", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| assert!(state.rename.is_some()));

    cx.update_window(handle, |_, window, cx| {
        window.input("New Name", cx);
    })
    .unwrap();
    flush(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        let rename = state.rename.as_ref().unwrap();
        assert_eq!(rename.input.read(app_cx).value(), "New Name");
    });

    cx.update_window(handle, |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);

    app_read(cx, &app, |state| {
        assert!(state.rename.is_none());
        assert_eq!(
            state.current.as_ref().map(|note| note.rel_path.as_str()),
            Some("New Name.md")
        );
    });
    assert!(!vault.join("Old.md").exists());
    assert_eq!(
        fs::read_to_string(vault.join("New Name.md")).unwrap(),
        "# Old\n"
    );
}

#[gpui_kit::test]
async fn new_folder_creates_and_selects_empty_directory(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-new-folder", cx);
    })
    .unwrap();
    flush(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("new-folder-input", cx);
        window.input("Projects", cx);
        window.press("enter", cx);
    })
    .unwrap();
    flush(cx);

    assert!(vault.join("Projects").is_dir());
    app_read(cx, &app, |state| {
        assert_eq!(state.selected_folder.as_deref(), Some("Projects"));
        assert_eq!(state.dirs, vec!["Projects"]);
        assert!(
            state
                .tree_items
                .iter()
                .any(|item| item.id.as_ref() == "Projects" && item.is_folder())
        );
    });
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| app.refresh_vault_snapshot(cx));
        window.render_frame(cx);
        assert!(window.try_find("new-folder-input").is_none());
        let selected = app
            .read(cx)
            .tree_state
            .read(cx)
            .selected_item()
            .map(|item| item.id.to_string());
        assert_eq!(selected.as_deref(), Some("Projects"));
        assert_eq!(window.find_by_label("Projects").selected(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn new_folder_rejects_invalid_names_and_escape_cancels(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-new-folder", cx);
    })
    .unwrap();
    flush(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("new-folder-create", cx);
        assert!(window.try_find("new-folder-input").is_some());
        window.click("new-folder-input", cx);
        window.input("../escape", cx);
        window.click("new-folder-create", cx);
    })
    .unwrap();
    flush(cx);
    assert!(!temp.path().join("escape").exists());
    app_read(cx, &app, |state| assert!(state.dirs.is_empty()));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("new-folder-input", cx);
        window.press("secondary-a", cx);
        window.input("Discarded", cx);
        window.press("escape", cx);
    })
    .unwrap();
    flush(cx);
    assert!(!vault.join("Discarded").exists());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("new-folder-input").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn sync_reports_distinguish_manual_and_automatic_notifications(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Conflict.md", "# Conflict\n");
    write_note(&vault, "Preserved.md", "# Preserved\n");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    cx.update_window(handle, |_, window, cx| {
        window.clear_notifications(cx);
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::Succeeded {
                    report: SyncReport {
                        uploaded: 1,
                        uploaded_paths: vec!["Ordinary.md".into()],
                        active_entries: 3,
                        ..Default::default()
                    },
                    synced_at: 100,
                    manual: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("sync-report-view").is_none());

        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::Succeeded {
                    report: SyncReport {
                        conflicts: 1,
                        conflict_paths: vec!["Conflict.md".into()],
                        deletions_kept: 1,
                        deletions_kept_paths: vec!["Preserved.md".into()],
                        active_entries: 2,
                        ..Default::default()
                    },
                    synced_at: 101,
                    manual: true,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("sync-report-view").is_some());
        window.click("sync-report-view", cx);
        assert_eq!(
            window.find("sync-report-toggle-conflicts").label(),
            Some("Conflict copies (1)")
        );
        window.click("sync-report-toggle-conflicts", cx);
        window.click("sync-report-open-conflicts-Conflict.md", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert_eq!(
            state.current.as_ref().map(|note| note.rel_path.as_str()),
            Some("Conflict.md")
        );
        assert!(state.report_dialog_id.is_none());
    });

    cx.update_window(handle, |_, window, cx| {
        window.clear_notifications(cx);
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::Succeeded {
                    report: SyncReport {
                        deletions_kept: 1,
                        deletions_kept_paths: vec!["Preserved.md".into()],
                        active_entries: 2,
                        ..Default::default()
                    },
                    synced_at: 102,
                    manual: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("sync-report-view").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn deletion_dialog_cancels_reopens_and_submits_exact_plans(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    let plan = mixed_deletion_plan();
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::ConfirmationRequired { plan: plan.clone() },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("sync-deletions-apply").is_some());
        window.click("sync-deletions-cancel", cx);
    })
    .unwrap();
    settle_dialog(cx);
    app_read(cx, &app, |state| {
        assert_eq!(state.pending_plan.as_ref(), Some(&plan));
        assert_eq!(state.sync_status, SyncStatus::ConfirmationRequired);
    });
    assert!(drain_sync_commands(cx, &app).is_empty());

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sync-deletions-apply").is_none());
        window.click("status-sync", cx);
        assert!(window.try_find("sync-deletions-preserve").is_some());
        window.click("sync-deletions-preserve", cx);
        window.press("escape", cx);
        assert!(window.try_find("sync-deletions-apply").is_some());
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::ResolveDeletion {
            plan: sent,
            resolution,
        } => {
            assert_eq!(sent, &plan);
            assert_eq!(*resolution, DeletionResolution::Preserve);
        }
        _ => panic!("expected a preserve resolution command"),
    }
    app_read(cx, &app, |state| assert!(state.deletion_submitting));

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::Failed {
                    message: "temporary failure".into(),
                    retry_in_secs: 5,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("sync-deletions-apply", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::ResolveDeletion {
            plan: sent,
            resolution,
        } => {
            assert_eq!(sent, &plan);
            assert_eq!(*resolution, DeletionResolution::Apply);
        }
        _ => panic!("expected an apply resolution command"),
    }

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::Succeeded {
                    report: SyncReport::default(),
                    synced_at: 103,
                    manual: true,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle_dialog(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sync-deletions-apply").is_none());
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert!(state.pending_plan.is_none());
        assert!(state.last_sync_report.is_some());
        assert!(!state.deletion_submitting);
    });
}

#[gpui_kit::test]
async fn stale_deletion_dialog_cannot_submit_and_invalidation_closes(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    let plan = mixed_deletion_plan();
    let mut changed = plan.clone();
    changed.fingerprint = "plan-b".into();
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::ConfirmationRequired { plan: plan.clone() },
                window,
                cx,
            );
            app.pending_plan = Some(changed.clone());
        });
        window.render_frame(cx);
        window.click("sync-deletions-apply", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    assert!(matches!(&commands[0], SyncCommand::SyncNow));
    app_read(cx, &app, |state| assert!(state.pending_plan.is_none()));

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::ConfirmationRequired { plan: plan.clone() },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("sync-deletions-apply").is_some());
        app.update(cx, |app, cx| {
            app.handle_sync_event(SyncEvent::PlanInvalidated, window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle_dialog(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sync-deletions-apply").is_none());
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert!(state.pending_plan.is_none());
        assert_eq!(state.sync_status, SyncStatus::Syncing);
    });
}

#[gpui_kit::test]
async fn restore_adopts_context_when_startup_vault_is_missing(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("missing-vault");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    app_read(cx, &app, |state| {
        assert!(state.vault.is_none());
        assert!(state.onboarding_error.is_some());
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("onboarding-s3", cx);
        window.render_frame(cx);
        window.click("settings-restore", cx);
        window.click("settings-restore", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    let context = match &commands[0] {
        SyncCommand::RestoreVault(context) => context.clone(),
        _ => panic!("expected one restore command"),
    };
    assert_eq!(context.vault_root.as_ref(), Some(&vault));
    assert_eq!(
        context.state_path,
        Some(paths.vault_sync_state_path(&vault))
    );
    app_read(cx, &app, |state| assert!(state.restore_in_flight));

    fs::create_dir_all(&vault).unwrap();
    write_note(&vault, "Restored.md", "# Restored\n");
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::RestoreSucceeded {
                    context: Box::new(context.clone()),
                    report: SyncReport {
                        downloaded: 1,
                        downloaded_paths: vec!["Restored.md".into()],
                        active_entries: 1,
                        ..Default::default()
                    },
                    synced_at: 123,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle_dialog(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-save").is_none());
        assert!(window.try_find("sync-report-close").is_some());
    })
    .unwrap();

    let canonical = dunce::canonicalize(&vault).unwrap();
    app_read(cx, &app, |state| {
        assert_eq!(
            state.vault.as_ref().map(|vault| &vault.root),
            Some(&canonical)
        );
        assert_eq!(state.config.vault.as_ref(), Some(&canonical));
        assert!(state.settings_form.is_none());
        assert!(!state.restore_in_flight);
        assert_eq!(
            state
                .last_sync_report
                .as_ref()
                .map(|report| report.downloaded),
            Some(1)
        );
        assert!(matches!(
            &state.sync_status,
            SyncStatus::Idle {
                last_synced_at: Some(123)
            }
        ));
    });
    let saved = config::load_config(&paths).unwrap();
    assert_eq!(saved.vault, Some(canonical.clone()));
    assert_eq!(saved.s3.bucket, "notes-bucket");
    let commands = drain_sync_commands(cx, &app);
    // Ongoing sync is keyed by the restored vault's canonical root, not by the missing
    // directory path the restore started from.
    let state_path = paths.vault_sync_state_path(&canonical);
    assert!(commands.iter().any(|command| {
        matches!(command, SyncCommand::Configure(configured) if configured.vault_root.as_ref() == saved.vault.as_ref()
            && configured.state_path.as_ref() == Some(&state_path))
    }));
}

#[gpui_kit::test]
async fn restore_failure_preserves_form_input_and_config(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("missing-vault");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("onboarding-s3", cx);
        let form = app.read(cx).settings_form.clone().unwrap();
        form.update(cx, |form, cx| {
            form.bucket.update(cx, |state, cx| {
                state.set_value("edited-bucket", window, cx);
            });
        });
        window.render_frame(cx);
        window.click("settings-restore", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::RestoreVault(context) => {
            assert_eq!(
                context.s3.as_ref().map(|s3| s3.bucket.as_str()),
                Some("edited-bucket")
            );
        }
        _ => panic!("expected a restore command"),
    }

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.handle_sync_event(
                SyncEvent::RestoreFailed {
                    message: "remote is unavailable".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-save").is_some());
        assert!(window.try_find("settings-restore").is_some());
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert!(state.vault.is_none());
        assert!(!state.restore_in_flight);
        assert_eq!(state.config.s3.bucket, "notes-bucket");
    });
    cx.read(|cx| {
        let form = app
            .read(cx)
            .settings_form
            .as_ref()
            .expect("settings input remains available")
            .clone();
        assert_eq!(form.read(cx).values(cx).s3.bucket, "edited-bucket");
    });
}

#[gpui_kit::test]
async fn encryption_unlock_lock_clears_secrets_and_retries_errors(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Locked),
        },
    );

    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        window.click("encryption-show-unlock", cx);
        window.click("encryption-unlock-password", cx);
        window.input("correct horse", cx);
        window.click("encryption-unlock", cx);
        window.click("encryption-unlock", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    assert_eq!(request.generation, 1);
    let operation_id = request.operation_id;
    match &request.command {
        SecurityCommand::Unlock { password } => {
            assert_eq!(
                password.as_ref().map(|password| password.as_str()),
                Some("correct horse")
            );
        }
        _ => panic!("expected unlock"),
    }
    assert!(cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .secret_inputs_cleared(cx)
    }));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationFailed {
            generation: 1,
            operation_id,
            operation: SecurityOperation::Unlock,
            message: "wrong password".into(),
            committed: false,
            save_only: false,
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.click("encryption-unlock-password", cx);
        window.input("correct horse", cx);
        window.click("encryption-unlock", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let retry_id = only_security_request(&commands).operation_id;
    assert_ne!(retry_id, operation_id);

    let unlocked = security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationSucceeded {
            generation: 1,
            operation_id: retry_id,
            operation: SecurityOperation::Unlock,
            snapshot: unlocked.clone(),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        assert!(window.try_find("encryption-lock").is_some());
        window.click("encryption-lock", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    let lock_id = request.operation_id;
    assert!(matches!(request.command, SecurityCommand::Lock));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationSucceeded {
            generation: 1,
            operation_id: lock_id,
            operation: SecurityOperation::Lock,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Locked),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.click("encryption-show-unlock", cx);
        window.click("encryption-unlock-password", cx);
        window.input("discard on close", cx);
        window.click("settings-cancel", cx);
    })
    .unwrap();
    assert!(cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .secret_inputs_cleared(cx)
    }));
}

#[gpui_kit::test]
async fn encryption_migration_requires_saved_confirmation_and_caches_qr(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Legacy, VaultLockState::NotApplicable),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        window.click("encryption-enabled", cx);
        window.click("encryption-target-prefix", cx);
        window.press("secondary-a", cx);
        window.input("secure-v2", cx);
        window.click("encryption-migration-password", cx);
        window.input("migration password", cx);
        window.click("encryption-start-migration", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    let operation_id = request.operation_id;
    match &request.command {
        SecurityCommand::PrepareMigration {
            context,
            target_prefix,
            password,
        } => {
            assert_eq!(context.vault_root.as_ref(), Some(&opened_root(&vault)));
            assert_eq!(target_prefix, "secure-v2");
            assert_eq!(
                password.as_ref().map(|password| password.as_str()),
                Some("migration password")
            );
        }
        _ => panic!("expected migration preparation"),
    }
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::MigrationPrepared {
            generation: 1,
            operation_id,
            target_prefix: "secure-v2".into(),
            recovery_phrase: test_recovery_phrase(),
        },
    );
    let first_qr = cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .recovery_material
            .as_ref()
            .expect("recovery material")
            .qr
            .clone()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("encryption-confirm-migration", cx);
        window.click("encryption-migration-saved", cx);
        window.click("encryption-confirm-migration", cx);
    })
    .unwrap();
    let second_qr = cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .recovery_material
            .as_ref()
            .expect("recovery material remains until commit")
            .qr
            .clone()
    });
    assert!(Arc::ptr_eq(&first_qr, &second_qr));
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    assert_eq!(request.operation_id, operation_id);
    assert!(matches!(
        request.command,
        SecurityCommand::ConfirmMigration {
            recovery_saved: true
        }
    ));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationFailed {
            generation: 1,
            operation_id,
            operation: SecurityOperation::ConfirmMigration,
            message: "committed state needs another local save".into(),
            committed: true,
            save_only: true,
        },
    );
    cx.update_window(handle, |_, _, cx| {
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::MigrationCredentialRetry
        );
    })
    .unwrap();
    reopen_encryption(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::MigrationCredentialRetry
        );
        window.click("encryption-retry-migration-credentials", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    assert_eq!(request.operation_id, operation_id);
    assert!(matches!(
        request.command,
        SecurityCommand::ConfirmMigration {
            recovery_saved: true
        }
    ));
    fs::remove_dir_all(&paths.config_dir).unwrap();
    fs::write(&paths.config_dir, "config path is deliberately blocked").unwrap();
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::MigrationCommitted {
            generation: 1,
            operation_id,
            context: Box::new(SyncContext {
                s3: Some(S3Config {
                    prefix: "secure-v2".into(),
                    ..test_s3()
                }),
                vault_root: Some(vault.clone()),
                state_path: Some(paths.vault_sync_state_path(&vault)),
                keystore_path: Some(paths.vault_keystore_path(&vault)),
                device_id: app_read(cx, &app, |state| state.device_id.clone()),
                plaintext_backup_acknowledged: false,
            }),
            report: Box::new(SyncReport::default()),
            synced_at: 100,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    app_read(cx, &app, |state| {
        assert_eq!(state.config.s3.prefix, "notas");
        assert_eq!(
            state
                .migration_config_pending
                .as_ref()
                .and_then(|context| context.s3.as_ref())
                .map(|s3| s3.prefix.as_str()),
            Some("secure-v2")
        );
        assert!(state.config.s3.encryption_required);
        assert!(
            state
                .migration_config_pending
                .as_ref()
                .and_then(|context| context.s3.as_ref())
                .unwrap()
                .encryption_required
        );
    });
    assert!(cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .recovery_material
            .is_none()
    }));
    let other_vault = temp.path().join("other-vault");
    fs::create_dir_all(&other_vault).unwrap();
    cx.update_window(handle, |_, window, cx| {
        let result = app.update(cx, |app, cx| {
            app.open_vault(other_vault.clone(), window, cx)
        });
        assert!(result.is_err());
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert_eq!(state.config.s3.prefix, "notas");
        assert!(state.migration_config_pending.is_some());
        assert_eq!(
            state.vault.as_ref().map(|vault| &vault.root),
            Some(&opened_root(&vault))
        );
    });
    fs::remove_file(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.config_dir).unwrap();
    cx.update_window(handle, |_, window, cx| {
        assert!(
            window
                .try_find("encryption-retry-migration-settings")
                .is_some()
        );
        window.click("encryption-retry-migration-settings", cx);
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert_eq!(state.config.s3.prefix, "secure-v2");
        assert!(state.config.s3.encryption_required);
        assert!(state.migration_config_pending.is_none());
    });
    assert!(config::load_config(&paths).unwrap().s3.encryption_required);
    let commands = drain_sync_commands(cx, &app);
    assert_eq!(commands.len(), 1);
    match &commands[0] {
        SyncCommand::Configure(context) => {
            assert_eq!(context.s3.as_ref().unwrap().prefix, "secure-v2");
            assert!(context.s3.as_ref().unwrap().encryption_required);
        }
        _ => panic!("settings retry must only reconfigure sync, not repeat migration"),
    }
}

#[gpui_kit::test]
async fn encryption_switch_sets_up_cancels_and_stays_on_once_encrypted(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Legacy, VaultLockState::NotApplicable),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        assert_eq!(window.find("encryption-enabled").checked(), Some(false));
        assert!(window.try_find("encryption-refresh").is_some());
        // Turning the switch on only opens the setup; turning it off again leaves no trace.
        window.click("encryption-enabled", cx);
        window.render_frame(cx);
        assert_eq!(window.find("encryption-enabled").checked(), Some(true));
        assert!(window.try_find("encryption-start-migration").is_some());
        window.click("encryption-enabled", cx);
        window.render_frame(cx);
        assert_eq!(window.find("encryption-enabled").checked(), Some(false));
        assert!(window.try_find("encryption-start-migration").is_none());
    })
    .unwrap();
    assert!(drain_sync_commands(cx, &app).is_empty());

    cx.update_window(handle, |_, window, cx| {
        window.click("encryption-enabled", cx);
        window.render_frame(cx);
        window.click("encryption-start-migration", cx);
    })
    .unwrap();
    let operation_id = only_security_request(&drain_sync_commands(cx, &app)).operation_id;
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::MigrationPrepared {
            generation: 1,
            operation_id,
            target_prefix: "notas-encrypted".into(),
            recovery_phrase: test_recovery_phrase(),
        },
    );
    // Saving would drop the prepared migration, so it waits for a decision.
    cx.update_window(handle, |_, window, cx| {
        window.click("settings-save", cx);
        window.render_frame(cx);
        assert!(window.try_find("encryption-enabled").is_some());
        window.click("encryption-enabled", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    assert_eq!(request.operation_id, operation_id);
    assert!(matches!(request.command, SecurityCommand::CancelMigration));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationSucceeded {
            generation: 1,
            operation_id,
            operation: SecurityOperation::CancelMigration,
            snapshot: security_snapshot(SecurityProtocol::Legacy, VaultLockState::NotApplicable),
        },
    );

    cx.update_window(handle, |_, window, cx| {
        assert_eq!(window.find("encryption-enabled").checked(), Some(false));
        window.click("encryption-enabled", cx);
        window.render_frame(cx);
        window.click("encryption-start-migration", cx);
    })
    .unwrap();
    let operation_id = only_security_request(&drain_sync_commands(cx, &app)).operation_id;
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::MigrationCommitted {
            generation: 1,
            operation_id,
            context: Box::new(SyncContext {
                s3: Some(S3Config {
                    prefix: "notas-encrypted".into(),
                    ..test_s3()
                }),
                vault_root: Some(opened_root(&vault)),
                state_path: Some(paths.vault_sync_state_path(&vault)),
                keystore_path: Some(paths.vault_keystore_path(&vault)),
                device_id: app_read(cx, &app, |state| state.device_id.clone()),
                plaintext_backup_acknowledged: false,
            }),
            report: Box::new(SyncReport::default()),
            synced_at: 100,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    drain_sync_commands(cx, &app);
    cx.update_window(handle, |_, window, cx| {
        assert_eq!(window.find("encryption-enabled").checked(), Some(true));
        window.click("encryption-enabled", cx);
        window.render_frame(cx);
        assert_eq!(window.find("encryption-enabled").checked(), Some(true));
        // The open form follows the migrated prefix, so saving it cannot restore the old one.
        window.click("settings-save", cx);
    })
    .unwrap();
    flush(cx);
    let saved = config::load_config(&paths).unwrap();
    assert_eq!(saved.s3.prefix, "notas-encrypted");
    assert!(saved.s3.encryption_required);
    // Nothing changed since the migration, so saving must not lock the vault again.
    assert!(drain_sync_commands(cx, &app).is_empty());
}

#[gpui_kit::test]
async fn encryption_existing_device_pairing_needs_sas_confirmation(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    let snapshot = security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: snapshot.clone(),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        window.click("encryption-show-existing-pairing", cx);
        window.click("encryption-existing-pairing-code", cx);
        window.input("pair-0123456789abcdef0123456789abcdef", cx);
        window.click("encryption-load-pairing", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    let operation_id = request.operation_id;
    assert!(matches!(
        request.command,
        SecurityCommand::LoadPairingRequest { .. }
    ));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::PairingChallenge {
            generation: 1,
            operation_id,
            role: PairingRole::ExistingDevice,
            pairing_id: "pair-0123456789abcdef0123456789abcdef".into(),
            new_device_alias: "device-new".into(),
            presented_sas: Zeroizing::new("abandon ability able about above absent".into()),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.click("encryption-sas-input", cx);
        window.input("abandon ability able about above absent", cx);
        window.click("encryption-approve-pairing", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    match &request.command {
        SecurityCommand::ApprovePairing { presented_sas } => {
            assert_eq!(
                presented_sas.as_str(),
                "abandon ability able about above absent"
            );
        }
        _ => panic!("expected pairing approval"),
    }
    assert!(cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .secret_inputs_cleared(cx)
    }));
}

#[gpui_kit::test]
async fn encryption_new_device_pairing_adopts_context_after_sas(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Locked),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        window.click("encryption-show-new-pairing", cx);
        window.click("encryption-new-pairing-password", cx);
        window.input("new storage password", cx);
        window.click("encryption-begin-pairing", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    let operation_id = request.operation_id;
    assert!(matches!(
        request.command,
        SecurityCommand::BeginPairing { .. }
    ));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::PairingStarted {
            generation: 1,
            operation_id,
            pairing_id: "pair-0123456789abcdef0123456789abcdef".into(),
            expires_at: 700,
        },
    );
    reopen_encryption(cx, handle);
    cx.update_window(handle, |_, _, cx| {
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::PairNewDevice
        );
    })
    .unwrap();
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::PairingPending {
            generation: 1,
            operation_id,
        },
    );
    reopen_encryption(cx, handle);
    cx.update_window(handle, |_, _, cx| {
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::PairNewDevice
        );
    })
    .unwrap();
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::PairingChallenge {
            generation: 1,
            operation_id,
            role: PairingRole::NewDevice,
            pairing_id: "pair-0123456789abcdef0123456789abcdef".into(),
            new_device_alias: "device-new".into(),
            presented_sas: Zeroizing::new("abandon ability able about above absent".into()),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.click("encryption-sas-input", cx);
        window.input("abandon ability able about above absent", cx);
        window.scroll(
            "encryption-sas-input",
            ScrollDelta::Pixels(point(px(0.), px(-400.))),
            cx,
        );
        window.click("encryption-confirm-new-pairing", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    assert!(matches!(
        only_security_request(&commands).command,
        SecurityCommand::ConfirmNewPairing { .. }
    ));
    let context = SyncContext {
        s3: Some(test_s3()),
        vault_root: Some(vault.clone()),
        state_path: Some(paths.vault_sync_state_path(&app_read(cx, &app, |state| {
            state.vault.as_ref().unwrap().root.clone()
        }))),
        keystore_path: None,
        device_id: app_read(cx, &app, |state| state.device_id.clone()),
        plaintext_backup_acknowledged: false,
    };
    fs::remove_dir_all(&paths.config_dir).unwrap();
    fs::write(&paths.config_dir, "config path is deliberately blocked").unwrap();
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::ContextSucceeded {
            generation: 1,
            operation_id,
            operation: SecurityOperation::ConfirmNewPairing,
            context: Box::new(context),
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    let other_vault = temp.path().join("other-vault");
    fs::create_dir_all(&other_vault).unwrap();
    cx.update_window(handle, |_, window, cx| {
        let result = app.update(cx, |app, cx| {
            app.open_vault(other_vault.clone(), window, cx)
        });
        assert!(result.is_err());
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert_eq!(
            state.vault.as_ref().map(|vault| &vault.root),
            Some(&opened_root(&vault))
        );
        assert!(state.settings_dialog_id.is_some());
    });
    fs::remove_file(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.config_dir).unwrap();
    cx.simulate_window_resize(handle, size(px(1280.), px(1100.)));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("encryption-retry-context").is_some());
        window.click("encryption-retry-context", cx);
    })
    .unwrap();
    app_read(cx, &app, |state| {
        assert!(state.vault.is_some());
        assert!(state.settings_dialog_id.is_some());
        assert!(state.config.s3.encryption_required);
    });
    assert!(config::load_config(&paths).unwrap().s3.encryption_required);
}

#[gpui_kit::test]
async fn encryption_backup_acknowledgement_persists_without_remote_delete(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    let mut snapshot = security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked);
    snapshot.plaintext_backup_prefix = Some("legacy-prefix".into());
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: snapshot.clone(),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        assert!(window.try_find("encryption-acknowledge-backup").is_some());
        window.click("encryption-acknowledge-backup", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    let operation_id = request.operation_id;
    assert!(matches!(
        request.command,
        SecurityCommand::AcknowledgePlaintextBackup
    ));
    snapshot.plaintext_backup_acknowledged = true;
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationSucceeded {
            generation: 1,
            operation_id,
            operation: SecurityOperation::AcknowledgePlaintextBackup,
            snapshot,
        },
    );
    app_read(cx, &app, |state| {
        assert!(state.plaintext_backup_acknowledged)
    });
    assert!(load_ui_state(&paths.vault_ui_state_path(&vault)).plaintext_backup_acknowledged);
    assert!(drain_sync_commands(cx, &app).is_empty());
}

#[gpui_kit::test]
async fn encryption_reconfigure_invalidates_old_completions_and_syncs_acknowledgement(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault_a = temp.path().join("vault-a");
    let vault_b = temp.path().join("vault-b");
    fs::create_dir_all(&vault_a).unwrap();
    fs::create_dir_all(&vault_b).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault_a.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| app.open_vault(vault_b.clone(), window, cx))
            .unwrap();
        assert_eq!(app.read(cx).encryption_panel.read(cx).generation, 2);
    })
    .unwrap();

    let old_context = SyncContext {
        s3: Some(S3Config {
            prefix: "old-target".into(),
            ..test_s3()
        }),
        vault_root: Some(vault_a.clone()),
        state_path: Some(paths.vault_sync_state_path(&vault_a)),
        keystore_path: Some(paths.vault_keystore_path(&vault_a)),
        device_id: app_read(cx, &app, |state| state.device_id.clone()),
        plaintext_backup_acknowledged: false,
    };
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::MigrationCommitted {
            generation: 1,
            operation_id: 90,
            context: Box::new(old_context.clone()),
            report: Box::new(SyncReport::default()),
            synced_at: 100,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::ContextSucceeded {
            generation: 1,
            operation_id: 91,
            operation: SecurityOperation::ConfirmNewPairing,
            context: Box::new(old_context),
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    let mut old_ack = security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked);
    old_ack.plaintext_backup_acknowledged = true;
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationSucceeded {
            generation: 1,
            operation_id: 92,
            operation: SecurityOperation::AcknowledgePlaintextBackup,
            snapshot: old_ack,
        },
    );
    app_read(cx, &app, |state| {
        assert_eq!(state.config.vault.as_ref(), Some(&opened_root(&vault_b)));
        assert_eq!(state.config.s3.prefix, "notas");
        assert!(!state.plaintext_backup_acknowledged);
    });

    let mut current = security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked);
    current.plaintext_backup_prefix = Some("legacy".into());
    current.plaintext_backup_acknowledged = true;
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 2,
            snapshot: current,
        },
    );
    app_read(cx, &app, |state| {
        assert!(state.plaintext_backup_acknowledged)
    });
    assert!(load_ui_state(&paths.vault_ui_state_path(&vault_b)).plaintext_backup_acknowledged);

    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationFailed {
            generation: 2,
            operation_id: 90,
            operation: SecurityOperation::ConfirmMigration,
            message: "configuration is deferred until committed persistence finishes".into(),
            committed: true,
            save_only: true,
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::MigrationCredentialRetry
        );
        window.click("encryption-retry-migration-credentials", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = commands
        .iter()
        .find_map(|command| match command {
            SyncCommand::Security(request) => Some(request),
            _ => None,
        })
        .expect("deferred committed retry command");
    assert_eq!(request.generation, 2);
    assert_eq!(request.operation_id, 90);
}

#[gpui_kit::test]
async fn encryption_committed_recovery_retry_survives_close_without_rotating_again(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;
    drain_sync_commands(cx, &app);
    let snapshot = security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: snapshot.clone(),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        open_encryption_from_settings(window, cx);
        window.click("encryption-show-recovery-replacement", cx);
        window.click("encryption-prepare-recovery", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let operation_id = only_security_request(&commands).operation_id;
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::RecoveryReplacementPrepared {
            generation: 1,
            operation_id,
            recovery_phrase: test_recovery_phrase(),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.click("encryption-recovery-saved", cx);
        window.click("encryption-confirm-recovery", cx);
    })
    .unwrap();
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationFailed {
            generation: 1,
            operation_id,
            operation: SecurityOperation::ConfirmRecoveryReplacement,
            message: "credential save failed after rotation".into(),
            committed: true,
            save_only: true,
        },
    );
    cx.update_window(handle, |_, _, cx| {
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::PersistenceRetry
        );
        assert!(
            app.read(cx)
                .encryption_panel
                .read(cx)
                .recovery_material
                .is_some()
        );
    })
    .unwrap();
    reopen_encryption(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        assert_eq!(
            app.read(cx).encryption_panel.read(cx).flow,
            crate::encryption::EncryptionFlow::PersistenceRetry
        );
        window.click("encryption-retry-persistence", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    assert_eq!(request.operation_id, operation_id);
    assert!(matches!(request.command, SecurityCommand::RetryPersistence));
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::OperationSucceeded {
            generation: 1,
            operation_id,
            operation: SecurityOperation::ConfirmRecoveryReplacement,
            snapshot,
        },
    );
    assert!(cx.read(|cx| {
        app.read(cx)
            .encryption_panel
            .read(cx)
            .recovery_material
            .is_none()
    }));
}

#[gpui_kit::test]
async fn encryption_migration_uses_unsaved_form_context_for_prepare_and_completion(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault_a = temp.path().join("vault-a");
    let vault_b = temp.path().join("vault-b");
    fs::create_dir_all(&vault_a).unwrap();
    fs::create_dir_all(&vault_b).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault_a.clone()),
            s3: test_s3(),
            sync_enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths.clone()).await;
    drain_sync_commands(cx, &app);
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::Snapshot {
            generation: 1,
            snapshot: security_snapshot(SecurityProtocol::Legacy, VaultLockState::NotApplicable),
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.click("open-settings", cx);
        window.click("settings-vault-input", cx);
        window.press("secondary-a", cx);
        window.input(&vault_b.display().to_string(), cx);
        show_settings_page(SettingsPage::Sync, window, cx);
        window.click("settings-prefix-input", cx);
        window.press("secondary-a", cx);
        window.input("b-source", cx);
        show_settings_page(SettingsPage::Encryption, window, cx);
        window.click("encryption-enabled", cx);
        window.click("encryption-target-prefix", cx);
        window.press("secondary-a", cx);
        window.input("b-target", cx);
        window.click("encryption-start-migration", cx);
    })
    .unwrap();
    let commands = drain_sync_commands(cx, &app);
    let request = only_security_request(&commands);
    let operation_id = request.operation_id;
    let context = match &request.command {
        SecurityCommand::PrepareMigration { context, .. } => {
            // An unsaved form value is only made absolute, never canonicalized.
            let typed_root = std::path::absolute(&vault_b).ok();
            assert_eq!(context.vault_root.as_ref(), typed_root.as_ref());
            assert_eq!(context.s3.as_ref().unwrap().prefix, "b-source");
            context.clone()
        }
        _ => panic!("expected context-bound migration"),
    };
    let mut target_context = context;
    target_context.s3.as_mut().unwrap().prefix = "b-target".into();
    inject_security_event(
        cx,
        handle,
        &app,
        SecurityEvent::MigrationCommitted {
            generation: 1,
            operation_id,
            context: Box::new(target_context),
            report: Box::new(SyncReport::default()),
            synced_at: 100,
            snapshot: security_snapshot(SecurityProtocol::Encrypted, VaultLockState::Unlocked),
        },
    );
    app_read(cx, &app, |state| {
        assert_eq!(state.config.vault.as_ref(), Some(&opened_root(&vault_b)));
        assert_eq!(state.config.s3.prefix, "b-target");
        assert!(state.config.s3.encryption_required);
        assert_eq!(
            state.vault.as_ref().map(|vault| &vault.root),
            Some(&opened_root(&vault_b))
        );
    });
    assert!(config::load_config(&paths).unwrap().s3.encryption_required);
}
#[gpui_kit::test]
async fn pasted_urls_and_paths_stay_text_and_cancel_has_no_side_effects(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    write_note(&vault, "Note.md", "Start");
    let source = outside.join("my image.png");
    fs::write(&source, test_png()).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Note.md", None, window, cx));
            let editor = app.current.as_ref().unwrap().editor.clone();
            editor.update(cx, |state, cx| {
                let end = state.value().len();
                state.set_selected_range(end..end, cx);
            });
        });
        window.render_frame(cx);
        cx.write_to_clipboard(ClipboardItem::new_string(" plain".into()));
        window.press("ctrl-v", cx);
    })
    .unwrap();
    flush(cx);
    assert_eq!(current_editor_value(cx, &app), "Start plain");
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));

    cx.update_window(handle, |_, window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("https://example.com/page".into()));
        window.press("ctrl-v", cx);
    })
    .unwrap();
    flush(cx);
    assert_eq!(
        current_editor_value(cx, &app),
        "Start plainhttps://example.com/page"
    );
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));

    cx.update_window(handle, |_, window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(
            "https://example.com/image.PNG?size=large".into(),
        ));
        window.press("ctrl-v", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));
    assert_eq!(
        current_editor_value(cx, &app),
        "Start plainhttps://example.com/pagehttps://example.com/image.PNG?size=large"
    );

    let source_text = source.display().to_string();
    cx.update_window(handle, |_, window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(source_text.clone()));
        window.press("ctrl-v", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));
    let expected_text = format!(
        "Start plainhttps://example.com/pagehttps://example.com/image.PNG?size=large{source_text}"
    );
    assert_eq!(current_editor_value(cx, &app), expected_text);
    assert!(!vault.join("_assets").exists());

    cx.update_window(handle, |_, window, cx| {
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![source.clone()].into(),
            ))],
        });
        window.press("ctrl-v", cx);
    })
    .unwrap();
    settle_dialog(cx);
    app_read(cx, &app, |state| assert!(state.image_dialog.is_some()));

    cx.update_window(handle, |_, window, cx| {
        window.click("image-insert-cancel", cx);
    })
    .unwrap();
    settle_dialog(cx);
    assert_eq!(current_editor_value(cx, &app), expected_text);
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));
    assert!(!vault.join("_assets").exists());
}

#[gpui_kit::test]
async fn copied_file_and_clipboard_image_import_into_assets(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    write_note(&vault, "notes/Note.md", "");
    let source = outside.join("my diagram.png");
    let source_bytes = test_png();
    fs::write(&source, &source_bytes).unwrap();
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("notes/Note.md", None, window, cx));
        });
        window.render_frame(cx);
        let paths = ExternalPaths(vec![source.clone()].into());
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(paths)],
        });
        window.press("ctrl-v", cx);
    })
    .unwrap();
    settle_dialog(cx);
    cx.read(|app_cx| {
        let state = app.read(app_cx);
        let form = state.image_dialog.as_ref().unwrap();
        assert_eq!(form.alt_input.read(app_cx).value(), "my diagram");
    });
    cx.update_window(handle, |_, window, cx| {
        window.click("image-insert-confirm", cx);
    })
    .unwrap();
    flush(cx);

    let imported = vault.join("_assets/my-diagram.png");
    assert_eq!(fs::read(&imported).unwrap(), source_bytes);
    assert_eq!(
        current_editor_value(cx, &app),
        "![my diagram](<../_assets/my-diagram.png>)"
    );
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));
    cx.update_window(handle, |_, _, cx| {
        app.update(cx, |app, cx| app.refresh_vault_snapshot(cx));
        let state = app.read(cx);
        assert!(!state.dirs.iter().any(|dir| dir == "_assets"));
        assert!(
            !state
                .tree_items
                .iter()
                .any(|item| item.id.as_ref() == "_assets")
        );
    })
    .unwrap();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let image = Image::from_bytes(ImageFormat::Png, test_png());
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
        window.press("ctrl-v", cx);
    })
    .unwrap();
    settle_dialog(cx);
    cx.update_window(handle, |_, window, cx| {
        window.click("image-alt-input", cx);
        window.press("secondary-a", cx);
        window.input("Screenshot", cx);
        window.click("image-insert-confirm", cx);
    })
    .unwrap();
    flush(cx);

    let clipboard_path = vault.join("_assets/pasted-image.png");
    assert!(clipboard_path.is_file());
    assert_eq!(
        current_editor_value(cx, &app),
        "![my diagram](<../_assets/my-diagram.png>)![Screenshot](<../_assets/pasted-image.png>)"
    );
    assert_eq!(
        image::guess_format(&fs::read(clipboard_path).unwrap()).unwrap(),
        image::ImageFormat::Png
    );
}

#[gpui_kit::test]
async fn image_dialog_validates_source_and_inserts_extensionless_url(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths_for(&temp);
    let vault = temp.path().join("vault");
    write_note(&vault, "Note.md", "");
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("Note.md", None, window, cx));
        });
        window.render_frame(cx);
        let insert_image = window.find("insert-image");
        let bold = window.find("markdown-bold");
        assert_eq!(insert_image.bounds().origin.y, bold.bounds().origin.y);
        assert!(insert_image.bounds().origin.x > bold.bounds().origin.x);
        window.click("insert-image", cx);
    })
    .unwrap();
    settle_dialog(cx);
    cx.update_window(handle, |_, window, cx| {
        window.click("image-insert-confirm", cx);
    })
    .unwrap();
    flush(cx);
    app_read(cx, &app, |state| {
        assert!(state.image_dialog.as_ref().unwrap().error.is_some());
    });
    assert_eq!(current_editor_value(cx, &app), "");

    cx.update_window(handle, |_, window, cx| {
        window.click("image-source-input", cx);
        window.input("https://example.com/image/123", cx);
        window.click("image-alt-input", cx);
        window.input("Preview", cx);
        window.click("image-insert-confirm", cx);
    })
    .unwrap();
    flush(cx);
    assert_eq!(
        current_editor_value(cx, &app),
        "![Preview](<https://example.com/image/123>)"
    );
    app_read(cx, &app, |state| assert!(state.image_dialog.is_none()));
    assert!(!vault.join("_assets").exists());
}

const FLOW: &str = "flowchart LR\n A[开始] --> B[结束]";

async fn launch_note(
    cx: &mut TestAppContext,
    temp: &TempDir,
    notes: &[(&str, &str)],
    mode: ViewMode,
) -> (AnyWindowHandle, Entity<NotasApp>) {
    let vault = temp.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    for (name, content) in notes {
        write_note(&vault, name, content);
    }
    let paths = paths_for(temp);
    config::save_config(
        &paths,
        &Config {
            vault: Some(vault),
            theme: ThemePreference::Light,
            ..Default::default()
        },
    )
    .unwrap();
    let (handle, app) = launch(cx, paths).await;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.sidebar_visible = false;
            assert!(app.open_note(notes[0].0, None, window, cx));
            app.set_mode(mode, window, cx);
        });
    })
    .unwrap();
    settle_diagrams(cx, handle);
    (handle, app)
}

fn settle_diagrams(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    for _ in 0..6 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.executor().advance_clock(Duration::from_millis(160));
        cx.run_until_parked();
    }
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn set_source(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    app: &Entity<NotasApp>,
    text: &str,
) {
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            let editor = app.current.as_ref().unwrap().editor.clone();
            editor.update(cx, |state, cx| {
                state.set_value(text.to_string(), window, cx)
            });
            app.on_editor_changed(&editor, window, cx);
        });
    })
    .unwrap();
    settle_diagrams(cx, handle);
}

fn mermaid_state(cx: &TestAppContext, app: &Entity<NotasApp>) -> Entity<MermaidState> {
    app_read(cx, app, |app| app.current.as_ref().unwrap().mermaid.clone())
}

fn shown(
    cx: &TestAppContext,
    app: &Entity<NotasApp>,
    source: &str,
) -> (bool, bool, Option<DiagramErrorKind>) {
    let state = mermaid_state(cx, app);
    cx.read(|cx| state.read(cx).shown(source))
}

fn fallback(cx: &TestAppContext, app: &Entity<NotasApp>, source: &str) -> Option<String> {
    let state = mermaid_state(cx, app);
    cx.read(|cx| state.read(cx).fallback_of(source))
        .map(|source| source.to_string())
}

fn fence(source: &str) -> String {
    format!("```mermaid\n{source}\n```\n")
}

#[gpui_kit::test]
async fn mermaid_keeps_the_last_good_diagram_while_source_is_invalid(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let note = format!("# 标题\n\n{}\n```rust\nfn main() {{}}\n```\n", fence(FLOW));
    let (handle, app) = launch_note(cx, &temp, &[("Diagram.md", &note)], ViewMode::Split).await;
    assert_eq!(shown(cx, &app, FLOW), (true, true, None));

    let broken = "flowchart LR\n A[开始 --> B[结束]";
    set_source(cx, handle, &app, &note.replace(FLOW, broken));
    assert_eq!(
        shown(cx, &app, broken),
        (false, false, Some(DiagramErrorKind::Syntax))
    );
    assert_eq!(fallback(cx, &app, broken).as_deref(), Some(FLOW));
    assert_eq!(shown(cx, &app, FLOW), (true, true, None));

    // A second failing edit still falls back to the same diagram, also when the block moved.
    let worse = "flowchart LR\n A[开始 --> B[结";
    set_source(cx, handle, &app, &note.replace(FLOW, worse));
    assert_eq!(fallback(cx, &app, worse).as_deref(), Some(FLOW));
    set_source(
        cx,
        handle,
        &app,
        &format!("前言\n\n{}", note.replace(FLOW, worse)),
    );
    assert_eq!(fallback(cx, &app, worse).as_deref(), Some(FLOW));

    let fixed = "flowchart LR\n A[开始] --> C[完成]";
    set_source(cx, handle, &app, &note.replace(FLOW, fixed));
    assert_eq!(shown(cx, &app, fixed), (true, true, None));
    assert_eq!(
        shown(cx, &app, FLOW),
        (false, false, None),
        "stale diagrams are dropped"
    );
}

#[gpui_kit::test]
async fn mermaid_renders_nested_fences_and_copies_source(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let nested = "flowchart LR\n C-->D";
    let other = "flowchart LR\n E-->F";
    let note = format!(
        "```Mermaid\n{FLOW}\n```\n\n- 列表\n\n  ```mermaid\n  flowchart LR\n   C-->D\n  ```\n\n```text\n{other}\n```\n"
    );
    let (_, app) = launch_note(cx, &temp, &[("A.md", &note)], ViewMode::Preview).await;
    assert_eq!(shown(cx, &app, FLOW), (true, true, None));
    assert_eq!(shown(cx, &app, nested), (true, true, None));
    assert_eq!(shown(cx, &app, other), (false, false, None));
    let copied = cx.update(|cx| {
        let preview = app.read(cx).current.as_ref().unwrap().preview.clone();
        preview.update(cx, |state, cx| {
            state.select_all(cx);
            state.selected_text()
        })
    });
    assert!(copied.contains(FLOW) && copied.contains(nested), "{copied}");
}

#[gpui_kit::test]
async fn mermaid_never_borrows_a_neighbouring_diagram(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (handle, app) = launch_note(cx, &temp, &[("Two.md", &fence(FLOW))], ViewMode::Split).await;
    let broken = "flowchart LR\n X[";
    // The new block takes the old start offset while the old diagram is still in the note.
    set_source(
        cx,
        handle,
        &app,
        &format!("{}\n{}", fence(broken), fence(FLOW)),
    );
    assert_eq!(fallback(cx, &app, broken), None);
    assert_eq!(shown(cx, &app, FLOW), (true, true, None));

    // Editing one of two identical blocks shows its source rather than guessing.
    set_source(
        cx,
        handle,
        &app,
        &format!("{}\n{}", fence(FLOW), fence(FLOW)),
    );
    set_source(
        cx,
        handle,
        &app,
        &format!("{}\n{}", fence(FLOW), fence(broken)),
    );
    assert_eq!(fallback(cx, &app, broken), None);
}

#[gpui_kit::test]
async fn mermaid_matches_blocks_after_deleting_and_reordering(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let second = "flowchart LR\n C[甲] --> D[乙]";
    let both = format!("{}\n{}", fence(FLOW), fence(second));
    let (handle, app) = launch_note(cx, &temp, &[("Two.md", &both)], ViewMode::Split).await;

    // Reordered blocks keep their own diagrams.
    let swapped = format!("{}\n{}", fence(second), fence(FLOW));
    set_source(cx, handle, &app, &swapped);
    assert_eq!(shown(cx, &app, FLOW), (true, true, None));
    assert_eq!(shown(cx, &app, second), (true, true, None));

    // The first block now shows `second`, so a failing edit there falls back to it.
    let broken = "flowchart LR\n C[甲 --> D[乙]";
    set_source(cx, handle, &app, &swapped.replace(second, broken));
    assert_eq!(fallback(cx, &app, broken).as_deref(), Some(second));

    // Deleting that block drops its diagrams and leaves the other one alone.
    set_source(cx, handle, &app, &format!("正文\n\n{}", fence(FLOW)));
    assert_eq!(shown(cx, &app, FLOW), (true, true, None));
    assert_eq!(shown(cx, &app, second), (false, false, None));
    assert_eq!(shown(cx, &app, broken), (false, false, None));
}

#[gpui_kit::test]
async fn mermaid_follows_appearance_and_note_switches(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let notes = [("A.md", &*fence(FLOW)), ("B.md", "plain")];
    let (handle, app) = launch_note(cx, &temp, &notes, ViewMode::Preview).await;
    let state = mermaid_state(cx, &app);
    let light = cx.read(|cx| state.read(cx).image_id(FLOW)).unwrap();
    cx.update_window(handle, |_, window, cx| {
        apply_theme(ThemePreference::Dark, window, cx);
        app.update(cx, |_, cx| cx.notify());
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(
        cx.read(|cx| state.read(cx).image_id(FLOW)),
        Some(light),
        "the previous image stays until the new one is ready"
    );
    settle_diagrams(cx, handle);
    let dark = cx.read(|cx| state.read(cx).image_id(FLOW)).unwrap();
    assert_ne!(dark, light);

    let weak = state.downgrade();
    drop(state);
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| {
            assert!(app.open_note("B.md", None, window, cx))
        });
    })
    .unwrap();
    settle_diagrams(cx, handle);
    assert!(
        weak.upgrade().is_none(),
        "closing a note releases its diagrams"
    );
}

#[gpui_kit::test]
async fn a_diagram_growing_above_the_viewport_keeps_the_text_in_place(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let tail = (0..80)
        .map(|line| format!("段落 {line}\n\n"))
        .collect::<String>();
    let small = format!("{}\n{tail}", fence("flowchart TD\n A-->B"));
    let tall = format!("{}\n{tail}", fence("flowchart TD\n A-->B-->C-->D-->E-->F"));
    let (handle, app) = launch_note(cx, &temp, &[("A.md", &small)], ViewMode::Preview).await;
    let list = cx.read(|cx| {
        let note = app.read(cx).current.as_ref().unwrap();
        note.preview.read(cx).list_state().clone()
    });
    list.scroll_to(gpui_kit::ListOffset {
        item_ix: 30,
        offset_in_item: px(5.),
    });
    settle_diagrams(cx, handle);
    let before = list.scroll_px_offset_for_scrollbar().y;
    set_source(cx, handle, &app, &tall);
    let top = list.logical_scroll_top();
    assert_eq!((top.item_ix, top.offset_in_item), (30, px(5.)));
    assert!(
        list.scroll_px_offset_for_scrollbar().y < before,
        "the diagram did grow"
    );
}

#[gpui_kit::test]
async fn clicking_a_diagram_selects_its_fence(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    // Wide enough to fill the preview, so the click below lands on the drawing.
    let steps = (0..30)
        .map(|step| format!(" N{step} --> N{}", step + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let note = format!(
        "第一段\n\n{}\n尾声\n",
        fence(&format!("flowchart LR\n{steps}"))
    );
    let (handle, app) = launch_note(cx, &temp, &[("Diagram.md", &note)], ViewMode::Preview).await;
    let bounds = cx
        .read(|cx| {
            let note = app.read(cx).current.as_ref().unwrap();
            note.preview.read(cx).list_state().bounds_for_item(1)
        })
        .unwrap();
    // The right half of a diagram is nearer its end, but still selects the start.
    let on_diagram = point(bounds.right() - px(40.), bounds.center().y);
    cx.update_window(handle, |_, window, cx| {
        window.pointer_down(on_diagram, MouseButton::Left, cx);
        window.pointer_up(on_diagram, MouseButton::Left, cx);
    })
    .unwrap();
    let caret = cx.read(|cx| {
        let note = app.read(cx).current.as_ref().unwrap();
        note.editor.read(cx).selected_range().start
    });
    assert_eq!(caret, note.find("```mermaid").unwrap());
}

#[gpui_kit::test]
async fn split_scrolling_through_a_diagram_is_continuous(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let steps = (0..40)
        .map(|step| format!(" N{step}[步骤 {step}] --> N{}", step + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let tail = (0..60)
        .map(|line| format!("段落 {line}\n\n"))
        .collect::<String>();
    // The comment wraps, so the block has more display rows than source lines.
    let comment = "很长的注释 ".repeat(120);
    let note = format!(
        "开头\n\n{}\n{tail}",
        fence(&format!("flowchart TD\n%% {comment}\n{steps}"))
    );
    let (handle, app) = launch_note(cx, &temp, &[("Tall.md", &note)], ViewMode::Split).await;
    let positions = |cx: &TestAppContext| {
        cx.read(|cx| {
            let note = app.read(cx).current.as_ref().unwrap();
            let list = note.preview.read(cx).list_state().clone();
            (
                -note.editor.read(cx).scroll_y_f64(),
                f64::from(f32::from(-list.scroll_px_offset_for_scrollbar().y)),
            )
        })
    };
    cx.read(|cx| {
        let editor = app.read(cx).current.as_ref().unwrap().editor.read(cx);
        let rows = editor
            .display_map()
            .offset_to_display_row(note.len(), false);
        assert!(rows > note.lines().count() + 3, "the comment wraps: {rows}");
    });
    let size = cx
        .update_window(handle, |_, window, _| window.viewport_size())
        .unwrap();
    let scroll = |cx: &mut TestAppContext, side: f32, delta: f32| {
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                ScrollEvent {
                    position: point(size.width * side, size.height * 0.5),
                    delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
        })
        .unwrap();
        for _ in 0..3 {
            cx.update_window(handle, |_, window, cx| {
                app.update(cx, |app, cx| app.sync_scroll_step(cx));
                window.render_frame(cx);
            })
            .unwrap();
        }
    };
    app.update(cx, |app, cx| {
        app.scroll_sync.suppress_until = None;
        app.sync_scroll_step(cx);
    });

    let mut previews = vec![positions(cx).1];
    for _ in 0..30 {
        scroll(cx, 0.25, -30.);
        previews.push(positions(cx).1);
    }
    let steps = previews.windows(2).map(|pair| pair[1] - pair[0]);
    let (mut largest, mut moved) = (0.0_f64, 0);
    for step in steps {
        assert!(step >= -1.0, "the preview must not jump back: {step}");
        largest = largest.max(step);
        moved += usize::from(step > 0.5);
    }
    assert!(
        moved >= 26,
        "every source step inside the block moves the preview: {moved}"
    );
    assert!(largest < 400., "no jump over the diagram: {largest}");

    let mut editors = vec![positions(cx).0];
    for _ in 0..30 {
        scroll(cx, 0.75, 60.);
        editors.push(positions(cx).0);
    }
    for pair in editors.windows(2) {
        let step = pair[0] - pair[1];
        assert!((-1.0..120.).contains(&step), "uneven editor step: {step}");
    }
    assert!(editors[0] - editors[editors.len() - 1] > 200.);
}

#[gpui_kit::test]
async fn mermaid_button_opens_the_viewer_without_moving_the_caret(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let note = format!("第一段\n\n{}\n尾声\n", fence(FLOW));
    let (handle, app) = launch_note(cx, &temp, &[("Diagram.md", &note)], ViewMode::Preview).await;
    let start = note.find("```mermaid").unwrap();
    let button = format!("mermaid-open-{start}");
    let caret = |cx: &TestAppContext| {
        cx.read(|cx| {
            let app = app.read(cx);
            let editor = app.current.as_ref().unwrap().editor.read(cx);
            editor.selected_range().start
        })
    };
    assert_eq!(caret(cx), 0);

    cx.update_window(handle, |_, window, cx| {
        window.click(button.clone(), cx);
        assert!(window.has_active_dialog(cx));
    })
    .unwrap();
    assert_eq!(caret(cx), 0, "the viewer button must not move the caret");
    settle_dialog(cx);
    settle_diagrams(cx, handle);
    cx.update_window(handle, |_, window, cx| {
        let bounds = window.find("mermaid-viewer").bounds();
        assert!(bounds.size.width > px(600.) && bounds.size.height > px(300.));
        window.press("escape", cx);
        assert!(!window.has_active_dialog(cx));
    })
    .unwrap();
    settle_dialog(cx);
    settle_diagrams(cx, handle);
}

#[gpui_kit::test]
async fn mermaid_viewer_zooms_pans_and_fits(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (handle, app) = launch_note(cx, &temp, &[("A.md", &fence(FLOW))], ViewMode::Preview).await;
    let state = mermaid_state(cx, &app);
    let document = cx.read(|cx| state.read(cx).document(FLOW)).unwrap();
    let viewer = cx
        .update_window(handle, |_, window, cx| {
            crate::mermaid_viewer::open(document, window, cx)
        })
        .unwrap();
    settle_dialog(cx);
    settle_diagrams(cx, handle);
    let view = |cx: &gpui_kit::App| viewer.read(cx).current_view();
    cx.update_window(handle, |_, window, cx| {
        let fitted = view(cx);
        assert_eq!(fitted.zoom, 1., "a small diagram is not enlarged");
        window.scroll(
            "mermaid-viewer",
            ScrollDelta::Pixels(point(px(0.), px(200.))),
            cx,
        );
        let zoomed = view(cx);
        assert!(zoomed.zoom > 1.5);
        let center = window.find("mermaid-viewer").bounds().center();
        window.drag(center, center + point(px(40.), px(20.)), cx);
        let panned = view(cx);
        assert_eq!(panned.zoom, zoomed.zoom);
        assert_eq!(panned.origin, zoomed.origin + point(px(40.), px(20.)));
        window.click("mermaid-viewer-fit", cx);
        assert_eq!(view(cx), fitted);
        window.press("escape", cx);
        assert!(!window.has_active_dialog(cx));
    })
    .unwrap();
}

/// Median and 95th percentile of typing frames above ten fenced blocks, in milliseconds.
async fn typing_frames(cx: &mut TestAppContext, language: &str) -> (f64, f64) {
    let temp = tempfile::tempdir().unwrap();
    let blocks = (0..10)
        .map(|index| {
            format!("```{language}\nflowchart LR\n A{index}[开始] --> B{index}[结束]\n```\n")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (handle, app) = launch_note(cx, &temp, &[("A.md", &blocks)], ViewMode::Split).await;
    let mut frames = Vec::new();
    for length in 1..=60 {
        let text = format!("{}\n\n{blocks}", "字".repeat(length));
        let elapsed = cx
            .update_window(handle, |_, window, cx| {
                let start = Instant::now();
                app.update(cx, |app, cx| {
                    let note = app.current.as_ref().unwrap();
                    let (editor, revision) = (note.editor.clone(), note.preview_revision);
                    editor.update(cx, |state, cx| state.set_value(text, window, cx));
                    app.on_editor_changed(&editor, window, cx);
                    app.apply_preview_update(revision.wrapping_add(1), cx);
                });
                window.render_frame(cx);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .unwrap();
        frames.push(elapsed);
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    frames.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (percentile(&frames, 0.5), percentile(&frames, 0.95))
}

#[gpui_kit::test]
#[ignore = "performance benchmark; run with --release --ignored --nocapture"]
async fn bench_mermaid_typing(cx: &mut TestAppContext) {
    for language in ["text", "mermaid"] {
        let (p50, p95) = typing_frames(cx, language).await;
        println!("typing above {language} blocks: p50 {p50:.2} ms, p95 {p95:.2} ms");
    }
}

#[gpui_kit::test]
async fn source_mode_defers_hidden_preview_until_shown(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let content = (0..20)
        .map(|index| format!("## Section {index}\n\nParagraph {index}.\n\n"))
        .collect::<String>();
    let (handle, app) =
        launch_note(cx, &temp, &[("Deferred.md", &content)], ViewMode::Source).await;

    let preview = app.read_with(cx, |app, cx| {
        let note = app.current.as_ref().unwrap();
        assert_eq!(note.preview_applied_revision, None);
        assert!(!note.preview.read(cx).is_parsing());
        assert_eq!(note.preview.read(cx).rendered_text().source(), "");
        note.preview.clone()
    });

    cx.update_window(handle, |_, window, cx| window.input("x", cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            app.read(cx)
                .current
                .as_ref()
                .unwrap()
                .preview_applied_revision,
            None
        );
        assert_eq!(preview.read(cx).rendered_text().source(), "");
    });

    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |app, cx| app.set_mode(ViewMode::Split, window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    let expected = current_editor_value(cx, &app);
    assert!(expected.contains('x'));
    cx.read(|cx| {
        let note = app.read(cx).current.as_ref().unwrap();
        assert_eq!(note.preview_applied_revision, Some(note.preview_revision));
        assert_eq!(note.preview.read(cx).rendered_text().source(), expected);
    });
}
