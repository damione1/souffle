<div align="center">

<img src="docs/souffle-logo.svg" alt="Soufflé logo" width="120">

<h1>Soufflé</h1>

<p><strong>Private speech-to-text for macOS, local by default.</strong></p>

<p>
  Dictate into any app, transcribe meetings that tell your voice from everyone else's, and get<br>
  experimental on-device summaries with decisions and action items. No built-in cloud AI service, accounts or API keys.
</p>

<p>
  <img alt="License: GPL v3" src="https://img.shields.io/badge/License-GPLv3-blue.svg">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-native-B7410E?logo=rust&logoColor=white">
  <img alt="Slint" src="https://img.shields.io/badge/UI-Slint-2379F4">
  <img alt="macOS Apple Silicon" src="https://img.shields.io/badge/platform-macOS%20Apple%20Silicon-lightgrey">
</p>

<p>
  <a href="https://usesouffle.app"><strong>Website and documentation</strong></a> ·
  <a href="https://github.com/damione1/souffle/releases/latest">Download</a>
</p>

</div>

<p align="center">
  <img src="docs/demo/meeting.gif" width="820" alt="Live meeting transcription running fully on-device, separating Me from Them in real time">
</p>

## Install

```bash
brew install --cask damione1/tap/souffle
```

Or download the signed `.dmg` from [Releases](https://github.com/damione1/souffle/releases/latest). Apple Silicon only. Usage, settings, the CLI and the MCP server are documented on [usesouffle.app](https://usesouffle.app/docs/).

## Repository layout

| Path | Contents |
| --- | --- |
| `app/` | Rust workspace: the engine (`app/src`), the Slint interface (`app/souffle-slint`), the MCP server (`app/souffle-mcp`) and Swift helpers |
| `site/` | The website and its documentation (Eleventy, English and French) |
| `docs/` | Engineering notes, demo media and licenses |
| `scripts/` | Build, bundling and CI scripts |

## Build from source

Requires an Apple Silicon Mac, [Rust](https://rustup.rs/), the Xcode command-line tools and [cmake](https://cmake.org/).

```bash
git clone https://github.com/damione1/souffle.git
cd souffle
make nightly
```

`make nightly` builds and opens **Soufflé Nightly**, which has its own data and permissions and can run alongside the installed app. See the [CI policy](docs/engineering/ci.md) for what runs on pull requests.

## Community

[MaxSiominDev/souffle](https://github.com/MaxSiominDev/souffle) is a fork that adds GigaAM-v4, a streaming speech model tuned for Russian.

## License

Copyright (c) 2026 Damien Goehrig. Released under the GNU General Public License v3.0 or later. See [LICENSE.md](LICENSE.md).
