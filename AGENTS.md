# AGENTS.md — Trash Amp

An album-focused Rust music player with a Slint/Skia UI (`amp-ui`, Slint 1.19) over headless library, audio, and application crates. Primary desktop targets are macOS (Apple Silicon, macOS 15+) and Linux (`.deb`, glibc 2.35+), with an in-progress iOS/iPadOS host (`trash-amp-ios`).

## Workspace Layout & Crate Boundaries

Respect strict layer boundaries when adding or refactoring code (mechanically checked by `scripts/test_workspace_boundaries.py`):

- `crates/amp-core` — Pure domain types (`ItemId`, `MediaAccess`, `Track`, `Album`, `Library`, `Preferences`) and provider-independent search/browse indexing (`amp_core::browse`). **No Slint, SQLite, filesystem, or OS APIs.**
- `crates/amp-library` — Local filesystem scanning, tag reading (`lofty`), CUE/redumper metadata, MusicBrainz/AcoustID matching, and local SQLite persistence (`Store`).
- `crates/amp-audio` — Streaming PCM pipeline (`junk-libs-*`, including Opus/FLAC/MP3/WAV/CUE/redumper), CPAL output, resampling, and DSP (`bs2b` crossfeed). **No Slint or UI dependencies.**
- `crates/amp-app` — Headless `PlaybackService` and `CatalogService`. Owns queue policy, source selection, generation fencing, and download admission behind an `Engine` trait. **No Slint, Souvlaki, or OS UI/media frameworks.**
- `crates/amp-collector` — Collector server client, Keychain/Secret Service/Windows credentials, SQLite snapshots, artwork, and download/playlist persistence. **No UI dependencies.**
- `crates/amp-apple-library` — macOS/iOS native Music library enumeration, authorization, and `AVFoundation` asset access. Keep Apple FFI isolated here.
- `crates/amp-media` — Native OS media-session adapter (`souvlaki`) routing system transport commands to `amp-app` via a host-supplied dispatcher. **No Slint dependency.**
- `crates/amp-ui` — Shared Slint UI (`ui/*.slint`) and presentation adapter. Reads snapshots and dispatches commands; should not own durable catalog/preference state.
- `crates/amp-desktop` (`trash-amp`) / `crates/amp-ios` (`trash-amp-ios`) — Platform launchers, native dialogs, file drops, and OS lifecycle/credentials wiring.

## Non-Negotiable Invariants

1. **Real-time audio callback (`amp-audio`):** Never allocate, lock a mutex, perform I/O, or send blocking messages inside `output::render`. Communicate via atomics (`Shared`, `ClockGuard`) and bounded `rtrb` ring buffers.
2. **Generation & revision fencing (`amp-app`):** Async catalog scans, metadata enrichment, and remote source loads must be fenced with `Generation` / request tickets so stale completions or late callbacks cannot overwrite newer selections or reviewed album matches.
3. **Media access abstraction (`amp-core`):** Never assume every `Track` has a local `PathBuf` or is seekable; handle `MediaAccess` variants (`File`, `DiscTrack`, `RedumperTrack`, `Managed`) and `Availability` states explicitly.
4. **Unsafe code:** Keep `unsafe` strictly confined to OS/FFI boundaries (`amp-apple-library`, `amp-audio/src/ios_session.rs`, `amp-ios`, and `statfs` mount checks in `amp-library/src/coverage.rs`).
5. **Single `junk-libs` revision & vendored `winit`:** All `junk-libs-*` entries in root `Cargo.toml` must share one git `rev` (verified by `test_workspace_boundaries.py`). Do not modify `vendor/winit` unless updating the documented `winit#4703` iOS resume backport.

## Verification Commands

Run the same checks enforced by `.github/workflows/macos-alpha.yml` (macOS + Linux `.deb` + iOS simulator):

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 -m unittest discover -s scripts -p 'test_*.py'
```

For iOS simulator compilation checks (macOS with Xcode SDK):

```sh
SDKROOT="$(xcrun --sdk iphonesimulator --show-sdk-path)" \
  cargo check --locked -p trash-amp-ios --target aarch64-apple-ios-sim --all-targets
```

> **Note on sandboxed environments:** `amp-apple-library`'s `AVFoundation` decode test and `amp-collector`'s `real_server` integration test require host media services / local socket binding and will fail inside a restricted sandbox.

## Visual QA & Development Flags

Test UI changes using the real Slint renderer (never a separate mockup). Useful `trash-amp` flags (implemented in `crates/amp-ui/src/cli.rs`):

- `--demo` — Load 2,000 generated albums (no audio).
- `--library PATH` — Scan a specific folder on launch.
- `--size WxH` and `--text-scale N` — Test responsive desktop/narrow/phone layouts and dynamic type (`1.0`–`2.0`).
- `--color-mode light|dark`, `--oled`, `--settings`, `--browse-artists`, `--search QUERY`, `--select-first` — Jump directly to UI states.
- `--snapshot OUT.png` — Render the window, save a PNG after 1 s, and exit.
- `TRASH_AMP_DATA_DIR=/tmp/trash-amp-dev` — Isolate the SQLite cache during development.

To build and launch the macOS `.app` bundle locally:

```sh
./scripts/bundle-macos.sh --debug --open
```

## Coding & Hygiene Conventions

- **Keep files modular:** Avoid appending large features or inline test suites to already-large files (`amp-ui/src/lib.rs`, `amp-ui/src/collector.rs`, `amp-collector/src/lib.rs`, `amp-app/src/catalog.rs`). Put new test suites in `tests.rs` submodules or `tests/` integration files.
- **Slint UI:** Keep `crates/amp-ui/ui/player.slint` decomposed into focused subcomponents (`home-view.slint`, `lists-view.slint`, `list-items.slint`, `settings-view.slint`, `playback-dock.slint`, `album-matching-dialog.slint`) and use typed Slint `enum`s in `types.slint` / `browser-item.slint` instead of magic `int` discriminants. Preserve accessibility labels (`accessible-role`, `accessible-label`), `text-scale` multipliers, `safe-area-insets`, and `reduced-motion` support.
- **Docs:** Update `docs/architecture.md` or `docs/application-service.md` when changing crate boundaries or async contracts. Avoid bloating `docs/validation.md` with redundant logs.
