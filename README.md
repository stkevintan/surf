# Surf

A desktop MIDI studio written in Rust with [GPUI](https://www.gpui.rs/). Play a MIDI keyboard and watch the notes on a piano visualizer, open MIDI files and watch them fall onto the keys, record what you play, and render it to WAV with the built-in piano or your own VST3 / VST2 instruments, including Kontakt.

![Surf screenshot](docs/app.png)

## Features

- **Live playing**: low-latency MIDI input with sustain pedal support. The computer keyboard works as a piano too.
- **Playback**: open `.mid` files, with play / pause / seek / loop.
- **Recording**: capture a take and export it as a Standard MIDI File.
- **Instruments**: in-process General MIDI SoundFont 2 (`.sf2`) synthesizer with all 128 GM instruments and Channel 10 drum kits (automatically downloads Signal's verified `A320U.sf2` bank on demand, with a zero-setup built-in piano fallback), per-track custom `.sf2` banks, plus out-of-process VST3 and VST2 hosting so a crashing plugin can't take the app down.
- **Export**: type-1 MIDI files (with tempo curves and GM program/bank mapping), 24-bit / 48 kHz WAV, SeeMusic-style concert-stage PNG snapshots, and deterministic 16:9 / 9:16 H.264 MP4 videos (via `surf-visual` + `ffmpeg`, muxed with Surf's multi-stem WAV audio).
- **Runs without an audio device**: the timeline and visuals keep working, which is handy over remote desktop or in CI.

> **Status:** early development. Runs on Windows 10/11 and macOS (Apple silicon). Plugin hosting is tested with real instruments on Windows, and on macOS with Kontakt 8 (VST3, including its editor) and VST2 test plugins. VST2 editors only open on Windows so far, and Linux is not tested yet. Multi-track editing works, with an instrument per track, and several tracks can share one Kontakt on different MIDI channels. See the [UI design](docs/design/README.md) and the [roadmap](docs/architecture.md#roadmap-mapping).

## Get started

### Requirements

- Rust stable (tested with 1.94 on Windows and 1.98 on macOS)
- Windows: Visual Studio Build Tools with the MSVC toolchain and the Windows SDK
- macOS: the Xcode Command Line Tools (`xcode-select --install`); full Xcode is not needed
- Optional: a MIDI keyboard; VST3 / VST2 instruments

### Build and run

`cargo build` builds both binaries, `surf` (the app) and `surf-vst-host` (the plugin host), which must sit in the same folder. Then run the app:

```sh
cargo build
cargo run
```

On Windows, if the build can't find the MSVC headers, use the wrapper script. It loads the Visual Studio environment first:

```powershell
powershell -ExecutionPolicy Bypass -File tools/build.ps1 run
```

The first build downloads GPUI's dependency tree (500+ crates) and takes several minutes.

### Basic use

- Plug in a MIDI keyboard and play, or click the window and use `A W S E D F T G Y H U J K O L P ;`.
- `OPEN MIDI` loads a file; `DEMO` loads a short example. `Space` plays and pauses.
- `RECORD` captures a take; `EXPORT MIDI` / `EXPORT WAV` save it.
- `Rescan` lists installed VST plugins and SoundFonts (`.sf2`). Pick any of the 128 General MIDI instruments or Channel 10 drum kits under **General MIDI** in the Library, step programs in the Inspector, or click `Add SoundFont (.sf2)…` to load a custom `.sf2`.
- On first launch, Surf automatically downloads and SHA-256-verifies [Signal](https://github.com/ryohey/signal)'s **`A320U.sf2`** General MIDI SoundFont (~9.25 MiB, GNU GPL v2, downloaded as a separate user-data asset) into Surf's soundfonts folder. Set `SURF_AUTO_DOWNLOAD_SOUNDFONT=0` to disable automatic download, or pre-fetch it manually:

  ```powershell
  powershell -ExecutionPolicy Bypass -File tools/fetch-piano-sf2.ps1   # Windows
  sh tools/fetch-piano-sf2.sh                                           # macOS / Linux
  ```

Loading SoundFonts, plugins, saving plugin state, and the Kontakt workflow are covered in [docs/plugins.md](docs/plugins.md).

## Development

```sh
cargo test --workspace                        # unit, state-machine, and host E2E tests
cargo run --example render_demo -- out.wav    # render the demo with the built-in piano
cargo run --example vst_scan_list             # print what SCAN finds
```

The `examples/` folder also has probes for each step of plugin loading and audio transport. They are listed in [docs/troubleshooting.md](docs/troubleshooting.md#diagnostic-examples). For the full three-gate CI, real-machine (`surf-accept`), and pre-release acceptance workflow, see [docs/acceptance.md](docs/acceptance.md).

### Documentation

| Document | Contents |
|---|---|
| [docs/product.md](docs/product.md) | Product vision (piano creator studio), freemium/Pro model, AI & visual architecture, and phased roadmap |
| [docs/acceptance.md](docs/acceptance.md) | Three-gate acceptance process: CI, `surf-accept` real-machine runner, and pre-release manual checklist |
| [docs/architecture.md](docs/architecture.md) | System, module, and feature-level architecture, current and target |
| [docs/design/](docs/design/README.md) | UI design spec, design tokens, interactive prototype |
| [docs/plugins.md](docs/plugins.md) | Using VST instruments and Kontakt |
| [docs/troubleshooting.md](docs/troubleshooting.md) | Build problems, plugin crashes, logs, debug switches |
| [docs/vendor-patches.md](docs/vendor-patches.md) | Why `vendor/` exists and what each patch fixes |
| [docs/vst-kontakt-research.md](docs/vst-kontakt-research.md) | Background research on GPUI, VST3, and Kontakt (Chinese) |

### Repository layout

```
src/main.rs              the app binary
crates/
  surf-core/             musical data model: notes, tempo map, recording
  surf-midi/             live MIDI input (WinMM, CoreMIDI, ALSA) and MIDI files
  surf-audio/            audio engine, built-in piano, offline WAV render
  surf-visual/           wgpu concert-stage renderer (bloom, particles) & PNG/MP4 export
  surf-platform/         OS seams: shared memory, real-time threads, data dirs
  surf-plugin/           plugin host client, protocol, shared-memory rings, scan
  surf-ui/               GPUI interface
apps/surf-plugin-host/   the surf-vst-host binary, one plugin per process
apps/surf-accept/        Gate 2 real-machine acceptance runner (`surf-accept`)
vendor/                  patched forks of vst3-host and vst (see docs/vendor-patches.md)
examples/                smoke tests and diagnostic probes
```

Dependencies only point downward: `surf-ui` uses everything, `surf-core` uses nothing. See [docs/architecture.md](docs/architecture.md).

### Contributing

Issues and pull requests are welcome. Before opening a PR, run `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings`, and `cargo test --workspace --locked` (see [docs/acceptance.md](docs/acceptance.md) for Gate 2/3 guidance). For larger changes, check [docs/architecture.md](docs/architecture.md) first so new code lands in the right crate.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

The forks in `vendor/` keep their original MIT licenses: [`vst3-host`](https://github.com/HelgeSverre/rust-vst3-host) © Helge Sverre, and [`vst-rs`](https://github.com/RustAudio/vst-rs).

Kontakt, Native Instruments, and other product names are trademarks of their respective owners. Surf does not include or distribute any commercial plugin or sound library.
