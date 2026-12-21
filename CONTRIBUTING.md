# Contributing to RE-TeleDrive

RE-TeleDrive is an open-source Rust rewrite of [TeleDrive](https://github.com/senapati484/teledrive), focused on the native Windows x64 app. Thanks for helping improve it.

## Get the code

You’ll need Git, PowerShell, [Rustup](https://rustup.rs/), and Visual Studio Build Tools with **Desktop development with C++** (the x64 MSVC toolchain and a Windows SDK). The native app does not require Node.js or WebView2.

```powershell
git clone --branch folio-native https://github.com/saymonpolicity/RE-TeleDrive.git
Set-Location RE-TeleDrive
git switch -c fix/your-change
```

Open native code PRs against `folio-native` while it is the active branch. For changes to the repository’s top-level documentation only, start from `main` instead. When you’re ready to share changes, push your branch to your fork and open a [pull request](https://github.com/saymonpolicity/RE-TeleDrive/pulls) against the appropriate base.

## Build and test on Windows

Run these commands from the repository root. The toolchain and target match the [native Windows workflow](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/.github/workflows/re-teledrive-windows-native.yml). Run the native tests in an interactive Windows session: they run one at a time because some share GUI focus.

```powershell
$env:RUSTUP_TOOLCHAIN = '1.100.1-x86_64-pc-windows-msvc'
rustup toolchain install $env:RUSTUP_TOOLCHAIN --profile minimal
$target = 'x86_64-pc-windows-msvc'
$manifest = 'native-rs/windows-native/Cargo.toml'
$env:CARGO_TARGET_DIR = Join-Path $env:TEMP 're-teledrive-native-build'

cargo test --locked --manifest-path native-rs/Cargo.toml -p re-teledrive --target $target --lib native_folder::tests
cargo test --locked --manifest-path $manifest -p re-teledrive-native --target $target -- --test-threads=1
cargo build --locked --release --manifest-path $manifest -p re-teledrive-native --bin re-teledrive-native --target $target
```

To try the binary without touching your regular profile or signing in to Telegram, use a new local profile:

```powershell
$exe = Join-Path $env:CARGO_TARGET_DIR "$target/release/re-teledrive-native.exe"
$profile = Join-Path $env:LOCALAPPDATA ('RE-TeleDrive-test-' + [guid]::NewGuid().ToString('N'))
& $exe --offline --profile $profile
```

For an optional automated GUI smoke test and binary checks, see [Native Windows CI](https://github.com/saymonpolicity/RE-TeleDrive/blob/folio-native/native-rs/windows-native/CI.md). Use disposable local profiles and sample files. No Telegram credentials are needed; these checks do not validate a live Telegram session.

## Share feedback or open a pull request

- For bugs, include the build or commit, Windows version, steps to reproduce, and what happened versus what you expected. For display or scrolling bugs, include the display scale and refresh rate. If the fork’s issue tracker is unavailable, use a pull request for proposed fixes. For problems reproduced in the original client, use its [issue tracker](https://github.com/senapati484/teledrive/issues).
- Keep each pull request focused. Say what changed, how you tested it, and what you couldn’t verify. For UI changes, attach before/after images with sample data and check both themes, resizing, and keyboard navigation.
- Don’t include login codes, API keys, Telegram sessions, private filenames or unredacted logs in public reports. Report security issues privately, not in a public issue or pull request.

RE-TeleDrive is distributed under the [GNU GPL v3](LICENSE). Retain upstream credits and applicable notices when contributing code or artwork. See the [code of conduct](CODE_OF_CONDUCT.md) for community expectations.
