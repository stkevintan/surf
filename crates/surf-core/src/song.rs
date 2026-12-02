//! Musical data model: notes and tempo map.
//!
//! Times are stored in ticks so that the file can be exported losslessly and
//! playback stays correct across tempo changes.  Seconds are derived through
//! [`Song::tick_to_sec`] / [`Song::sec_to_tick`], which integrate the tempo map.

use std::path::PathBuf;

pub const DEFAULT_PPQ: u16 = 480;
/// A0, the lowest key of a standard 88-key piano.
pub const FIRST_KEY: u8 = 21;
/// C8, the highest key of a standard 88-key piano.
pub const LAST_KEY: u8 = 108;
pub const KEY_COUNT: usize = (LAST_KEY - FIRST_KEY + 1) as usize;
pub const DRUM_CHANNEL: u8 = 9;
/// MIDI CC 64: damper / sustain pedal (`>= 64` down, `1..=63` half-pedal, `0` up).
pub const CC_SUSTAIN: u8 = 64;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Tempo {
    pub tick: u64,
    /// Quarter notes per minute.
    pub bpm: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub key: u8,
    pub velocity: u8,
    pub channel: u8,
    pub start_tick: u64,
    pub duration_ticks: u64,
}

impl Note {
    pub fn end_tick(&self) -> u64 {
        self.start_tick + self.duration_ticks
    }
}

/// A note flattened onto the wall-clock timeline, ready for audio/visuals.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedNote {
    pub key: u8,
    pub velocity: u8,
    pub channel: u8,
    /// Index of the project track it plays on, which picks its instrument.
    /// 0 for a plain song.
    pub track: u16,
    /// The track's stable id (`project::Id.0`), which survives tracks being
    /// added or removed around it. The engine matches sounding notes across
    /// an edit by this, not by `track`. 0 for a plain song.
    pub track_id: u64,
    pub start: f64,
    pub end: f64,
}

impl TimedNote {
    pub fn duration(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    pub fn is_active(&self, t: f64) -> bool {
        t >= self.start && t < self.end
    }
}

/// A MIDI control-change event in song ticks (e.g. CC 64 sustain pedal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlChange {
    pub controller: u8,
    pub value: u8,
    pub channel: u8,
    pub tick: u64,
}

/// A control-change event flattened onto the wall-clock timeline, ready for
/// playback and offline rendering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedControl {
    pub controller: u8,
    pub value: u8,
    pub channel: u8,
    /// Index of the project track it plays on, which picks its instrument.
    /// 0 for a plain song.
    pub track: u16,
    /// The track's stable id (`project::Id.0`), or 0 for a plain song.
    pub track_id: u64,
    pub time: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    pub notes: Vec<TimedNote>,
    pub controls: Vec<TimedControl>,
    pub duration: f64,
}

impl Timeline {
    pub fn active_at(&self, t: f64) -> impl Iterator<Item = &TimedNote> {
        self.notes.iter().filter(move |n| n.is_active(t))
    }

    /// Notes sounding at `t`: physically held notes (`[start, end)`) plus
    /// released notes kept ringing by an uninterrupted CC 64 sustain
    /// (`value >= 64`) on the same `(track_id, track, channel)` scope.
    ///
    /// Tie-breaking matches the audio engine (`NoteOff < Control < NoteOn`): a
    /// pedal pressed at `n.end` does not catch `n`, and a pedal release at
    /// `n.end` (including a same-tick repedal `0` then `127`) releases `n`.
    pub fn sounding_at(&self, t: f64) -> Vec<&TimedNote> {
        let mut down_since: Vec<((u64, u16, u8), Option<f64>)> = Vec::new();
        let ctrl_end = self.controls.partition_point(|c| c.time <= t);
        for c in &self.controls[..ctrl_end] {
            if c.controller != CC_SUSTAIN {
                continue;
            }
            let scope = (c.track_id, c.track, c.channel);
            let slot = match down_since.iter_mut().find(|(s, _)| *s == scope) {
                Some((_, state)) => state,
                None => {
                    down_since.push((scope, None));
                    &mut down_since.last_mut().unwrap().1
                }
            };
            if c.value >= 64 {
                if slot.is_none() {
                    *slot = Some(c.time);
                }
            } else {
                *slot = None;
            }
        }
        self.notes
            .iter()
            .filter(|n| {
                if n.is_active(t) {
                    return true;
                }
                if n.end <= n.start || n.end > t {
                    return false;
                }
                let scope = (n.track_id, n.track, n.channel);
                down_since
                    .iter()
                    .find(|(s, _)| *s == scope)
                    .and_then(|(_, since)| *since)
                    .is_some_and(|since| since < n.end)
            })
            .collect()
    }

    /// Notes whose start time falls in `[from, to)`.
    pub fn starting_in(&self, from: f64, to: f64) -> impl Iterator<Item = &TimedNote> {
        self.notes
            .iter()
            .filter(move |n| n.start >= from && n.start < to)
    }
}

/// A note captured from live input.  Times are seconds relative to the start
/// of the recording.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedNote {
    pub key: u8,
    pub velocity: u8,
    pub start: f64,
    pub end: f64,
}

/// A MIDI control-change event captured from live input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedControl {
    pub controller: u8,
    pub value: u8,
    pub time: f64,
}

/// Everything captured during one live recording pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordedTake {
    pub notes: Vec<RecordedNote>,
    pub controls: Vec<RecordedControl>,
}

#[derive(Clone, Debug)]
pub struct Song {
    pub name: String,
    pub ppq: u16,
    /// Sorted by tick, always contains an entry at tick 0.
    pub tempos: Vec<Tempo>,
    pub time_signature: (u8, u8),
    pub notes: Vec<Note>,
    /// MIDI control-change events (such as CC 64 sustain pedal), sorted by tick.
    pub controls: Vec<ControlChange>,
    pub source_path: Option<PathBuf>,
}

impl Default for Song {
    fn default() -> Self {
        Self::empty()
    }
}

impl Song {
    pub fn empty() -> Self {
        Self {
            name: "Untitled".to_string(),
            ppq: DEFAULT_PPQ,
            tempos: vec![Tempo {
                tick: 0,
                bpm: 120.0,
            }],
            time_signature: (4, 4),
            notes: Vec::new(),
            controls: Vec::new(),
            source_path: None,
        }
    }

    pub fn from_recorded(name: impl Into<String>, recorded: &[RecordedNote]) -> Self {
        Self::from_recorded_take(
            name,
            &RecordedTake {
                notes: recorded.to_vec(),
                controls: Vec::new(),
            },
        )
    }

    pub fn from_recorded_take(name: impl Into<String>, take: &RecordedTake) -> Self {
        let mut song = Self::empty();
        song.name = name.into();
        let mut notes = Vec::with_capacity(take.notes.len());
        for r in &take.notes {
            if r.end <= r.start {
                continue;
            }
            notes.push(Note {
                key: r.key,
                velocity: r.velocity,
                channel: 0,
                start_tick: song.sec_to_tick(r.start),
                duration_ticks: (song.sec_to_tick(r.end) - song.sec_to_tick(r.start)).max(1),
            });
        }
        notes.sort_by_key(|n| n.start_tick);
        song.notes = notes;
        let mut controls: Vec<ControlChange> = take
            .controls
            .iter()
            .map(|c| ControlChange {
                controller: c.controller.min(127),
                value: c.value.min(127),
                channel: 0,
                tick: song.sec_to_tick(c.time.max(0.0)),
            })
            .collect();
        controls.sort_by_key(|c| c.tick);
        song.controls = controls;
        song
    }

    /// Build a new song from a timeline at a fixed tempo.
    pub fn from_timeline(name: impl Into<String>, timeline: &Timeline, bpm: f64) -> Self {
        let mut song = Self::empty();
        song.name = name.into();
        song.tempos = vec![Tempo {
            tick: 0,
            bpm: bpm.max(1.0),
        }];
        song.notes = timeline
            .notes
            .iter()
            .filter(|n| n.end > n.start)
            .map(|n| Note {
                key: n.key,
                velocity: n.velocity,
                channel: n.channel,
                start_tick: song.sec_to_tick(n.start),
                duration_ticks: (song.sec_to_tick(n.end) - song.sec_to_tick(n.start)).max(1),
            })
            .collect();
        song.controls = timeline
            .controls
            .iter()
            .map(|c| ControlChange {
                controller: c.controller.min(127),
                value: c.value.min(127),
                channel: c.channel.min(15),
                tick: song.sec_to_tick(c.time.max(0.0)),
            })
            .collect();
        song.controls.sort_by_key(|c| c.tick);
        song
    }

    /// A short, hand-written demo so the visualizer has something to show
    /// before the user opens a file.
    pub fn demo() -> Self {
        let mut song = Self::empty();
        song.name = "Surf Demo".to_string();
        song.tempos = vec![Tempo { tick: 0, bpm: 92.0 }];
        let beat = 480u64;
        // Am – F – C – G, one bar each.
        let chords: [[u8; 3]; 4] = [[57, 60, 64], [53, 57, 60], [48, 52, 55], [55, 59, 62]];
        let melody = [
            76u8, 74, 72, 71, 69, 67, 65, 64, 67, 69, 72, 74, 76, 79, 76, 72,
        ];

        for (bar, chord) in chords.iter().enumerate() {
            let bar_tick = bar as u64 * 4 * beat;
            song.notes.push(Note {
                key: chord[0].saturating_sub(12),
                velocity: 78,
                channel: 0,
                start_tick: bar_tick,
                duration_ticks: 4 * beat - 30,
            });
            for step in 0..8 {
                song.notes.push(Note {
                    key: chord[step % 3],
                    velocity: 82 + (step as u8 % 3) * 12,
                    channel: 0,
                    start_tick: bar_tick + step as u64 * beat / 2,
                    duration_ticks: beat / 2 - 25,
                });
            }
            song.notes.push(Note {
                key: melody[bar * 4],
                velocity: 100,
                channel: 0,
                start_tick: bar_tick + beat / 2,
                duration_ticks: beat,
            });
            song.notes.push(Note {
                key: melody[bar * 4 + 2],
                velocity: 92,
                channel: 0,
                start_tick: bar_tick + 2 * beat + beat / 2,
                duration_ticks: beat,
            });
        }
        song.notes.sort_by_key(|n| n.start_tick);
        song
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    pub fn duration_ticks(&self) -> u64 {
        self.notes
            .iter()
            .map(Note::end_tick)
            .chain(self.controls.iter().map(|c| c.tick))
            .max()
            .unwrap_or(0)
    }

    pub fn duration_secs(&self) -> f64 {
        self.tick_to_sec(self.duration_ticks())
    }

    /// Convert a tick to wall-clock seconds, integrating every tempo change.
    pub fn tick_to_sec(&self, tick: u64) -> f64 {
        let mut secs = 0.0;
        let mut prev_tick = 0u64;
        let mut bpm = 120.0;
        for tempo in &self.tempos {
            if tempo.tick > tick {
                break;
            }
            // Saturating: an out-of-order map must not underflow (`repair` sorts it).
            secs += ticks_to_secs(
                tick.min(tempo.tick).saturating_sub(prev_tick),
                self.ppq,
                bpm,
            );
            prev_tick = tempo.tick;
            bpm = tempo.bpm.max(1.0);
        }
        secs + ticks_to_secs(tick.saturating_sub(prev_tick), self.ppq, bpm)
    }

    /// Inverse of [`Self::tick_to_sec`].
    pub fn sec_to_tick(&self, sec: f64) -> u64 {
        if sec <= 0.0 {
            return 0;
        }
        let mut remaining = sec;
        let mut prev_tick = 0u64;
        let mut bpm = 120.0;
        for tempo in &self.tempos {
            let seg_secs = ticks_to_secs(tempo.tick.saturating_sub(prev_tick), self.ppq, bpm);
            if remaining < seg_secs {
                return prev_tick
                    + secs_to_ticks(remaining, self.ppq, bpm).min(u64::MAX - prev_tick);
            }
            remaining -= seg_secs;
            prev_tick = tempo.tick;
            bpm = tempo.bpm.max(1.0);
        }
        prev_tick + secs_to_ticks(remaining, self.ppq, bpm)
    }

    pub fn timeline(&self) -> Timeline {
        let mut notes: Vec<TimedNote> = self
            .notes
            .iter()
            .map(|n| TimedNote {
                key: n.key,
                velocity: n.velocity,
                channel: n.channel,
                track: 0,
                track_id: 0,
                start: self.tick_to_sec(n.start_tick),
                end: self.tick_to_sec(n.end_tick()),
            })
            .collect();
        notes.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.key.cmp(&b.key)));
        let mut controls: Vec<TimedControl> = self
            .controls
            .iter()
            .map(|c| TimedControl {
                controller: c.controller,
                value: c.value,
                channel: c.channel,
                track: 0,
                track_id: 0,
                time: self.tick_to_sec(c.tick),
            })
            .collect();
        controls.sort_by(|a, b| a.time.total_cmp(&b.time));
        let duration = notes
            .iter()
            .map(|n| n.end)
            .chain(controls.iter().map(|c| c.time))
            .fold(0.0, f64::max);
        Timeline {
            notes,
            controls,
            duration,
        }
    }
}

fn ticks_to_secs(ticks: u64, ppq: u16, bpm: f64) -> f64 {
    ticks as f64 / ppq.max(1) as f64 * 60.0 / bpm.max(1.0)
}

fn secs_to_ticks(secs: f64, ppq: u16, bpm: f64) -> u64 {
    (secs * bpm.max(1.0) / 60.0 * ppq.max(1) as f64)
        .round()
        .max(0.0) as u64
}

pub fn key_name(key: u8) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let name = NAMES[(key % 12) as usize];
    let octave = key as i32 / 12 - 1;
    format!("{name}{octave}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tempo_map_roundtrips() {
        let mut song = Song::empty();
        song.tempos = vec![
            Tempo {
                tick: 0,
                bpm: 120.0,
            },
            Tempo {
                tick: 960,
                bpm: 60.0,
            },
        ];
        // First beat at 120 BPM is 0.5s, second beat also 0.5s.
        assert!((song.tick_to_sec(480) - 0.5).abs() < 1e-9);
        assert!((song.tick_to_sec(960) - 1.0).abs() < 1e-9);
        // After the tempo change one beat takes a full second.
        assert!((song.tick_to_sec(1440) - 2.0).abs() < 1e-9);
        for sec in [0.0, 0.25, 0.5, 1.0, 2.0, 3.7] {
            let tick = song.sec_to_tick(sec);
            assert!((song.tick_to_sec(tick) - sec).abs() < 0.01, "sec={sec}");
        }
    }

    #[test]
    fn recorded_notes_become_ticks() {
        let recorded = [
            RecordedNote {
                key: 60,
                velocity: 100,
                start: 0.0,
                end: 0.5,
            },
            RecordedNote {
                key: 62,
                velocity: 90,
                start: 0.25,
                end: 0.75,
            },
        ];
        let song = Song::from_recorded("take", &recorded);
        assert_eq!(song.notes.len(), 2);
        assert_eq!(song.notes[0].start_tick, 0);
        assert!((song.timeline().notes[1].start - 0.25).abs() < 0.01);
    }

    #[test]
    fn key_names_are_scientific_pitch() {
        assert_eq!(key_name(21), "A0");
        assert_eq!(key_name(60), "C4");
        assert_eq!(key_name(108), "C8");
    }

    #[test]
    fn song_conversions_preserve_simultaneous_control_order() {
        let take = RecordedTake {
            notes: vec![],
            controls: vec![
                RecordedControl {
                    controller: CC_SUSTAIN,
                    value: 127,
                    time: 0.5,
                },
                RecordedControl {
                    controller: CC_SUSTAIN,
                    value: 0,
                    time: 0.5,
                },
            ],
        };
        let from_take = Song::from_recorded_take("take", &take);
        let vals: Vec<u8> = from_take.controls.iter().map(|c| c.value).collect();
        assert_eq!(vals, vec![127, 0]);

        let tl = from_take.timeline();
        let tl_vals: Vec<u8> = tl.controls.iter().map(|c| c.value).collect();
        assert_eq!(tl_vals, vec![127, 0]);

        let from_tl = Song::from_timeline("rt", &tl, 120.0);
        let rt_vals: Vec<u8> = from_tl.controls.iter().map(|c| c.value).collect();
        assert_eq!(rt_vals, vec![127, 0]);
    }

    #[test]
    fn sounding_at_includes_sustained_notes_and_respects_threshold_and_repedal() {
        let tl = Timeline {
            notes: vec![
                TimedNote {
                    key: 60,
                    velocity: 100,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                    start: 0.0,
                    end: 0.1,
                },
                TimedNote {
                    key: 64,
                    velocity: 100,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                    start: 0.5,
                    end: 0.6,
                },
                // Different track must not be sustained by track 1's pedal.
                TimedNote {
                    key: 67,
                    velocity: 100,
                    channel: 0,
                    track: 1,
                    track_id: 2,
                    start: 0.0,
                    end: 0.1,
                },
            ],
            controls: vec![
                TimedControl {
                    controller: CC_SUSTAIN,
                    value: 127,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                    time: 0.0,
                },
                // Same-tick repedal at 0.5 releases key 60 and catches key 64.
                TimedControl {
                    controller: CC_SUSTAIN,
                    value: 0,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                    time: 0.5,
                },
                TimedControl {
                    controller: CC_SUSTAIN,
                    value: 127,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                    time: 0.5,
                },
                // Half-pedal drop below 64 releases key 64.
                TimedControl {
                    controller: CC_SUSTAIN,
                    value: 48,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                    time: 0.8,
                },
            ],
            duration: 1.0,
        };

        let keys = |t: f64| -> Vec<u8> { tl.sounding_at(t).into_iter().map(|n| n.key).collect() };
        assert_eq!(keys(0.05), vec![60, 67], "both notes held at 0.05 s");
        assert_eq!(
            keys(0.3),
            vec![60],
            "only track 1 key 60 sustained at 0.3 s"
        );
        assert_eq!(
            keys(0.55),
            vec![64],
            "repedal at 0.5 s releases key 60 while key 64 is held"
        );
        assert_eq!(keys(0.7), vec![64], "key 64 sustained after release");
        assert!(
            keys(0.8).is_empty(),
            "CC 64 dropping below 64 releases sustained key 64"
        );
    }
}
