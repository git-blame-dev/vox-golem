# 🎙️ Vox Golem

[![Linux CI](https://github.com/git-blame-dev/vox-golem/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/git-blame-dev/vox-golem/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/git-blame-dev/vox-golem?label=release&logo=github&logoColor=white)](https://github.com/git-blame-dev/vox-golem/releases/latest)

Dictate a prompt on Linux or Windows with local transcription, or continue an Android conversation on your Wear OS watch. Replies from either device stay in the same conversation.

![Vox Golem desktop chat interface](docs/assets/demo.gif)

## ✨ Features

- **Desktop:** speak after a wake word or type a prompt. Transcription runs locally. Choose local `llama.cpp`, Custom, or OpenCode for responses, and an external Neural TTS service for spoken replies.
- **Phone and watch:** continue a conversation on either device. If you reply from both devices before they sync, each branch remains available. Both can send Custom GPT requests directly. Wear can also use Gemini Nano or a separately provisioned Agy CLI through a compatible paired phone.
- **Voice on the go:** use **Vox Ask** for one spoken turn or **Vox Talk** for a continuing conversation. Record a separate voice note on Wear and export it from the phone.

## 🏗️ Architecture

```text
Desktop / Android phone                 Wear OS
React + Tauri                           Kotlin / Compose
       |                                      |
       +---------- native adapters -----------+
                          |
                 Shared Rust domain
          conversation / speech / provider tools
                          |
       local runtimes / remote providers / platform SDKs
```

Desktop and phone share a [React and Tauri interface](frontend/app/). Wear uses native Kotlin/Compose. The [Rust core](crates/core/) owns conversation rules and provider tools, while native adapters handle audio, permissions, and storage.

Phone and watch store completed turns in app-private SQLite. A device acknowledges a synced record after committing it locally. Drafts stay on their originating device, and desktop history stays separate. See the [platform matrix](docs/technical-guide.md#platform-boundaries) for provider and speech support.

## 🚀 Getting Started

### Download

- **Desktop:** get the Linux AppImage or ZIP for Ubuntu 24.04 x86_64, or the Windows 11 x64 installer, from the [latest desktop release](https://github.com/git-blame-dev/vox-golem/releases/latest). Desktop updates install when the app is idle. The updater verifies its own signatures. The Windows installer lacks an Authenticode signature and may trigger SmartScreen. [Updater guide](docs/technical-guide.md#signed-application-updates)
- **Android:** choose the newest **VoxGolem vYYYY.M.D-N · Android** release for the signed ARM64 phone APK. [Update your Obtainium filter](docs/technical-guide.md#obtainium). [Phone releases](https://github.com/git-blame-dev/vox-golem/releases)
- **Wear OS:** build the watch app using the [Wear guide](apps/wear/README.md).

For Custom GPT, select **Settings → Account and connections → Continue with ChatGPT** on desktop or phone. The paired phone supplies short-lived access to Wear. OpenCode uses its own login.

### Build from source

On Ubuntu 24.04 or WSL2/WSLg, install Bun 1.3.9, Rust 1.95.0, Tauri CLI 2.11.1, and the [native prerequisites](docs/technical-guide.md#wsl2wslg-setup). From the repository root:

```bash
make test      # Install locked frontend dependencies and run frontend and Rust checks
make app       # Launch the native Linux app
make app-dev   # Alternatively, preview the UI with a simulated runtime
```

For desktop voice or local inference, copy [config.example.toml](config.example.toml) to `${XDG_CONFIG_HOME:-$HOME/.config}/voxgolem/config.toml` on Linux or `%APPDATA%\VoxGolem\config.toml` on Windows. Relative asset paths resolve beside that file. Local model profiles also need model/runtime files and a non-empty `SOUL.md` beside the config. [Desktop speech setup](docs/technical-guide.md#desktop-speech)

## ✅ Testing and platform limits

After the [mobile build setup](docs/technical-guide.md#android-and-wear-builds), run `make android-assistant-test`, `make android-capture-test`, or `make wear-test`. The [benchmark guide](tools/benchmark/README.md) covers offline checks and live measurements. Microphones, audible playback, and phone/watch handoff require testing on the target devices.

Desktop transcription runs locally. Remote providers and web tools use network services, and Wear Data Layer may route through Google servers. Mobile speech recognition depends on installed language support and can use network processing when fallback is enabled.
