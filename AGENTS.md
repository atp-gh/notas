# Notas agent instructions

Notas is a local-first Markdown notes desktop application for Linux and Windows, built with Rust 2024 and GPUI Kit, with plaintext and end-to-end-encrypted S3-compatible sync. The repository is a Cargo workspace; run the commands below from the repository root.

## Repository map

- `crates/notas-core`: GPUI-independent services.
  - `src/config.rs`: platform directories (XDG on Linux, AppData on Windows), TOML configuration, and `NOTAS_*` environment overrides.
  - `src/vault.rs`, `src/fsutil.rs`, `src/watcher.rs`: vault notes and managed `_assets/` files, atomic writes (with sharing-violation retries on Windows), and filesystem watching.
  - `src/index.rs`: SQLite FTS5 trigram index and search.
  - `src/sync/`: S3-compatible plaintext/E2EE sync, manifests, merge rules, key management, pairing/recovery, migration, and local state.
  - `src/sync/keystore.rs`: vault-secret storage behind the `Keystore` trait and the `SystemKeystore` alias, which is `SecretServiceKeystore` on Linux and `CredentialManagerKeystore` on Windows; `PasswordKeystore` is the encrypted-file fallback.
  - `tests/sync_engine.rs`, `tests/sync_e2ee.rs`, `tests/sync_migration.rs`, `tests/sync_security.rs`: sync, encryption, migration, and key-lifecycle integration tests using in-memory or test object stores.
  - `tests/sync_s3_e2ee_live.rs`: opt-in live S3-compatible encrypted-sync test requiring an isolated non-production bucket.
  - `examples/bench.rs`: core performance benchmark.
- `crates/notas-app`: GPUI desktop binary (`notas`).
  - `src/main.rs`: desktop entry point, locale initialization, and window setup.
  - `src/app.rs`: application state, lifecycle, commands, and orchestration.
  - `src/view.rs`: rendering for the shell, editor/preview, tree, overlays, and status bar.
  - `src/model.rs`: UI state and persisted per-vault preferences.
  - `src/actions.rs`: keybindings.
  - `src/i18n.rs`, `locales/`: localized UI lookup and en-US/zh-CN TOML resources.
  - `src/app_assets.rs`: bundled component and selected app icon assets.
  - `src/markdown.rs`: pure Markdown formatting edits for the editor.
  - `src/image.rs`: image paste, import, and Markdown insertion workflows.
  - `src/search.rs`: unified title/full-text search scopes and result palette rows.
  - `src/index_worker.rs`: background index thread and channel events.
  - `src/sync_worker.rs`: dedicated sync/security thread, Tokio runtime, and channel events.
  - `src/encryption.rs`: Encryption settings page: enable switch, unlock, migration, pairing, recovery, and device management.
  - `src/mermaid_engine.rs`: Mermaid source to checked SVG through `merman`; no GPUI state, file, or network access.
  - `src/mermaid.rs`: Mermaid preview plugin, per-note diagram state, and image cache.
  - `src/mermaid_viewer.rs`: zoom and pan dialog for one diagram.
  - `src/settings.rs`: settings dialog.
  - `src/tests.rs`: headless GPUI UI integration tests and the ignored app benchmark.
- `Cargo.lock`: committed dependency lockfile; update it when dependencies change.

## Setup and commands

The workspace requires Rust 1.100 or newer (`rust-version` in `Cargo.toml`). On Windows use the `x86_64-pc-windows-msvc` toolchain with the Visual Studio C++ Build Tools and a Windows SDK installed; `rusqlite`, `aws-lc-sys`, and GPUI need them. On pushes to `main` and pull requests targeting `main`, `.github/workflows/quality.yml` runs formatting, clippy, and the workspace test suite headlessly in that order. Pushing a `v*` tag runs `.github/workflows/build.yml`, which builds `notas-app` in release mode for Linux and Windows, packages `notas-<version>-linux-x64.tar.gz` and `notas-<version>-windows-x64.zip` (binary, `README.md`, `LICENSE`), and publishes both to a GitHub Release; manual `workflow_dispatch` only uploads the archives as Actions artifacts.

- Check all targets: `cargo check --workspace --all-targets`
- Format (modifies source files): `cargo fmt --all`
- Check formatting: `cargo fmt --all -- --check`
- Lint: `cargo clippy --workspace --all-targets`
- Run all tests serially: `cargo test --workspace -- --test-threads=1`
- Run core tests only: `cargo test -p notas-core`
- Run sync integration tests:
  - `cargo test -p notas-core --test sync_engine`
  - `cargo test -p notas-core --test sync_e2ee`
  - `cargo test -p notas-core --test sync_migration`
  - `cargo test -p notas-core --test sync_security`
- Run the opt-in live S3 E2EE test (requires an isolated non-production bucket and `NOTAS_TEST_S3_*` environment variables; see `crates/notas-core/tests/sync_s3_e2ee_live.rs`): `cargo test -p notas-core --test sync_s3_e2ee_live -- --ignored --nocapture --test-threads=1`
- Run the opt-in Credential Manager round-trip test (Windows only; stores and deletes a throwaway entry in the signed-in user's Credential Manager): `cargo test -p notas-core --lib -- --ignored --nocapture --test-threads=1 credential_manager_round_trip`
- Run app/UI tests serially: `cargo test -p notas-app -- --test-threads=1`
- Run one UI test, for example: `cargo test -p notas-app tests::editing_autosaves_and_mode_shortcuts_work -- --test-threads=1`
- Build the release application: `cargo build --release -p notas-app`
- Launch in a graphical session: `cargo run -p notas-app` (Windows release builds are windowed applications without a console; debug builds keep one for panic output)
- Core benchmark (release): `cargo run --release -p notas-core --example bench`
- App benchmark (release, ignored by default): `cargo test --release -p notas-app bench_app_budgets -- --ignored --nocapture --test-threads=1`

For a focused change, run the relevant package or test target first. Before handoff, run the workspace tests serially, the formatting check, and clippy. Benchmarks are optional except for performance-sensitive changes; report measured results in the handoff.

## Architecture and change rules

- Keep `notas-core` independent of GPUI. Keep filesystem, SQLite, and network work off the UI thread; communicate with workers through the existing async channels.
- The vault's plain files are the source of truth. Search indexes, sync baselines, and UI state belong in the platform data directory (`$XDG_DATA_HOME/notas` on Linux, `%LOCALAPPDATA%\notas` on Windows), not in the vault.
- Keep managed attachments under the reserved top-level `_assets/` directory; it is excluded from the note tree and index, and imports must use the non-overwriting vault helpers.
- Preserve the sync protocol's safety rules: immutable BLAKE3-addressed objects (ciphertext hashes for E2EE), conditional manifest writes, conflict copies instead of silent overwrites, tombstones for deletions, and fingerprint-bound confirmation for destructive deletion plans. Do not add an overwrite fallback for backends without conditional writes.
- Keep E2EE fail closed: an encryption-required configuration must never silently select plaintext sync. Preserve protocol/keyset guards, generation and rollback checks, and immutable key envelopes.
- Keep plaintext-to-encrypted migration two-phase and target a different prefix: preparation has no target or local side effects, the source prefix remains unchanged, and local state advances only after the encrypted commit.
- Keep unlocked vault secrets inside `sync_worker`; `encryption.rs` holds UI state, not vault keys. Preserve generation/operation IDs and committed/save-only retry handling so stale events cannot affect a reconfigured vault and committed remote operations are not repeated.
- Select credential storage only through `SystemKeystore::connect()`: the encrypted password file is chosen after that call fails, and neither keystore ever falls back to the other silently.
- Gate platform behavior with `cfg(target_os = ...)` at the existing seams (`AppPaths::discover`, `SystemKeystore`, `reveal_in_file_manager`, `native_file_drafts`) instead of adding feature flags. Canonicalize paths that are shown to users, stored in the configuration, or handed to other programs with `dunce::canonicalize` / `dunce::simplified`; Windows canonical paths carry a verbatim `\\?\` prefix. Replace files atomically through `fsutil::replace_file`, never a bare `fs::rename` over an existing file, and Unix-only assertions in tests stay behind `cfg(unix)`.
- Do not bypass the trash-backed deletion path or turn a failed trash operation into a silent permanent delete.
- Use the actual GPUI Kit APIs present in the locked dependencies; do not invent component methods or translate examples from another UI framework by analogy. Follow the existing `Entity` state, stable-ID, worker, and action patterns in `notas-app`.
- UI tests use `#[gpui_kit::test]` and `NotasApp::with_paths`; that constructor deliberately disables OS worker threads for deterministic headless tests. Use temporary `AppPaths` and vaults in tests. Test real worker behavior separately rather than enabling production workers in every UI test.
- Keep hot paths allocation-conscious. Do not copy or reparse whole large documents on the UI thread when an existing editor/rope or background-worker path can do the work.
- Add or change UI copy in both `crates/notas-app/locales/en-US.toml` and `crates/notas-app/locales/zh-CN.toml`; keep keys and `%{...}` placeholders aligned. Use the `i18n` helpers rather than hard-coding new user-facing strings. The locale files are embedded when `notas-app` compiles and are not tracked as build inputs, so force a rebuild (for example by touching `src/main.rs`) before testing copy changes. Dialogs scroll inside fixed-height areas and the UI tests only click visible controls, so keep copy from adding lines on any platform.
- Code comments and commit messages are English. UI copy uses en-US source strings and zh-CN translations. User-facing conversation may be Chinese.
- Use stable dependency versions and commit `Cargo.lock`. `target/` is generated and ignored; do not edit generated build output.

## Safety and validation boundaries

- The user configuration (`$XDG_CONFIG_HOME/notas/config.toml` on Linux, `%APPDATA%\notas\config.toml` on Windows) contains plaintext S3 credentials. It is written with `0600` permissions on Unix and relies on the user-profile ACL on Windows. Never commit it, print secrets, or add credentials to tests, fixtures, logs, or this file. `NOTAS_*` environment variables can override configuration.
- Treat vault keys, passwords, recovery phrases, pairing SAS values, and recovery QR images as secrets. Never print or commit them, use real values in tests, or include them in fixtures or logs; preserve zeroization and clear secret UI inputs after dispatch.
- Do not run sync, migration, pairing, recovery, revocation, or remote deletion against a user's real vault or production S3 bucket for verification. Use temporary directories and the in-memory/test object stores already used by the core tests. The ignored `sync_s3_e2ee_live` test is opt-in and must target an isolated non-production bucket. The ignored `credential_manager_round_trip` unit test is opt-in for the same reason: it writes and deletes a throwaway entry in the signed-in user's Windows Credential Manager.
- E2EE does not encrypt the local vault or SQLite index. Plaintext-backup acknowledgement only records the user's confirmation; it does not delete remote data.
- Filesystem deletion, sync, and external-change handling can affect user data. Preserve the existing confirmation and conflict flows and do not use destructive cleanup commands to validate changes.
- Report which checks were actually run; do not describe inspected commands as executed.
