<p align="center"><img src="docs/assets/re-teledrive-mark.png" width="96" height="96" alt="RE-TeleDrive"></p>
<h1 align="center">RE-TeleDrive</h1>
<p align="center">Файловый менеджер для вашего канала в Telegram. Новая версия на Rust.</p>
<p align="center"><a href="README.md">English</a> · <strong>Русский</strong> · <a href="README.zh-CN.md">简体中文</a></p>

[![Статус сборки Windows x64](https://github.com/saymonpolicity/RE-TeleDrive/workflows/RE-TeleDrive%20native%20Windows%20x64/badge.svg?branch=folio-native)](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native) · [Сборки](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native) · [Исходный код](https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs) · [GPL-3.0](LICENSE)

Папки, поиск и предпросмотр помогают находить файлы без прокрутки истории канала. Начать можно с локального хранилища: для него не нужны ни аккаунт Telegram, ни интернет.

## Быстрый старт на Windows

1. Войдите в GitHub, откройте [сборки для Windows x64](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native) и выберите успешный запуск из ветки `folio-native`.
2. В разделе **Artifacts** скачайте `RE-TeleDrive-Windows-x64-native-…`, а не кадры визуального теста. Распакуйте ZIP.
3. Запустите **`re-teledrive-native.exe`**. Откройте **Мой диск → Создать**, импортируйте небольшую тестовую папку и найдите один из её файлов через поиск. В офлайн-режиме файлы копируются в локальный профиль, а не загружаются в Telegram.

> [!IMPORTANT]
> Версия на Rust ещё в разработке. Режим Telegram включается отдельно и по умолчанию работает только для чтения. Старые профили автоматически не переносятся. Храните отдельные копии важных файлов. У архивов из CI ограничен срок хранения; это не стабильные релизы.

## Какую сборку выбрать?

| Платформа | Что доступно |
| :--- | :--- |
| **Windows x64** | [Портативная нативная версия](https://github.com/saymonpolicity/RE-TeleDrive/actions/workflows/re-teledrive-windows-native.yml?query=branch%3Afolio-native). Интерфейс работает на Win32/GDI, без Chromium и WebView2. |
| **Android** | [Сборка универсального отладочного APK](https://github.com/saymonpolicity/RE-TeleDrive/actions/runs/50614275726). Это отдельная версия на системном Android WebView, а не релиз из Google Play. |
| **Другие платформы** | Оригинальный клиент и список его платформ есть в [релизах TeleDrive](https://github.com/senapati484/teledrive/releases). Это не сборки Rust-версии. |

<details>
<summary><strong>Исходный код, архитектура и готовность функций</strong></summary>

- В `main` оставлен исходный клиент на React/Tauri для сравнения. Нативная версия для Windows и общие Rust-пакеты находятся в [`folio-native/native-rs`](https://github.com/saymonpolicity/RE-TeleDrive/tree/folio-native/native-rs).
- Перед переходом ознакомьтесь с [руководством для Windows](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/START-RU.md), [архитектурой Win32](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/ARCHITECTURE.md) и [списком перенесённых функций](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/NATIVE-PARITY.md). Блокировка приложения и автоматическое облачное резервное копирование в нативной версии пока недоступны.
- В [описании проверок](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/VALIDATION.md) разделены офлайн-тесты и работа с Telegram. Если сообщаете об ошибке, укажите сборку, версию Windows и шаги для воспроизведения. Не прикладывайте данные аккаунта и имена личных файлов.

</details>

## Авторы и лицензия

В основе проекта — [TeleDrive](https://github.com/senapati484/teledrive) от [senapati484 и участников проекта](https://github.com/senapati484/teledrive/graphs/contributors). Иконку RE-TeleDrive создал Saymon. Лицензия — [GNU GPL v3](LICENSE); дополнительные уведомления входят в сборки. Проект не связан с Telegram.
