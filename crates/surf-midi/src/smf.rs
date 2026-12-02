//! Standard MIDI File import and export.
//!
//! Import pairs note-on/off per `(channel, key)`, keeps the tempo map, time
//! signature, CC 64 sustain pedal events, drum channel tracks, and initial
//! Bank Select (CC 0) + Program Change patches per channel. Export writes a
//! type-1 file: a conductor track, then one note/control/program track.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use midly::num::{u4, u7, u24, u28};
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};
use surf_core::song::{CC_SUSTAIN, ControlChange, Note, Song, Tempo, TempoCurve, normalize_tempos};

const CC_BANK_SELECT_MSB: u8 = 0;

pub fn load(path: impl AsRef<Path>) -> Result<Song> {
    let path = path.as_ref();
    let bytes = std::fs::read(path)
        .with_context(|| format!("could not read MIDI file {}", path.display()))?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .to_string();
    let mut song = from_bytes(&bytes, &name)
        .with_context(|| format!("could not parse MIDI file {}", path.display()))?;
    song.source_path = Some(path.to_path_buf());
    Ok(song)
}

pub fn from_bytes(bytes: &[u8], name: &str) -> Result<Song> {
    let smf = Smf::parse(bytes).context("invalid Standard MIDI File")?;
    // SMPTE files count ticks in real time (frames x subframes per second) and
    // ignore tempo events. Model that as one quarter per second at a fixed tempo,
    // so a tick lasts what the file says instead of 1/960 s.
    let (ppq, smpte_bpm) = match smf.header.timing {
        Timing::Metrical(ppq) => (ppq.as_int().max(1), None),
        Timing::Timecode(fps, subframes) => {
            let per_sec = fps.as_f32() as f64 * subframes.max(1) as f64;
            let ppq = per_sec.round().clamp(1.0, u16::MAX as f64) as u16;
            (ppq, Some(60.0 * per_sec / ppq as f64))
        }
    };

    let mut tempos = Vec::new();
    let mut time_signature = (4u8, 4u8);
    let mut notes: Vec<Note> = Vec::new();
    let mut controls: Vec<ControlChange> = Vec::new();
    let mut channel_programs: BTreeMap<u8, (u8, u8)> = BTreeMap::new();
    let mut channel_note_seen = [false; 16];

    for track in smf.tracks.iter() {
        let mut tick = 0u64;
        // (channel, key) -> stack of (start_tick, velocity)
        let mut open: HashMap<(u8, u8), Vec<(u64, u8)>> = HashMap::new();
        let mut bank_msb = [0u8; 16];
        let mut track_note_seen = [false; 16];

        for event in track {
            tick += event.delta.as_int() as u64;
            match event.kind {
                TrackEventKind::Meta(MetaMessage::Tempo(_)) if smpte_bpm.is_some() => {}
                TrackEventKind::Meta(MetaMessage::Tempo(us_per_quarter)) => {
                    let us = us_per_quarter.as_int();
                    if us > 0 {
                        tempos.push(Tempo::step(tick, 60_000_000.0 / us as f64));
                    }
                }
                TrackEventKind::Meta(MetaMessage::TimeSignature(num, den_pow, _, _)) => {
                    if num > 0 {
                        let den = 1u8.checked_shl(den_pow as u32).unwrap_or(4);
                        time_signature = (num, den);
                    }
                }
                TrackEventKind::Midi { channel, message } => {
                    let ch = channel.as_int();
                    match message {
                        MidiMessage::NoteOn { key, vel } => {
                            let vel = vel.as_int();
                            if vel == 0 {
                                close_note(&mut open, &mut notes, ch, key.as_int(), tick);
                            } else {
                                track_note_seen[ch as usize] = true;
                                channel_note_seen[ch as usize] = true;
                                open.entry((ch, key.as_int()))
                                    .or_default()
                                    .push((tick, vel));
                            }
                        }
                        MidiMessage::NoteOff { key, .. } => {
                            close_note(&mut open, &mut notes, ch, key.as_int(), tick);
                        }
                        MidiMessage::Controller { controller, value }
                            if controller.as_int() == CC_BANK_SELECT_MSB =>
                        {
                            bank_msb[ch as usize] = value.as_int();
                        }
                        MidiMessage::Controller { controller, value }
                            if controller.as_int() == CC_SUSTAIN =>
                        {
                            controls.push(ControlChange {
                                controller: CC_SUSTAIN,
                                value: value.as_int(),
                                channel: ch,
                                tick,
                            });
                        }
                        MidiMessage::ProgramChange { program } => {
                            let patch = (bank_msb[ch as usize], program.as_int());
                            if !track_note_seen[ch as usize] && !channel_note_seen[ch as usize] {
                                channel_programs.insert(ch, patch);
                            } else {
                                channel_programs.entry(ch).or_insert(patch);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Notes without an explicit note-off end at the last event.
        for ((ch, key), stack) in open {
            for (start, vel) in stack {
                notes.push(Note {
                    key,
                    velocity: vel,
                    channel: ch,
                    start_tick: start,
                    duration_ticks: tick.saturating_sub(start).max(1),
                });
            }
        }
    }

    if let Some(bpm) = smpte_bpm {
        tempos = vec![Tempo::step(0, bpm)];
    }
    normalize_tempos(&mut tempos);

    notes.retain(|n| n.key <= 127);
    notes.sort_by(|a, b| {
        a.start_tick
            .cmp(&b.start_tick)
            .then_with(|| a.key.cmp(&b.key))
    });
    controls.sort_by_key(|c| c.tick);
    let active_channels: HashSet<u8> = notes
        .iter()
        .map(|n| n.channel)
        .chain(controls.iter().map(|c| c.channel))
        .collect();
    channel_programs.retain(|ch, _| active_channels.contains(ch));

    Ok(Song {
        name: name.to_string(),
        ppq,
        tempos,
        time_signature,
        notes,
        controls,
        channel_programs,
        source_path: None,
    })
}

/// Write a type-1 Standard MIDI File with a tempo track and a note track.
pub fn save(song: &Song, path: impl AsRef<Path>) -> Result<()> {
    let bytes = to_bytes(song)?;
    std::fs::write(path.as_ref(), bytes)
        .with_context(|| format!("could not write MIDI file {}", path.as_ref().display()))?;
    Ok(())
}

pub fn to_bytes(song: &Song) -> Result<Vec<u8>> {
    let mut smf = Smf::new(Header::new(
        Format::Parallel,
        Timing::Metrical(song.ppq.max(1).into()),
    ));

    // Tempo / time-signature track.
    let mut conductor = midly::Track::new();
    conductor.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::TrackName(b"Surf Tempo")),
    });
    let (num, den) = song.time_signature;
    let den_pow = (den.max(1) as f32).log2().round().clamp(0.0, 7.0) as u8;
    conductor.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::TimeSignature(num.max(1), den_pow, 24, 8)),
    });
    let mut tempos = song.tempos.clone();
    normalize_tempos(&mut tempos);
    let mut last_tick = 0u64;
    let push_tempo =
        |conductor: &mut midly::Track<'_>, last_tick: &mut u64, tick: u64, bpm: f64| {
            let delta = tick.saturating_sub(*last_tick).min(0x0FFF_FFFF);
            *last_tick += delta;
            let us = (60_000_000.0 / bpm.max(1.0))
                .round()
                .clamp(1.0, 16_777_215.0) as u32;
            conductor.push(TrackEvent {
                delta: u28::new(delta as u32),
                kind: TrackEventKind::Meta(MetaMessage::Tempo(u24::new(us))),
            });
        };
    for (idx, tempo) in tempos.iter().enumerate() {
        let next = tempos.get(idx + 1);
        match (tempo.curve, next) {
            (TempoCurve::Ramp, Some(next))
                if next.tick > tempo.tick && (next.bpm - tempo.bpm).abs() > 1e-6 =>
            {
                // Adaptively bisect linear BPM ramps into SMF SetTempo events
                // using each sub-interval's logarithmic mean BPM until interior
                // timing drift is <= 0.5 ms everywhere inside the ramp.
                const MAX_RAMP_ERR_SEC: f64 = 0.0005;
                const MAX_BISECT_DEPTH: u8 = 14;
                let span = next.tick - tempo.tick;
                let ppq = song.ppq.max(1) as f64;
                let mut stack: Vec<(u64, u64, u8)> = vec![(tempo.tick, next.tick, 0)];
                while let Some((ta, tb, depth)) = stack.pop() {
                    if tb <= ta {
                        continue;
                    }
                    let frac0 = (ta - tempo.tick) as f64 / span as f64;
                    let frac1 = (tb - tempo.tick) as f64 / span as f64;
                    let b0 = (tempo.bpm + (next.bpm - tempo.bpm) * frac0).max(1.0);
                    let b1 = (tempo.bpm + (next.bpm - tempo.bpm) * frac1).max(1.0);
                    let eff_bpm = if (b1 - b0).abs() < 1e-6 {
                        0.5 * (b0 + b1)
                    } else {
                        (b1 - b0) / (b1 / b0).ln()
                    };
                    let max_err = if (b1 - b0).abs() < 1e-6 {
                        0.0
                    } else {
                        let dt = (tb - ta) as f64;
                        let peak_diff = ((eff_bpm / b0).ln() - (1.0 - b0 / eff_bpm)).abs();
                        (60.0 / ppq) * (dt / (b1 - b0)).abs() * peak_diff
                    };
                    if tb - ta > 1 && depth < MAX_BISECT_DEPTH && max_err > MAX_RAMP_ERR_SEC {
                        let mid = ta + (tb - ta) / 2;
                        stack.push((mid, tb, depth + 1));
                        stack.push((ta, mid, depth + 1));
                    } else {
                        push_tempo(&mut conductor, &mut last_tick, ta, eff_bpm);
                    }
                }
            }
            _ => {
                push_tempo(&mut conductor, &mut last_tick, tempo.tick, tempo.bpm);
            }
        }
    }
    conductor.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
    });
    smf.tracks.push(conductor);

    #[derive(Clone, Copy)]
    enum Ev {
        On {
            key: u8,
            vel: u8,
            channel: u8,
        },
        Off {
            key: u8,
            channel: u8,
        },
        Control {
            controller: u8,
            value: u8,
            channel: u8,
        },
        Program {
            program: u8,
            channel: u8,
        },
    }

    let mut events: Vec<(u64, u8, u8, Ev)> = Vec::with_capacity(
        song.notes.len() * 2 + song.controls.len() + song.channel_programs.len() * 2,
    );
    // Emit initial Bank Select MSB (order 1) before Program Change (order 2)
    // at tick 0 so both land before tick-0 controls (order 3) and note-ons (order 4).
    for (&channel, &(bank, program)) in &song.channel_programs {
        let ch = channel.min(15);
        let bank = bank & 127;
        let program = program & 127;
        if bank > 0 {
            events.push((
                0,
                1,
                ch,
                Ev::Control {
                    controller: CC_BANK_SELECT_MSB,
                    value: bank,
                    channel: ch,
                },
            ));
        }
        events.push((
            0,
            2,
            ch,
            Ev::Program {
                program,
                channel: ch,
            },
        ));
    }
    for note in &song.notes {
        events.push((
            note.start_tick,
            4,
            note.key,
            Ev::On {
                key: note.key,
                vel: note.velocity.clamp(1, 127),
                channel: note.channel.min(15),
            },
        ));
        events.push((
            note.end_tick(),
            0,
            note.key,
            Ev::Off {
                key: note.key,
                channel: note.channel.min(15),
            },
        ));
    }
    for control in &song.controls {
        let value = control.value.min(127);
        events.push((
            control.tick,
            3,
            0,
            Ev::Control {
                controller: control.controller.min(127),
                value,
                channel: control.channel.min(15),
            },
        ));
    }
    events.sort_by_key(|(tick, order, tie, _)| (*tick, *order, *tie));

    let mut track = midly::Track::new();
    let mut track_name = song.name.as_bytes();
    if track_name.len() > 127 {
        track_name = &track_name[..127];
    }
    track.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::TrackName(track_name)),
    });
    let mut now = 0u64;
    for (tick, _, _, ev) in events {
        let delta = tick.saturating_sub(now).min(0x0FFF_FFFF);
        now += delta;
        let kind = match ev {
            Ev::On { key, vel, channel } => TrackEventKind::Midi {
                channel: u4::new(channel),
                message: MidiMessage::NoteOn {
                    key: u7::new(key.min(127)),
                    vel: u7::new(vel),
                },
            },
            Ev::Off { key, channel } => TrackEventKind::Midi {
                channel: u4::new(channel),
                message: MidiMessage::NoteOff {
                    key: u7::new(key.min(127)),
                    vel: u7::new(0),
                },
            },
            Ev::Control {
                controller,
                value,
                channel,
            } => TrackEventKind::Midi {
                channel: u4::new(channel),
                message: MidiMessage::Controller {
                    controller: u7::new(controller),
                    value: u7::new(value),
                },
            },
            Ev::Program { program, channel } => TrackEventKind::Midi {
                channel: u4::new(channel),
                message: MidiMessage::ProgramChange {
                    program: u7::new(program),
                },
            },
        };
        track.push(TrackEvent {
            delta: u28::new(delta as u32),
            kind,
        });
    }
    track.push(TrackEvent {
        delta: u28::new(0),
        kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
    });
    smf.tracks.push(track);

    let mut bytes = Vec::new();
    smf.write(&mut bytes)
        .map_err(|err| anyhow::anyhow!("could not encode MIDI: {err}"))?;
    Ok(bytes)
}

fn close_note(
    open: &mut HashMap<(u8, u8), Vec<(u64, u8)>>,
    notes: &mut Vec<Note>,
    channel: u8,
    key: u8,
    tick: u64,
) {
    let Some(stack) = open.get_mut(&(channel, key)) else {
        return;
    };
    let Some((start, velocity)) = stack.pop() else {
        return;
    };
    notes.push(Note {
        key,
        velocity,
        channel,
        start_tick: start,
        duration_ticks: tick.saturating_sub(start).max(1),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo() -> Song {
        let mut song = Song::empty();
        song.notes = vec![
            Note {
                key: 60,
                velocity: 100,
                channel: 0,
                start_tick: 0,
                duration_ticks: 480,
            },
            Note {
                key: 64,
                velocity: 80,
                channel: 0,
                start_tick: 480,
                duration_ticks: 480,
            },
        ];
        song
    }

    fn on(delta: u32, key: u8) -> TrackEvent<'static> {
        TrackEvent {
            delta: u28::new(delta),
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::NoteOn {
                    key: u7::new(key),
                    vel: u7::new(100),
                },
            },
        }
    }

    fn off(delta: u32, key: u8) -> TrackEvent<'static> {
        TrackEvent {
            delta: u28::new(delta),
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::NoteOff {
                    key: u7::new(key),
                    vel: u7::new(0),
                },
            },
        }
    }

    fn pedal(delta: u32, down: bool) -> TrackEvent<'static> {
        TrackEvent {
            delta: u28::new(delta),
            kind: TrackEventKind::Midi {
                channel: u4::new(0),
                message: MidiMessage::Controller {
                    controller: u7::new(64),
                    value: u7::new(if down { 127 } else { 0 }),
                },
            },
        }
    }

    fn encode(timing: Timing, events: Vec<TrackEvent<'static>>) -> Vec<u8> {
        let mut smf = Smf::new(Header::new(Format::SingleTrack, timing));
        let mut track = events;
        track.push(TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
        });
        smf.tracks.push(track);
        let mut bytes = Vec::new();
        smf.write(&mut bytes).unwrap();
        bytes
    }

    /// Review M17: SMPTE timing counts real time. At 25 fps x 40 subframes a
    /// tick is 1 ms, so a note 1000 ticks in starts at 1 s and lasts 0.5 s.
    #[test]
    fn smpte_files_keep_their_real_time() {
        let bytes = encode(
            Timing::Timecode(midly::Fps::Fps25, 40),
            vec![on(1000, 60), off(500, 60)],
        );
        let song = from_bytes(&bytes, "smpte").unwrap();
        let tl = song.timeline();
        assert!(
            (tl.notes[0].start - 1.0).abs() < 1e-9,
            "{}",
            tl.notes[0].start
        );
        assert!((tl.notes[0].end - 1.5).abs() < 1e-9, "{}", tl.notes[0].end);
    }

    /// CC 64 sustain events are preserved as first-class controls while notes
    /// retain their raw key-down to key-up duration.
    #[test]
    fn import_preserves_cc64_without_stretching_notes() {
        let bytes = encode(
            Timing::Metrical(480.into()),
            vec![
                pedal(0, true),
                on(0, 60),
                off(100, 60),
                TrackEvent {
                    delta: u28::new(380),
                    kind: TrackEventKind::Midi {
                        channel: u4::new(0),
                        message: MidiMessage::Controller {
                            controller: u7::new(64),
                            value: u7::new(48),
                        },
                    },
                },
                on(0, 60),
                off(100, 60),
                pedal(1440, false),
            ],
        );
        let song = from_bytes(&bytes, "sustain").unwrap();
        assert_eq!(song.notes.len(), 2);
        let (a, b) = (&song.notes[0], &song.notes[1]);
        assert_eq!((a.start_tick, a.end_tick()), (0, 100));
        assert_eq!((b.start_tick, b.end_tick()), (480, 580));
        assert_eq!(
            song.controls,
            vec![
                ControlChange {
                    controller: CC_SUSTAIN,
                    value: 127,
                    channel: 0,
                    tick: 0,
                },
                ControlChange {
                    controller: CC_SUSTAIN,
                    value: 48,
                    channel: 0,
                    tick: 480,
                },
                ControlChange {
                    controller: CC_SUSTAIN,
                    value: 0,
                    channel: 0,
                    tick: 2020,
                },
            ]
        );
    }

    #[test]
    fn midi_roundtrip_preserves_notes_and_sustain() {
        let mut song = demo();
        song.controls = vec![
            ControlChange {
                controller: CC_SUSTAIN,
                value: 127,
                channel: 0,
                tick: 0,
            },
            ControlChange {
                controller: CC_SUSTAIN,
                value: 64,
                channel: 0,
                tick: 480,
            },
            ControlChange {
                controller: CC_SUSTAIN,
                value: 0,
                channel: 0,
                tick: 960,
            },
        ];
        let bytes = to_bytes(&song).unwrap();
        let parsed = from_bytes(&bytes, "roundtrip").unwrap();
        assert_eq!(parsed.notes.len(), 2);
        assert_eq!(parsed.notes[0].key, 60);
        assert_eq!(parsed.notes[1].key, 64);
        assert_eq!(parsed.controls, song.controls);
        assert_eq!(parsed.ppq, 480);
        let tl = parsed.timeline();
        assert!((tl.notes[0].start - 0.0).abs() < 1e-9);
        assert!((tl.notes[1].start - 0.5).abs() < 1e-9);
        assert_eq!(tl.controls.len(), 3);
        assert!((tl.controls[2].time - 1.0).abs() < 1e-9);
    }

    #[test]
    fn equal_tick_controls_preserve_source_order_across_smf_roundtrip() {
        let mut song = demo();
        song.controls = vec![
            ControlChange {
                controller: CC_SUSTAIN,
                value: 127,
                channel: 0,
                tick: 480,
            },
            ControlChange {
                controller: CC_SUSTAIN,
                value: 0,
                channel: 0,
                tick: 480,
            },
        ];
        let bytes = to_bytes(&song).unwrap();
        let parsed = from_bytes(&bytes, "same-tick").unwrap();
        let vals: Vec<(u64, u8)> = parsed.controls.iter().map(|c| (c.tick, c.value)).collect();
        assert_eq!(vals, vec![(480, 127), (480, 0)]);
    }

    #[test]
    fn midi_export_discretizes_tempo_ramp_accurately() {
        let mut song = Song::empty();
        song.ppq = 480;
        song.tempos = vec![Tempo::ramp(0, 120.0), Tempo::step(1920, 60.0)];
        song.notes = vec![Note {
            key: 60,
            velocity: 100,
            channel: 0,
            start_tick: 1920,
            duration_ticks: 480,
        }];
        let expected_start = song.timeline().notes[0].start;
        let bytes = to_bytes(&song).unwrap();
        let back = from_bytes(&bytes, "ramp").unwrap();
        assert!(
            back.tempos.len() > 2,
            "ramp should export intermediate SetTempo events, got {}",
            back.tempos.len()
        );
        let back_start = back.timeline().notes[0].start;
        assert!(
            (back_start - expected_start).abs() < 0.002,
            "exported ramp note start {back_start}s should match analytic {expected_start}s"
        );
    }

    #[test]
    fn midi_export_long_ramp_keeps_interior_note_timing_bounded() {
        // 64-bar 60 -> 180 BPM ramp at PPQ 480: verify interior notes (especially
        // near the slow start where drift peaks) stay well within 2 ms of analytic timing.
        let mut song = Song::empty();
        song.ppq = 480;
        let span = 64 * 1920u64;
        song.tempos = vec![Tempo::ramp(0, 60.0), Tempo::step(span, 180.0)];
        let sample_ticks = [
            480u64,
            960,
            1920,
            7680,
            span / 4,
            span / 2,
            span - 960,
            span,
        ];
        song.notes = sample_ticks
            .iter()
            .map(|&tick| Note {
                key: 60,
                velocity: 100,
                channel: 0,
                start_tick: tick,
                duration_ticks: 240,
            })
            .collect();
        let expected: Vec<f64> = song.timeline().notes.iter().map(|n| n.start).collect();
        let bytes = to_bytes(&song).unwrap();
        let back = from_bytes(&bytes, "long-ramp").unwrap();
        let actual: Vec<f64> = back.timeline().notes.iter().map(|n| n.start).collect();
        for ((&tick, &exp), &act) in sample_ticks.iter().zip(&expected).zip(&actual) {
            let err_ms = (act - exp).abs() * 1000.0;
            assert!(
                err_ms < 2.0,
                "tick {tick}: exported {act:.6}s vs analytic {exp:.6}s (err {err_ms:.3}ms)"
            );
        }
    }

    #[test]
    fn midi_roundtrip_preserves_program_change_bank_and_drums() {
        let mut song = Song::empty();
        song.notes = vec![
            Note {
                key: 60,
                velocity: 100,
                channel: 0,
                start_tick: 0,
                duration_ticks: 480,
            },
            Note {
                key: 67,
                velocity: 92,
                channel: 1,
                start_tick: 0,
                duration_ticks: 480,
            },
            Note {
                key: 36,
                velocity: 110,
                channel: 9,
                start_tick: 0,
                duration_ticks: 240,
            },
        ];
        song.channel_programs.insert(0, (0, 0));
        song.channel_programs.insert(1, (2, 40)); // Bank 2, Violin
        song.channel_programs.insert(9, (0, 32)); // Jazz Kit on drum channel

        let bytes = to_bytes(&song).unwrap();
        let parsed = from_bytes(&bytes, "gm-ensemble").unwrap();
        assert_eq!(parsed.notes.len(), 3);
        assert_eq!(parsed.channel_programs.get(&0), Some(&(0, 0)));
        assert_eq!(parsed.channel_programs.get(&1), Some(&(2, 40)));
        assert_eq!(parsed.channel_programs.get(&9), Some(&(0, 32)));

        let project = surf_core::project::Project::from_song(&parsed);
        assert_eq!(project.tracks.len(), 3);
        assert_eq!(project.tracks[1].bank, 2);
        assert_eq!(project.tracks[1].program, 40);
        assert_eq!(project.tracks[1].name, "Violin");
        assert_eq!(project.tracks[2].channel, 9);
        assert_eq!(project.tracks[2].program, 32);
        assert_eq!(project.tracks[2].name, "Jazz Kit");
    }
}
