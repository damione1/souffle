# Contributing

Thanks for looking at Soufflé. This page covers how to build the app, the checks a change must pass, and how changes reach a release. Read [ARCHITECTURE.md](ARCHITECTURE.md) first if you are going to touch the audio, pipeline or state code.

Bugs and feature requests go in [issues](https://github.com/damione1/souffle/issues), which have a template for each.

## Requirements

- An Apple Silicon Mac. There is no Intel, Windows or Linux build: inference runs on Metal, system audio uses CoreAudio process taps, and the bundled ONNX Runtime library is an arm64 build.
- [Rust](https://rustup.rs/) stable (`rust-toolchain.toml` installs `rustfmt` and `clippy`), the Xcode command-line tools, and [cmake](https://cmake.org/) (`brew install cmake`).
- For the translation check: GNU gettext (`brew install gettext`) and `slint-tr-extractor` at the same version as the `slint` crate in `app/Cargo.lock`:

```bash
cargo install slint-tr-extractor --version <slint version from app/Cargo.lock> --locked
```

## Build and run

```bash
git clone https://github.com/damione1/souffle.git
cd souffle
make nightly
```

`make nightly` builds and opens **Soufflé Nightly**, a debug build with its own bundle identifier, data folder and permissions, so it runs next to an installed Soufflé. `make nightly-fresh` wipes the Nightly data and permissions first, to replay the first-run setup. `./scripts/bundle-macos.sh` builds a release bundle.

The Cargo workspace is in `app/`, so cargo commands take `--manifest-path app/Cargo.toml` from the repository root.

## Checks before a pull request

Run these from the repository root. They are the local equivalent of the full native CI job:

```bash
./scripts/build-mcp-sidecar.test.sh
cargo fmt --manifest-path app/Cargo.toml --all -- --check
cargo clippy --locked --manifest-path app/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --locked --manifest-path app/Cargo.toml --workspace
./scripts/check_slint_translations.sh
```

The full workspace test run is long. While iterating, test the crate you changed (`-p souffle`, `-p souffle-slint`, `-p souffle-mcp`, `-p souffle-schema`), then run the whole suite once before opening the pull request.

If you change a table or column the MCP sidecar reads, run the contract test as well: `cargo test --manifest-path app/Cargo.toml --test mcp_sidecar_contract`.

Pull requests into `develop` only run the quick Linux checks (formatting and the portable crates). The full native build and tests run when `develop` is promoted to `master`, so a green pull request does not replace the local checks above. [docs/engineering/ci.md](docs/engineering/ci.md) describes what runs where.

## Conventions

- **Branches.** Branch from `develop` and open the pull request against `develop`. `master` only receives promotions of a validated `develop`.
- **Commits.** [Conventional commits](https://www.conventionalcommits.org/), with a scope when it helps: `fix(meeting): ...`, `feat(calendar): ...`, `docs: ...`.
- **Interface text.** Every user-visible string in a `.slint` file goes through `@tr(...)`, with the French text as the source, and needs an entry in `app/souffle-slint/lang/<code>/LC_MESSAGES/souffle-slint.po` for each of the ten languages: en, fr, de, es, it, pt-BR, nl, pl, uk, ru. A text with a count uses the plural form `@tr("{n} réunion" | "{n} réunions" % count)`, never a comparison with 1: Polish, Ukrainian and Russian have three forms. Text that Rust shows itself (menu bar, recording pill, notifications) is a field of `NativeStrings` in `app/src/i18n/`, one file per language, and a missing one does not compile. The website names an interface element exactly as the app does.
- **Translation check.** `./scripts/check_slint_translations.sh` checks every language, or only those given as arguments (`./scripts/check_slint_translations.sh de pt-BR`). It fails on a missing text or plural form, a changed placeholder and a text left in French or English. A word that really is spelled the same goes in `scripts/slint_translation_exceptions/<code>.txt`.
- **Exhaustive matches.** The workspace denies `clippy::wildcard_enum_match_arm`: match every variant instead of using `_ =>`. A site where the fallback really is the meaning carries a commented `#[allow]`.
- **Locks and windows.** Never touch a window or AppKit while holding an `AppState` mutex. See [the lock invariant](ARCHITECTURE.md#the-lock-invariant).

## Releases

Releases are cut by the maintainer. The release notes are the message of an annotated version tag: the Release workflow reads the annotation and uses it as the GitHub release body, and falls back to notes generated from merged pull requests when the message is empty.

```bash
git tag -a --cleanup=verbatim vX.Y.Z -F release-notes.md
git push origin vX.Y.Z
```

The workflow builds, signs and notarizes the app and leaves a draft release to check before publishing. [docs/engineering/ci.md](docs/engineering/ci.md#publishing-a-release) has the full checklist.

## License

Soufflé is released under the GNU General Public License v3.0 or later. See [LICENSE.md](LICENSE.md).
