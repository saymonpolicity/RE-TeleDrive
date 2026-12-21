<p align="center"><img src="docs/assets/re-teledrive-mark.png" width="96" height="96" alt="RE-TeleDrive"></p>
<h1 align="center">RE-TeleDrive</h1>
<p align="center">A file manager for your Telegram channel. A new version written in Rust.</p>
<p align="center"><strong>English</strong> · <a href="README.ru.md">Русский</a> · <a href="README.zh-CN.md">简体中文</a></p>

<p align="center">
  <a href="https://rust-lang.org/"><img src="docs/assets/rust-badge.svg" width="59" height="20" alt="Rust"></a>
  <a href="https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native" title="Builds"><img src="docs/assets/badges/builds.svg" width="65" height="20" alt="Builds"></a>
  <a href="https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs" title="Source code"><img src="docs/assets/badges/source.svg" width="68" height="20" alt="Source code"></a>
  <a href="LICENSE" title="GPL-3.0"><img src="docs/assets/badges/license.svg" width="74" height="20" alt="GPL-3.0"></a>
</p>

Folders, search and previews help you find files without scrolling through the channel history. You can start with local storage: it needs neither a Telegram account nor an internet connection.

## Windows only

**Windows x64** · [Portable native version](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native). A native interface built with Rust and Win32/GDI: not a single line of WebView2 code, no Chromium.

For other platforms, see the [original TeleDrive project](https://github.com/senapati484/teledrive).

> [!IMPORTANT]
> The Rust version is still in development. Telegram mode has to be enabled separately and is read-only by default. Old profiles are not migrated automatically. Keep separate copies of important files. CI archives are retained for a limited time; they are not stable releases.

## Credits and license

The project is based on [TeleDrive](https://github.com/senapati484/teledrive) by [senapati484 and contributors](https://github.com/senapati484/teledrive/graphs/contributors). I made the RE-TeleDrive icon myself. Licensed under [GNU GPL v3](LICENSE); additional notices are included in the builds. This project is not affiliated with Telegram.
