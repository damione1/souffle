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

Soufflé also transcribes a recording you already have. [Open or drop a WAV, M4A or MP3 file](https://usesouffle.app/docs/audio-files/): the speech model you dictate with reads it on your Mac, and the text goes to your history.

<p align="center">
  <img src="docs/demo/file.gif" width="820" alt="An audio file dropped on Soufflé: the progress runs, then its text opens in the history">
</p>

## Soufflé in 50 seconds 
https://github.com/user-attachments/assets/02a50e27-345a-42de-b2e5-2f27912c79d3

## Install

```bash
brew install --cask damione1/tap/souffle
```

Or download the signed `.dmg` from [Releases](https://github.com/damione1/souffle/releases/latest). Apple Silicon only.
## Documentation

On [usesouffle.app/docs](https://usesouffle.app/docs/), in ten languages:

- [Get started](https://usesouffle.app/docs/getting-started/): install, requirements, permissions, first run
- [Dictation](https://usesouffle.app/docs/dictation/) and [meetings](https://usesouffle.app/docs/meetings/)
- [Audio files](https://usesouffle.app/docs/audio-files/): transcribe a recording that you already have
- [Rewriting and styles](https://usesouffle.app/docs/rewriting/): a language model can correct a dictation before it is pasted, with a style for each app
- [Speech models](https://usesouffle.app/docs/models/)
- [Summaries and compaction](https://usesouffle.app/docs/summaries/) (experimental)
- [Privacy and data](https://usesouffle.app/docs/privacy-and-data/): network connections, data location and export
- [MCP server and command line](https://usesouffle.app/docs/mcp-and-command-line/)
- [Troubleshooting](https://usesouffle.app/docs/troubleshooting/) and [reporting a problem](https://usesouffle.app/docs/troubleshooting/#issues)
- [Architecture](https://usesouffle.app/docs/architecture/) and [contributing](https://usesouffle.app/docs/contributing/)

## Repository layout

| Path | Contents |
| --- | --- |
| `app/` | Rust workspace: the engine (`app/src`), the Slint interface (`app/souffle-slint`), the MCP server (`app/souffle-mcp`) and Swift helpers |
| `site/` | The website and its documentation (Eleventy, ten languages) |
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

Before changing the code, read [ARCHITECTURE.md](ARCHITECTURE.md) for the threads, the lock rule and the path from microphone to database, and [CONTRIBUTING.md](CONTRIBUTING.md) for the checks a pull request must pass.

## Community

[MaxSiominDev/souffle](https://github.com/MaxSiominDev/souffle) is the fork where the GigaAM-v4 engine for Russian and English was first written. The engine in Soufflé starts from that work.

## License

Copyright (c) 2026 Damien Goehrig. Released under the GNU General Public License v3.0 or later. See [LICENSE.md](LICENSE.md).
