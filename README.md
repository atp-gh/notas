# Notas

<p align="center">
  <img src="./assets/readme/hero.svg" width="100%" alt="Notas — local-first Markdown notes for Linux and Windows with plain files and optional end-to-end encrypted S3-compatible sync">
</p>

<p align="center">
  <strong>English</strong> | <a href="./docs/README-zh_cn.md">简体中文</a>
</p>

Notas is a local-first Markdown notes desktop app for Linux and Windows. A vault is a folder of plain UTF-8 Markdown files that stays useful without Notas: folders are real directories, attachments live in `_assets/`, and edits made in other tools are picked up automatically. Optional S3-compatible sync keeps devices in step, with or without end-to-end encryption.

## Features

- **Plain files first.** Create notes and folders in the vault tree. Notas autosaves edits, resolves notes changed on disk with keep / reload / save-both choices, and sends local deletions to the system trash.
- **Write and preview side by side.** Switch between Source, Split, and Preview (`Ctrl+1`, `Ctrl+2`, `Ctrl+3`) with synchronized scrolling, a Markdown formatting toolbar, syntax-highlighted fenced code blocks, clickable task checkboxes, and Mermaid diagrams with a zoomable viewer. Zoom note text in any mode with `Ctrl++` / `Ctrl+-`.
- **Search titles and contents.** `Ctrl+P` opens unified search with fuzzy title/folder matching and full-text results; `Ctrl+Shift+F` searches contents directly. The SQLite FTS5 trigram index supports CJK and substring queries, and results open at the matching line.
- **Keep images in the vault.** Paste a clipboard image or pick a local file, and Notas stores it under `_assets/` and inserts a relative Markdown link. Remote image URLs are inserted as-is.
- **Sync that preserves conflicts.** S3-compatible sync commits through a conditionally written manifest, stores immutable objects, keeps both versions as conflict copies instead of overwriting, and asks for explicit confirmation before destructive deletion plans.
- **Optional end-to-end encryption.** Encrypt remote manifests and objects, store vault keys in the operating system credential store (Secret Service on Linux, Windows Credential Manager on Windows) or an Argon2id-protected password file, pair devices with a six-word check, and recover with a 24-word phrase or QR code.

## Get started

Prebuilt release archives are attached to [GitHub Releases](https://github.com/atp-gh/notas/releases): download `notas-<version>-linux-x64.tar.gz` or `notas-<version>-windows-x64.zip`, extract it, and run `notas` or `notas.exe`. Each archive contains the binary, `README.md`, and `LICENSE`.

To build from source, you need Rust 1.100 or newer on a Linux desktop with Wayland or X11, or on Windows 10/11 with the Visual Studio C++ Build Tools and a Windows SDK installed.

```bash
cargo build --release -p notas-app
./target/release/notas        # Linux
.\target\release\notas.exe    # Windows
```

Pushing a `v*` tag that matches the `notas-app` version in `Cargo.toml` (for example `v0.1.0`) runs the Build workflow, which creates the same two archives on Linux and Windows and publishes them to a GitHub Release. Running the workflow manually builds and uploads the archives as Actions artifacts without creating a release.

On first launch, choose a folder to use as your vault, then:

1. Create a note with `Ctrl+N` (or a folder with `Ctrl+Shift+N`).
2. Write in Source mode or switch to Split/Preview; use the toolbar to format Markdown, or the image button to paste or insert an image.
3. Press `Ctrl+P` to find a note by title or content.

| Action                                       | Shortcut                       |
| -------------------------------------------- | ------------------------------ |
| Source / Split / Preview                     | `Ctrl+1` / `Ctrl+2` / `Ctrl+3` |
| Search titles and contents / search contents | `Ctrl+P` / `Ctrl+Shift+F`      |
| New note / new folder                        | `Ctrl+N` / `Ctrl+Shift+N`      |
| Rename note                                  | `F2`                           |
| Toggle sidebar                               | `Ctrl+B`                       |
| Save now / Settings                          | `Ctrl+S` / `Ctrl+,`            |
| Zoom note in / out / reset                   | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |

## Sync with S3-compatible storage

Open **Settings** (`Ctrl+,`) and fill in the **Sync** page: endpoint (leave empty for AWS S3), region, bucket, prefix, access key ID, and secret access key. **Test connection** checks the credentials before you enable sync. Enable **Use path-style requests** for providers that require it; **Allow HTTP** is intended only for local test setups.

Notas syncs Markdown notes, binary attachments under `_assets/`, and deletions (as tombstones):

- The remote manifest is the single commit point and is written conditionally (`If-Match` / `If-None-Match`), so racing devices re-read and merge instead of overwriting each other.
- When both sides changed the same note, Notas keeps both by writing a conflict copy locally.
- In plaintext mode, immutable objects are addressed by BLAKE3 hash; encrypted mode stores randomized ciphertext objects instead.
- Deletion plans are bound to a fingerprint of the exact plan and require confirmation; deleting the whole vault has its own warning.
- **Settings** → **Sync** → **Restore…** downloads the current remote notes into a missing or empty vault folder without modifying the remote manifest.
- Turning sync off keeps the S3 configuration and pauses automatic and manual sync.

Credentials are stored in plain text in the configuration file shown under [Where data lives](#where-data-lives), readable only by your user. Use a dedicated access key scoped to the bucket and prefix you sync.

### End-to-end encryption (optional)

Open **Settings** → **Encryption** and turn on **Enable end-to-end encryption** to set up encrypted sync; the same page unlocks and pairs devices. Encryption can’t be turned off once it is enabled. Encrypted vaults store an authenticated manifest that hides paths and metadata, randomized ciphertext objects, and immutable keyset envelopes. Payloads use XChaCha20-Poly1305; device envelopes use X25519 with HKDF-SHA256.

- **Pairing:** publish a pairing request on the new device, approve it on an authorized device, and compare the six words shown on both screens. The request expires after ten minutes.
- **Recovery:** save the 24-word phrase (or its QR code) shown during setup. It is required to reset access or revoke a device, and replacing it rotates the keyset.
- **Revocation** rotates the vault key and removes a device's access. A recovery reset revokes every other device and requires them to pair again.
- **Plaintext → encrypted migration** is explicit and two-phase, targets a different prefix, and leaves the source prefix untouched. Notas never deletes the old plaintext backup remotely — remove it yourself after verifying the encrypted vault, and acknowledge that cleanup in the UI.
- Encryption-required vaults fail closed: Notas never falls back to plaintext sync once a vault requires encryption.

E2EE protects remote data only. Local vault files, `_assets/`, the SQLite search index, sync state, and configuration remain plaintext on your machine.

## Where data lives

| Data                                                     | Linux                                                    | Windows                                                    |
| -------------------------------------------------------- | -------------------------------------------------------- | ---------------------------------------------------------- |
| Notes, folders, attachments                              | Your chosen vault folder (`_assets/` for managed images) | Your chosen vault folder (`_assets/` for managed images)   |
| Configuration (including S3 credentials)                 | `$XDG_CONFIG_HOME/notas/config.toml` (`0600`)            | `%APPDATA%\notas\config.toml`                              |
| Device ID                                                | `$XDG_DATA_HOME/notas/device_id`                         | `%LOCALAPPDATA%\notas\device_id`                           |
| Search index, sync baseline, UI state, password keystore | `$XDG_DATA_HOME/notas/vaults/<vault-key>/`               | `%LOCALAPPDATA%\notas\vaults\<vault-key>\`                 |
| Vault keys for encrypted sync                            | Secret Service, or the password keystore above           | Windows Credential Manager, or the password keystore above |

`NOTAS_VAULT`, `NOTAS_S3_*`, and `NOTAS_SYNC_ENABLED` override configuration at startup.

## License

Notas is source-available under the [MIT + No Capture License (MITNC-1.1)](./LICENSE). It is not OSI-approved open source; see the license file for the full terms.
