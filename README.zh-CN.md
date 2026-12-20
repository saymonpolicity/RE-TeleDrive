<p align="center"><img src="docs/assets/re-teledrive-mark.png" width="96" height="96" alt="RE-TeleDrive"></p>
<h1 align="center">RE-TeleDrive</h1>
<p align="center">适用于 Telegram 频道的文件管理器，正在用 Rust 重写。</p>
<p align="center"><a href="README.md">English</a> · <a href="README.ru.md">Русский</a> · <strong>简体中文</strong></p>

[![Windows x64 构建状态](https://github.com/saymonpolicity/RE-TeleDrive/workflows/RE-TeleDrive%20native%20Windows%20x64/badge.svg?branch=folio-native)](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native) · [下载构建](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native) · [源码](https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs) · [GPL-3.0](LICENSE)

用文件夹、搜索和预览来找文件，不必翻查频道的消息记录。想先体验界面，可以打开本地文件库：无需 Telegram 账号，也不需要联网。

## 在 Windows 上试用

1. 登录 GitHub，打开 [Windows x64 构建记录](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native)，选择 `folio-native` 分支中一次成功的构建。
2. 在 **Artifacts** 下下载 `RE-TeleDrive-Windows-x64-native-…`，不要选择视觉测试截图。解压 ZIP 文件。
3. 运行 **`re-teledrive-native.exe`**。在「我的云盘」（My Drive）中通过「新建」（New）导入一个小的测试文件夹，然后试着搜索其中一个文件。在离线模式下，文件只会复制到本地配置目录，不会上传至 Telegram。

> [!IMPORTANT]
> Rust 重写版仍处于预览阶段。Telegram 模式需单独启用，默认只读。旧版配置不会自动迁移，请为重要文件保留独立副本。CI 构建产物有保存期限，不是稳定发行版。

## 如何选择版本？

| 平台 | 可用版本 |
| :--- | :--- |
| **Windows x64** | [原生便携预览版](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native)。界面基于 Win32/GDI，不依赖 Chromium 或 WebView2。 |
| **Android** | [通用调试版 APK 构建记录](https://github.com/saymonpolicity/RE-TeleDrive/actions/runs/50614275726)。此版本使用 Android 系统 WebView，并非 Google Play 发行版。 |
| **其他平台** | 请查看[原版 TeleDrive 的发行页面](https://github.com/senapati484/teledrive/releases)和它支持的平台。那里的安装包并非本项目的 Rust 重写版。 |

<details>
<summary><strong>源码、架构与功能进度</strong></summary>

- `main` 分支保留了原版 React/Tauri 客户端以供对照。Windows 原生版和共用的 Rust 模块位于 [`folio-native/native-rs`](https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs)。
- 切换客户端前，请参阅 [Win32 架构说明](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/ARCHITECTURE.md)和[功能对照表](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/NATIVE-PARITY.md)。原生预览版尚不支持应用锁或自动远程备份。
- [验证记录](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/VALIDATION.md)区分了离线测试和实际连接 Telegram 的操作。反馈问题时，请注明构建版本、Windows 版本和复现步骤，不要附上账号信息或私人文件名。

</details>

## 致谢与许可

基于 [senapati484 及其贡献者](https://github.com/senapati484/teledrive/graphs/contributors)开发的 [TeleDrive](https://github.com/senapati484/teledrive)。RE-TeleDrive 图标由 Saymon 创作。采用 [GNU GPL v3](LICENSE) 许可；其他声明随构建包提供。本项目与 Telegram 无隶属关系。
