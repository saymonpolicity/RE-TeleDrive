<p align="center"><img src="docs/assets/re-teledrive-mark.png" width="96" height="96" alt="RE-TeleDrive"></p>
<h1 align="center">RE-TeleDrive</h1>
<p align="center">A file manager for your Telegram channel, being rebuilt in Rust.</p>
<p align="center"><strong>English</strong> · <a href="README.ru.md">Русский</a> · <a href="README.zh-CN.md">简体中文</a></p>

<p align="center">
  <a href="https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native"><img src="https://github.com/saymonpolicity/RE-TeleDrive/workflows/RE-TeleDrive%20native%20Windows%20x64/badge.svg?branch=folio-native" height="20" alt="Windows x64 build status"></a>
  <a href="https://rust-lang.org/"><img src="docs/assets/rust-badge.svg" width="59" height="20" alt="Rust"></a>
  · <a href="https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native">Builds</a> · <a href="https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs">Source</a> · <a href="LICENSE">GPL-3.0</a>
</p>

Use folders, search and previews to browse files without digging through a channel's message history. To try the interface, start with a local library: no Telegram account or network connection is required.

## Which build do I need?

| Target | What’s available |
| :--- | :--- |
| **Windows x64** | [Portable native preview](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native). Built natively in Rust with Win32/GDI. Zero WebView2 code, no Chromium runtime. |
| **Android** | [Universal debug APK build](https://github.com/saymonpolicity/RE-TeleDrive/actions/runs/50614275726). This separate preview uses Android’s system WebView; it is not a Play Store release. |
| **Other platforms** | For the original client and its supported platforms, see [TeleDrive releases](https://github.com/senapati484/teledrive/releases). Those installers are not builds of this Rust rewrite. |

> [!IMPORTANT]
> The rewrite is a development preview. Telegram mode is separate and read-only by default. Existing profiles are not migrated automatically; keep a separate copy of important files. CI artifacts expire and are not stable releases.

<details>
<summary><strong>Source, architecture and feature coverage</strong></summary>

- `main` keeps the original React/Tauri client for reference. The active Windows rewrite and shared Rust crates are in [`folio-native/native-rs`](https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs).
- See the [Win32 architecture](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/ARCHITECTURE.md) and [feature-by-feature coverage](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/NATIVE-PARITY.md) before switching clients. App Lock and remote automatic backup are not available in the native preview.
- The [validation notes](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/VALIDATION.md) distinguish offline tests from live Telegram operation. Bug reports are most useful with the build, Windows version and steps to reproduce; omit account details and private filenames.

</details>

## Credits & license

Based on [TeleDrive](https://github.com/senapati484/teledrive) by [senapati484 and contributors](https://github.com/senapati484/teledrive/graphs/contributors). The RE-TeleDrive icon is by myself. Licensed under the [GNU GPL v3](LICENSE); see the notices bundled with each build. Not affiliated with Telegram.
