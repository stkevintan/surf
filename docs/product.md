# Surf Product & Technical Strategy

> Product vision, freemium business model, system boundaries, and phased roadmap for **Surf** — an all-in-one piano creator studio built on Surf's native Rust + GPUI + out-of-process VST foundation.
>
> For low-level desktop architecture (threads, shared memory, plugin hosting, timing), see [architecture.md](architecture.md). For UI layout and shortcuts, see [design/README.md](design/README.md). For verification gates, see [acceptance.md](acceptance.md).

---

## 1. Product Positioning

General-purpose DAWs (Logic, Reaper, Cubase, GarageBand) are saturated and optimized for full-band audio production. Piano players, arrangers, YouTube/Bilibili/Shorts creators, and teachers instead stitch together 4–5 disconnected tools for a single piece:

1. PDF / sheet-music OMR tool (PlayScore 2, ScanScore, Audiveris) → rough MIDI / MusicXML
2. DAW + piano VST (Logic / Kontakt / Pianoteq) → record, edit, render audio
3. Notation engraver (MuseScore / Dorico / Sibelius) → clean up sheet music
4. Visual performance renderer (SeeMusic / Synthesia / Ember) → particle/glow video
5. Web platform (MuseScore.com / YouTube / cloud drive) → publish scores and performances

**Surf's positioning:** unite that entire piano workflow inside one fast, native desktop application backed by a thin cloud layer:

```
PDF Score ──(AI OMR)──▶ Editable MIDI + VST Piano (Kontakt / built-in)
                                 │
          ┌──────────────────────┼──────────────────────┐
          ▼                      ▼                      ▼
   AI MIDI → Score        SeeMusic-grade GPU      One-click Publish
  (MusicXML + PDF)       Video (16:9 / 9:16)     (Web Player / Community)
```

Surf's moat is not competing feature-for-feature with Logic as a DAW or Dorico as a notation suite; it is **zero-friction round-trip** across audio, MIDI editing, readable sheet music, visual rendering, and sharing in one project file.

---

## 2. Five Pillars & Business Model

### Free vs. Pro Subscription Matrix

| Pillar | Tier | Cost Structure | Strategic Role |
|---|---|---|---|
| **1. Piano-first DAW** | **Free** (core local workflow: MIDI I/O, recording, editing, built-in piano, VST3/VST2 hosting, MIDI/WAV export) | Local CPU only (zero marginal server cost) | Acquisition, daily habit, and project lock-in |
| **2. AI: Recorded MIDI → Score** | **Pro Subscription** (small free monthly trial quota, e.g. 2–3 pieces) | Cloud GPU inference (metered by monthly credits/pieces) | High-value workflow automation; server-side paywall protects model & covers GPU cost |
| **3. AI: PDF → Editable MIDI** | **Pro Subscription** (shared monthly AI quota/pages with Pillar 2) | Cloud GPU inference (metered by pages) | Highest conversion hook: drop a PDF, hear it on Kontakt, fix notes in 30 seconds |
| **4. SeeMusic-grade Visual Renderer** | **Freemium** (live preview + 720p watermarked export free; **Pro** unlocks 1080p/4K60, 9:16 vertical presets, watermark-free export, premium themes/particles) | Local GPU (`wgpu`) + local muxing (near-zero marginal server cost) | **Highest-margin Pro driver** and viral social-media showcase |
| **5. Online Community & Sharing** | **Free** to browse and share public works (optional Pro perks: unlisted/private links, higher-bitrate preview hosting) | Object storage (R2/S3) + CDN + web viewer | Organic acquisition flywheel: every shared link drives desktop installs |

### Pillar Details

#### Pillar 1 — Piano-First DAW (Free Core)
- **Already built (~70%):** cross-platform Rust + GPUI shell (Tracks, Perform, Piano Roll, Mixer, Event List, Library, Inspector), low-latency OS MIDI (WinMM / CoreMIDI / ALSA), audio output device-loss recovery, out-of-process VST3/VST2 hosting (verified with Kontakt 8), multi-track editing with transactional undo/redo, `.surf` project persistence (`version = 1`), and MIDI/24-bit WAV export.
- **Piano-specific gaps to close:**
  - **First-class sustain pedal (CC 64) lane** in `surf-core` and Piano Roll (piano expressiveness depends heavily on pedaling; currently pedal is handled during live input/SMF import, not stored as an editable CC lane).
  - **Tempo / rubato curve editing** in Tracks/Ruler so expressive free-tempo piano takes remain editable without forcing a rigid grid.
  - **Out-of-the-box sampled piano** (e.g. a compact permissively licensed SF2/SFZ piano via an embedded sample-player `Instrument`) so free users without Kontakt hear a musical piano on first launch rather than the 6-partial development synth.
  - **Left/right hand & voice tagging** per track/note so Piano Roll coloring, Perform falling-note colors, and AI Score generation share one convention.

#### Pillar 2 — AI: Recorded MIDI → Sheet Music (Pro)
- **Why naïve quantization fails:** real piano performances contain rubato, pedaled overlaps, hand crossings, inner voices, and arpeggios; rigid 16th-note quantization yields unreadable scores.
- **Technical approach:**
  - **Cloud inference pipeline:** end-to-end Performance-MIDI-to-Score (PM2S) Transformer models (translating expressive performance MIDI into beat-aligned, hand/voice-separated MusicXML) or a modular neural beat-tracker + hand/voice separator + notation quantizer. To ship fast before operating self-hosted fine-tuned weights, the backend adapter interface can start with a commercial transcription API and swap seamlessly to owned GPU workers as volume grows.
  - **Client engraving & display (`surf-score`):** integrate **Verovio** (LGPLv3, MusicXML/MEI → SVG with per-note element IDs) as a dynamically linked library or isolated worker/Wasm module rather than building an engraving engine from scratch, with an explicit LGPLv3 compliance review prior to distribution. Fill the already-reserved `Score` editor tab in [design/README.md](design/README.md) with synchronized playhead highlighting, click-to-seek, and vector PDF / MusicXML export.

#### Pillar 3 — AI: PDF Sheet Music → Editable MIDI (Pro)
- **Reality check:** Optical Music Recognition (OMR) on arbitrary scanned or dense romantic piano PDFs is rarely 100% accurate (typically 85–95% even on strong commercial engines).
- **Product differentiator (human-in-the-loop workflow):**
  - **Cloud pipeline:** PDF page rasterization → staff/grand-staff layout detection → polyphonic piano OMR (e.g. Sheet Music Transformer / SMT++ fine-tuned on grand-staff datasets, or hybrid open/commercial OMR) → MusicXML + per-measure confidence metadata → imported into Surf as a multi-hand `Project` + linked `Score`.
  - **Side-by-side verification UI:** show the source PDF page alongside Piano Roll / Score, highlighting low-confidence measures so the user auditions with Kontakt and corrects a handful of misread notes in seconds.

#### Pillar 4 — SeeMusic-Grade Performance Renderer (Pro)
- **Why Surf wins here:** unlike standalone visualizers with weak MIDI/audio editing, Surf already owns the editable MIDI and offline VST WAV stem render in one project, and builds on the Phase 4 `.surf` v2 CC 64 pedal-event timeline so sustain visuals match real performance pedaling.
- **Technical approach (`surf-visual`):**
  - Pure `wgpu` renderer (already planned as an isolated process in [architecture.md](architecture.md#28-surf-visual--stage-renderer-phase-4) so macOS main-thread event loops never conflict with GPUI).
  - Visual stack: instanced falling notes (hand/velocity colored), velocity-reactive key glow, GPU particle emitters (sparks/embers/mist), bloom post-processing, camera/perspective presets, and optional synchronized top score strip.
  - **Deterministic offline video export:** step the renderer at fixed frame intervals (`t = frame / fps`, 60 fps) via headless offscreen render targets, read back RGBA frames, and mux with Surf's 24-bit offline WAV render into MP4 (H.264/HEVC) via `ffmpeg`.
  - **Creator-ready aspect ratios:** ship both **16:9** (YouTube / Bilibili) and **9:16 vertical** (Shorts / Reels / TikTok / Xiaohongshu) presets out of the box.

#### Pillar 5 — Online Community & Sharing (Growth Flywheel)
- **Staged rollout to avoid cold-start and scope explosion:**
  1. **Stage 1 — Shareable Interactive Web Pages (Figma/Loom style):** one-click "Publish" from Surf desktop uploads a lightweight bundle (MIDI + MusicXML + optional preview audio/thumbnail, never gigabyte VST libraries, opaque commercial plugin state blobs, or local filesystem plugin paths) and returns a public or unlisted URL. Anyone can play it in the browser with falling notes + synced score and click "Open in Surf".
  2. **Stage 2 — Community Hub:** creator profiles, discovery feed, tags/difficulty filters, likes/bookmarks, remix/fork into Surf, and structured copyright/DMCA takedown tooling.

---

## 3. System Architecture Evolution

### Desktop vs. Cloud Boundary

Surf keeps all latency-sensitive and core editing functionality **100% local and offline-capable**; cloud services handle only accounts/entitlements, GPU AI jobs, and web publishing:

```
┌────────────────────────────────────────────────────────────────────────┐
│ Surf Desktop (Rust, offline-capable local core)                        │
│  surf-ui (GPUI) ─▶ surf-core (Project + Score link + Visual presets)   │
│    ├─ surf-midi / surf-audio / surf-plugin ──▶ surf-vst-host (process) │
│    ├─ surf-score (Verovio MusicXML → SVG / PDF)                        │
│    ├─ surf-visual (wgpu stage process + headless MP4 export)           │
│    └─ surf-cloud (optional HTTPS client: auth, AI jobs, publish)       │
└───────────────────────────────────┬────────────────────────────────────┘
                                    │ HTTPS (JSON + presigned uploads)
┌───────────────────────────────────▼────────────────────────────────────┐
│ Surf Cloud (thin backend, separate repository/deployment)              │
│  API Gateway (Auth, Billing/Stripe/Paddle, Quotas, Share metadata)     │
│    ├─ Async AI Workers (GPU): MIDI → MusicXML, PDF → MusicXML/MIDI     │
│    ├─ Object Storage (R2/S3): job artifacts, published bundles         │
│    └─ Web App: interactive score + falling-note player & community     │
└────────────────────────────────────────────────────────────────────────┘
```

### Why Cloud-Side AI (Pillar 2 & 3) First
- **Small installer:** keeps the desktop download ~20–50 MB instead of multi-GB model weights.
- **Hardware reach:** works smoothly on thin laptops without discrete CUDA GPUs.
- **Fast iteration:** swap or upgrade OMR / PM2S models server-side without forcing desktop releases.
- **Paywall integrity:** protects subscription quotas and inference costs against trivial local cracking.
- **Local Pro features (e.g. 4K60 video export):** authorized via signed short-lived entitlement tokens with an offline grace window (e.g. 7–14 days) so traveling creators are not locked out without internet.

### `.surf` Project Format Evolution (`v1` → `v2`)

Today (`crates/surf-core/src/document.rs`), `.surf` is JSON (`format: "surf-project"`, `version: 1`) containing `project` and base64 `plugins` state blobs. To support Pillars 1–5 cleanly without breaking existing files:

- **Additive `version: 2` schema** (v1 files continue to load cleanly with defaults):
  - **Controller / Pedal lanes:** `Region` gains editable CC events (starting with CC 64 sustain; extensible to CC 67 soft pedal and expression) so playback, VST hosting, AI notation, and visuals all share exact pedal timing.
  - **Dual Performance ↔ Score representation:** optional `score` block storing MusicXML (or structured notation data) plus a beat/measure-to-tick alignment map. Performance MIDI stays the source of truth for expressive playback/video; Score stays clean and readable for engraving.
  - **Visual preset metadata:** optional `visual` config (theme, note/hand colors, glow/particle parameters, aspect ratio 16:9 / 9:16, score-strip toggle).
  - **Share export profile:** publishing drops `plugins[]` entirely (both opaque `state` blobs and machine-specific `path` entries) and strips or replaces local filesystem paths in `project.tracks[].instrument` with portable instrument identifiers (so user directories like `HOME`/`LOCALAPPDATA` are never leaked), emitting only portable musical data (`project` + `score` + optional rendered audio preview).

---

## 4. Phased Roadmap

Builds directly on completed **Phase 1** (workspace/platform), **Phase 2** (`surf-core` + Logic-style GPUI shell), **Phase 3** (per-track VST hosting, Kontakt multi-channel, off-UI-thread host ops, stem export), and **Gates 1–3** ([acceptance.md](acceptance.md)).

| Phase | Goal | Key Deliverables | Exit Criteria (Gates 1–3) |
|---|---|---|---|
| **Phase 4 — Piano DAW Polish & SeeMusic Engine** | Best-in-class free piano DAW + viral visual video export (zero GPU server cost) | CC 64 sustain lane in `surf-core` & Piano Roll; bundled permissively licensed sampled piano (SF2/SFZ); hand/color tagging; `surf-visual` `wgpu` renderer (glow, particles, bloom) + deterministic 1080p/4K60 & 9:16 MP4 export via `ffmpeg` | Gate 1 unit/E2E green; Gate 2 adds `surf-visual` offscreen frame + MP4 smoke check; Gate 3 verifies visual quality & A/V sync on real hardware |
| **Phase 5 — Cloud Foundation + AI MIDI → Score** | Launch Pro subscription + first AI pillar | Cloud auth, billing (Stripe/Paddle), quota API, async job worker; `surf-cloud` desktop client; AI MIDI → MusicXML service; `surf-score` (Verovio) embedded in the `Score` tab with playhead highlight & PDF export | End-to-end recorded take → readable piano grand staff + PDF export verified across test repertoire (classical + pop rubato) |
| **Phase 6 — AI PDF → Editable MIDI (OMR)** | Complete the PDF ↔ MIDI ↔ Score ↔ Video loop | Cloud OMR pipeline returning MusicXML + measure confidence; side-by-side PDF vs. Piano Roll / Score correction UI; direct import into tracks with instant audition | Clean printed piano PDFs import cleanly; low-confidence measures highlight and can be fixed + played through Kontakt in < 2 min |
| **Phase 7 — Web Share Pages → Community** | Turn every project and video into an organic acquisition loop | One-click "Publish" stripping VST blobs and local plugin paths; Web interactive player (audio + falling notes + synced Verovio score + "Open in Surf" deep link); then expand to profiles, discovery feed, remixing, and DMCA/moderation tools | Published `.surf` opens reliably in desktop/mobile browsers; deep link opens project in Surf desktop; takedown workflow operational before public feed launch |

---

## 5. Key Risks & Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| **OMR accuracy gap on messy scans** | Users expect 100% magic on phone photos of complex scores and churn on errors | Set clear expectations (printed PDFs first), expose per-measure confidence highlights, and build a fast side-by-side PDF ↔ Piano Roll correction loop with live audio audition |
| **Copyright / DMCA in community** | Sharing commercial pop/anime arrangements exposes the platform to takedowns and legal liability | Start with unlisted/creator share links; require uploader rights attestation; implement clear DMCA notice-and-takedown workflow before opening public discovery feeds; never redistribute third-party VST binaries or sample libraries |
| **AI GPU inference unit economics** | Heavy users on flat-rate Pro subscriptions could cause negative gross margin | Meter AI conversions with generous monthly credits (with optional top-up packs); keep local GPU video export unlimited for Pro since its server cost is near zero |
| **Video encoder / `ffmpeg` distribution & codecs** | LGPL/GPL compliance and platform codec quirks (H.264 licensing) | Prefer OS hardware encoders where practical (Media Foundation / VideoToolbox / VAAPI) or dynamically invoked/LGPL-compliant `ffmpeg` pipeline with explicit license review before shipping Phase 4 release binaries |
| **Notation engine (`Verovio`) LGPLv3 compliance** | Static linking without relinking support would violate LGPLv3 redistribution terms for desktop releases | Package Verovio as a dynamically linked shared library or separate worker/Wasm module with required LGPLv3 notices and source offer, and complete an LGPL compliance review before shipping Phase 5 binaries |
| **Bundled piano sample licensing & size** | Bloated installer or incompatible SoundFont license | Choose a compact (< 30 MB), clearly permissively licensed (CC0 / MIT / Apache-compatible) piano SoundFont/SFZ or offer optional one-click download on first launch |
