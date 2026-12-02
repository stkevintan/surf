---
name: Release Acceptance Checklist
about: Track Gate 1, Gate 2, and Gate 3 sign-off before publishing a Surf release
title: "Release Acceptance: vX.Y.Z"
labels: []
---

## Release Candidate

- **Target version:** `vX.Y.Z`
- **Commit SHA:** ``
- **Release CI run:** ``
- **See runbook:** [`docs/acceptance.md`](https://github.com/stkevintan/surf/blob/main/docs/acceptance.md)

---

## Gate 1 — Automated CI & Packaged Smoke

- [ ] `fmt + clippy` green
- [ ] `Linux`, `macOS`, `Windows` build + unit + `host_e2e` / `session_e2e` + standalone `--self-check` green
- [ ] `Release Linux`, `Release macOS`, `Release Windows` archives built and passed extracted-archive `--self-check`

---

## Gate 2 — Real-Machine Automation (`surf-accept`)

Run `surf-accept` against the extracted release archive (`--surf-bin <extracted>/surf`) on each target release OS and review `screenshots/*.png`:

- [ ] **Windows:** `PASS ___ / ___` — machine / GPU / plugin:
- [ ] **macOS:** `PASS ___ / ___` — machine / GPU / plugin:
- [ ] **Linux (if applicable):** `PASS ___ / ___` — machine / GPU / plugin:
- [ ] Visually inspected all 6 view screenshots (`tracks`, `perform`, `mixer`, `events`, `library`, `duet`) for layout/contrast issues

---

## Gate 3 — Human Experience Sign-Off (5–10 min)

Check off each item from [`docs/acceptance.md`](https://github.com/stkevintan/surf/blob/main/docs/acceptance.md#gate-3--pre-release-human-experience-checklist):

- [ ] **1. Live MIDI keyboard & sustain pedal feel** — low latency, sustain pedal holds/releases cleanly, no stuck notes, falling notes align
- [ ] **2. Audio output hot-plug / device switch recovery** — unplug/switch device mid-playback, status bar updates, audio recovers without freeze/crash
- [ ] **3. Live editing during playback** — drag/split/resize notes & regions while playing, one-gesture undo/redo, no clicks or stuck voices
- [ ] **4. Real plugin native editor & high-DPI interaction** — open editor, load patch, move/resize at normal display scaling, native `×` close updates state & reopens
- [ ] **5. Plugin state & `.surf` project round-trip** — save `.surf`, restart Surf, reopen `.surf`, verify notes + exact plugin patch restore
- [ ] **6. Unsaved-changes close & open guard** — dirty indicator works, close/open prompts Save / Don't Save / Cancel, Cancel preserves session, Save completes cleanly
- [ ] **7. Exported WAV & MIDI listening check** — WAV sounds clean in external player (stereo, tail, sync); re-imported `.mid` preserves tempo & tracks
- [ ] **8. Clean-folder packaged release launch** — extracted release archive launches without terminal, `SCAN` finds plugins, no crash/panic logs

---

## Verdict

- [ ] **GO** — All required gates passed; ready to publish release
- [ ] **NO-GO** — Blocked by:
