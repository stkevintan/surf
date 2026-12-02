# Surf Acceptance Process

Surf uses a three-gate acceptance funnel so each layer checks only what it is best at, with minimal duplication between CI, automated hardware runs, and human sign-off.

| Gate | When | Environment | What it verifies | Pass criterion |
|---|---|---|---|---|
| **Gate 1 — Automated CI** | Every PR (standalone checks) and push to `main` / manual `workflow_dispatch` (adds packaged release archives) | GitHub Actions (`Linux`, `macOS`, `Windows`) | Format, Clippy, workspace unit & state-machine tests, real out-of-process `surf-vst-host` E2E (`.surf-test` backend), standalone `surf --self-check` on PRs; packaged-archive `surf --self-check` on `main` / `workflow_dispatch` | All required CI checks green |
| **Gate 2 — Real-Machine Automation** | Before releases and after UI, audio/MIDI, plugin-host, or packaging changes | Developer workstation with real GPU, audio/MIDI stack, and real VST3/VST2 plugins (`apps/surf-accept`) | `surf --version` / `--self-check`, OS audio & MIDI survey, 6 GPUI view launches + native window screenshots + clean exit, real-plugin scan/load/live SHM/editor/state round-trip/WAV render/multi-track `Session` sharing & crash recovery | `surf-accept` exits `0` (`Gate 2 PASS`) + visual sanity check of `screenshots/*.png` |
| **Gate 3 — Human Experience Sign-Off** | Before cutting a release (5–10 minutes) | Target release OS(es) with physical hardware (audio output, optional MIDI keyboard, real plugin) | Subjective & physical-hardware flows machines cannot judge: live MIDI/sustain feel, audio hot-plug recovery, editing during playback, high-DPI plugin editor UX, unsaved-change prompts, audio listening check, clean-folder launch | All 8 checklist items below checked off |

---

## Gate 1 — Automated PR & Packaging Gate

Gate 1 runs automatically in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) on Linux (`ubuntu-24.04`), macOS (`macos-15`), and Windows (`windows-2025`).

Run the same checks locally before opening a PR:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings
cargo test --workspace --locked
```

What Gate 1 covers:
- **Unit & state-machine tests** across `surf-core`, `surf-midi`, `surf-audio`, `surf-visual` (GPU/CPU stage rendering, deterministic particles, PNG & streaming MP4 export), `surf-platform`, `surf-plugin`, `surf-ui` (including headless GPUI editor tests), and `surf-accept`.
- **Real out-of-process host E2E** (`apps/surf-plugin-host/tests/host_e2e.rs` and `session_e2e.rs`): spawns the real `surf-vst-host` binary with the opt-in `.surf-test` backend (`SURF_ALLOW_TEST_PLUGIN=1`) to verify OS shared memory, stdout-to-stderr isolation, binary state save/reload and startup `--state`, multi-channel CC 7 offline WAV renders, unprompted editor dismissal, helper crash detection, and `Session` fallback to the built-in piano.
- **Standalone & release archive smoke checks**: on every PR, `build-test` copies `surf` + `surf-vst-host` outside `target/` and verifies `surf --version` and `surf --self-check` with sibling helper discovery. On pushes to `main` and manual `workflow_dispatch` runs (skipped on ordinary PRs), the `release` job additionally builds and extracts the finished `.zip` / `.tar.gz` release archives and runs the same smoke check against them — trigger `workflow_dispatch` manually when a PR changes packaging.

---

## Gate 2 — Real-Machine Acceptance (`surf-accept`)

`apps/surf-accept` is excluded from Cargo's default release members so end-user archives stay lean. Build all three binaries together:

```sh
cargo build --release --locked -p surf -p surf-plugin-host -p surf-accept
```

### Running `surf-accept`

**Windows (PowerShell) with a real plugin (e.g. Kontakt 8):**

```powershell
# With a saved patch state (verifies non-silent live & WAV audio):
.\target\release\surf-accept.exe `
  --out acceptance-out `
  --plugin "C:\Program Files\Common Files\VST3\Kontakt 8.vst3" `
  --state path\to\patch.vststate

# Without a saved state on an empty sampler rack (allows 0% audio peak):
.\target\release\surf-accept.exe `
  --out acceptance-out `
  --plugin "C:\Program Files\Common Files\VST3\Kontakt 8.vst3" `
  --allow-silence
```

**macOS / Linux:**

```sh
./target/release/surf-accept \
  --out acceptance-out \
  --plugin "/Library/Audio/Plug-Ins/VST3/Kontakt 8.vst3" \
  --allow-silence
```

**Useful options:**
- `--surf-bin <PATH>`: test a packaged `surf` binary from an extracted release archive (Stage 3 automatically pins `surf-vst-host` beside `--surf-bin`).
- `--skip-ui`: skip Stage 2 window capture on headless / Wayland-only machines.
- `--ui-views <LIST>`: subset of `SURF_UI` presets (default: `tracks,perform,mixer,events,library,duet`).
- `--settle-ms <MS>`: wait after window appearance before screenshot capture (default: `1200`).
- `--skip-plugin`: run only Stage 1 and Stage 2.
- `--scan-dir <DIR>`: add custom plugin roots to the scan check (repeatable).
- `--no-editor`: skip opening the plugin's native editor window.
- `--load-timeout-secs <SEC>`: timeout for each VST helper load handshake (default: `240`).

### Reviewing Gate 2 artifacts

`surf-accept` writes `report.md`, `report.json`, `screenshots/*.png`, and `wav/*.wav` into `--out`.

Before signing off Gate 2:
1. Confirm exit code `0` (`Gate 2 PASS` in `report.md`) and review any `SKIP` rows (e.g. no `--plugin` passed or Wayland/missing X11 capture tool on Linux).
2. Open the 6 screenshots in `screenshots/` (`tracks`, `perform`, `mixer`, `events`, `library`, `duet`) and confirm:
   - No blank panes, clipped headers, overlapping text, or broken contrast.
   - Piano keyboard keys, playhead, and inspector/mixer strips align cleanly.

---

## Gate 3 — Pre-Release Human Experience Checklist

Complete these **8 checks** (5–10 minutes) on the target release build before publishing a release. Items already verified automatically by Gate 1 or Gate 2 are intentionally omitted.

- [ ] **1. Live MIDI keyboard & sustain pedal feel**
  Connect a MIDI keyboard — or, on a machine without one, enable Musical Typing first (`Ctrl+K` / `⌘K` or menu **Musical Typing**) and use `A W S E D F T G Y H U J K O L P ;` with `Tab` for sustain. Play chords and hold/release CC 64 sustain pedal in `Perform` view.
  *Pass:* responsive latency, smooth pedal sustain/release, no stuck notes, falling notes align with keys.

- [ ] **2. Audio output hot-plug / device switch recovery**
  Start Demo playback, then unplug headphones / USB audio interface or switch the OS default output device; restore a device supporting the engine's sample rate, then press Play (`Space`) to resume.
  *Pass:* status bar reports reroute or device loss clearly and UI stays responsive; on full device loss, playback intentionally pauses on the silent clock until a compatible device returns and reports recovered, after which resuming Play produces clean audible output. (If the returning device runs at an incompatible sample rate, verify the status bar reports the sample-rate mismatch cleanly instead of freezing or crashing.)

- [ ] **3. Live editing during playback**
  While playing back a multi-note sequence, drag notes in Piano Roll, move/split/resize regions in Tracks, and press Undo (`Ctrl+Z` / `⌘Z`) and Redo.
  *Pass:* sounding notes update immediately without clicks/hangs/stuck voices, and one drag gesture undoes in one step.

- [ ] **4. Real plugin native editor & high-DPI interaction**
  Open a real plugin (e.g. Kontakt 8) from the Library, open its native editor on your normal display scaling (100% / 150% / 200% or Retina), load an instrument patch, move/resize the editor window, and close it via its native titlebar close button (`×`).
  *Pass:* editor renders crisply and accepts clicks, Surf UI stays responsive while loading/saving, closing via `×` updates Surf's state, and clicking the editor button reopens it cleanly.

- [ ] **5. Plugin state & `.surf` project round-trip**
  With a real instrument loaded and tweaked inside the plugin editor, save the project as a `.surf` file, quit Surf, reopen Surf, and open that `.surf` file; also test undoing/redoing an instrument switch.
  *Pass:* tracks, notes, and the exact plugin patch/sound restore cleanly.

- [ ] **6. Unsaved-changes close & open guard**
  Edit a note or plugin state so the project becomes dirty (window title / macOS edited dot reflects dirty state), then try to open another file or close the window.
  *Pass:* Save / Don't Save / Cancel prompt appears; Cancel keeps the session open, and Save writes the project (including async plugin state) before proceeding.

- [ ] **7. Exported WAV & MIDI listening check**
  Export both `.wav` and `.mid` from a project (at least one built-in piano track and, if available, one real plugin track). Play the `.wav` in an external audio player and re-import the `.mid` into Surf.
  *Pass:* WAV sounds clean with natural stereo balance, clean decay within the fixed 3 s render tail (use a test patch whose release fits within 3 s), no clicks/clipping/timing drift; re-imported `.mid` preserves tempo, notes, and MIDI-channel grouping (note that SMF import groups notes by MIDI channel, so tracks sharing a channel legitimately merge).

- [ ] **8. Clean-folder packaged release launch**
  Extract the built release archive (`.zip` on Windows, `.tar.gz` on macOS/Linux) into a fresh folder outside the repository. On Windows, launch `surf.exe` directly by double-clicking (no terminal); on macOS/Linux (where archives ship bare `surf` and `surf-vst-host` binaries without a `.app` bundle or `.desktop` entry), run `./surf` from the extracted folder (clearing quarantine on downloaded macOS archives first with `xattr -d com.apple.quarantine surf surf-vst-host` if Gatekeeper prompts). Open Demo and run `SCAN`.
  *Pass:* app starts without missing-DLL/helper errors, finds installed plugins, and produces no `surf-vst-host-panic.log` or unexpected error dialogs.

---

## Release Sign-Off Template

Copy this block into the release tracking issue (see [`.github/ISSUE_TEMPLATE/release-acceptance.md`](../.github/ISSUE_TEMPLATE/release-acceptance.md)) or release notes:

```markdown
### Acceptance Sign-Off — `<version / commit>`

- **Tester:** `@handle`
- **Date:** `YYYY-MM-DD`
- **Machine:** `<OS version, CPU/GPU, display scaling>`
- **Hardware / Plugins:** `<audio interface, MIDI keyboard, VST3/VST2 plugin & version>`

#### Gates
- **Gate 1 (CI):** `<link to green CI workflow run>`
- **Gate 2 (`surf-accept`):** `<PASS X/Y (duration), screenshots reviewed>`
- **Gate 3 (Human Checklist):** `8/8 passed` (or list exceptions / known issues)

#### Verdict
- [ ] **GO** — Ready to publish release
- [ ] **NO-GO** — Blocked by: `<issue / PR links>`
```
