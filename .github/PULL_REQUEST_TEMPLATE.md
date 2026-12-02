## Summary

<!-- What changed and why? Link any related issues. -->

## Verification

### Gate 1 — Automated CI (required)
- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings`
- [ ] `cargo test --workspace --locked`

### Gate 2 — Real-Machine Acceptance (`surf-accept`)
<!-- Required when changing UI, audio/MIDI I/O, plugin hosting, or packaging; check N/A otherwise. -->
- [ ] Ran `surf-accept` and inspected screenshots / report (`PASS` summary + machine/plugin below)
- [ ] N/A (change does not affect GUI, audio/MIDI I/O, plugin host, or packaging)

### Gate 3 — Human Experience Checks
<!-- For user-facing interaction or release changes, note any manual checks from docs/acceptance.md. -->
- [ ] Completed relevant manual checks from [`docs/acceptance.md`](https://github.com/stkevintan/surf/blob/main/docs/acceptance.md) (or N/A)

## Notes / Evidence

<!-- Paste `surf-accept` summary, screenshots, or manual test observations here if applicable. -->
