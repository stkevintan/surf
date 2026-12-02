//! Capture live MIDI into a [`RecordedTake`] (notes + control changes).
//!
//! The recorder is deliberately independent of the audio clock: MIDI events
//! carry an `Instant`, which keeps recording accurate even if the UI drops a
//! frame or the audio device changes.
//!
//! Notes are captured with their raw key-down to key-up duration, while CC 64
//! sustain pedal transitions are stored alongside them as first-class
//! [`RecordedControl`] events so the pedal can be edited afterwards.

use std::collections::HashMap;
use std::time::Instant;

use crate::song::{CC_SUSTAIN, RecordedControl, RecordedNote, RecordedTake};

#[derive(Default)]
pub struct Recorder {
    started: Option<Instant>,
    active: HashMap<u8, (f64, u8)>,
    sustain_value: u8,
    notes: Vec<RecordedNote>,
    controls: Vec<RecordedControl>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_recording(&self) -> bool {
        self.started.is_some()
    }

    pub fn start(&mut self, now: Instant) {
        self.started = Some(now);
        self.active.clear();
        self.notes.clear();
        self.controls.clear();
        self.sustain_value = 0;
    }

    pub fn elapsed(&self, now: Instant) -> f64 {
        self.started
            .map(|start| now.saturating_duration_since(start).as_secs_f64())
            .unwrap_or(0.0)
    }

    pub fn note_on(&mut self, key: u8, velocity: u8, at: Instant) {
        let Some(start) = self.started else {
            return;
        };
        let offset = at.saturating_duration_since(start).as_secs_f64();
        // A retrigger without a note-off closes the previous note.
        if let Some((begin, vel)) = self.active.remove(&key) {
            self.notes.push(RecordedNote {
                key,
                velocity: vel,
                start: begin,
                end: offset.max(begin + 0.01),
            });
        }
        self.active.insert(key, (offset, velocity));
    }

    pub fn note_off(&mut self, key: u8, at: Instant) {
        let Some(start) = self.started else {
            return;
        };
        let offset = at.saturating_duration_since(start).as_secs_f64();
        self.finish_note(key, offset);
    }

    pub fn control_change(&mut self, controller: u8, value: u8, at: Instant) {
        let Some(start) = self.started else {
            return;
        };
        let controller = controller.min(127);
        let value = value.min(127);
        let offset = at.saturating_duration_since(start).as_secs_f64();
        if self
            .controls
            .iter()
            .rev()
            .find(|c| c.controller == controller)
            .is_some_and(|c| c.value == value)
        {
            return;
        }
        if controller == CC_SUSTAIN {
            self.sustain_value = value;
        }
        self.controls.push(RecordedControl {
            controller,
            value,
            time: offset,
        });
    }

    pub fn sustain(&mut self, down: bool, at: Instant) {
        self.control_change(CC_SUSTAIN, if down { 127 } else { 0 }, at);
    }

    fn finish_note(&mut self, key: u8, end: f64) {
        if let Some((begin, velocity)) = self.active.remove(&key) {
            self.notes.push(RecordedNote {
                key,
                velocity,
                start: begin,
                end: end.max(begin + 0.01),
            });
        }
    }

    /// Stop recording and return the captured notes and control changes.
    pub fn finish(&mut self, now: Instant) -> RecordedTake {
        let Some(start) = self.started.take() else {
            return RecordedTake::default();
        };
        let end = now.saturating_duration_since(start).as_secs_f64();
        let active: Vec<u8> = self.active.keys().copied().collect();
        for key in active {
            self.finish_note(key, end);
        }
        if self.sustain_value > 0 {
            self.controls.push(RecordedControl {
                controller: CC_SUSTAIN,
                value: 0,
                time: end,
            });
        }
        self.sustain_value = 0;
        let mut notes = std::mem::take(&mut self.notes);
        notes.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut controls = std::mem::take(&mut self.controls);
        controls.sort_by(|a, b| {
            a.time
                .total_cmp(&b.time)
                .then_with(|| a.controller.cmp(&b.controller))
                .then_with(|| a.value.cmp(&b.value))
        });
        RecordedTake { notes, controls }
    }

    pub fn cancel(&mut self) {
        self.started = None;
        self.active.clear();
        self.notes.clear();
        self.controls.clear();
        self.sustain_value = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn captures_a_note() {
        let t0 = Instant::now();
        let mut rec = Recorder::new();
        rec.start(t0);
        rec.note_on(60, 100, t0 + Duration::from_millis(100));
        rec.note_off(60, t0 + Duration::from_millis(600));
        let take = rec.finish(t0 + Duration::from_millis(700));
        assert_eq!(take.notes.len(), 1);
        assert!((take.notes[0].start - 0.1).abs() < 1e-3);
        assert!((take.notes[0].end - 0.6).abs() < 1e-3);
        assert!(take.controls.is_empty());
    }

    #[test]
    fn sustain_records_cc64_and_preserves_raw_note_length() {
        let t0 = Instant::now();
        let mut rec = Recorder::new();
        rec.start(t0);
        rec.sustain(true, t0);
        rec.note_on(64, 90, t0 + Duration::from_millis(10));
        rec.note_off(64, t0 + Duration::from_millis(100));
        rec.sustain(false, t0 + Duration::from_millis(500));
        let take = rec.finish(t0 + Duration::from_millis(600));
        assert_eq!(take.notes.len(), 1);
        assert!((take.notes[0].end - 0.1).abs() < 1e-3);
        assert_eq!(take.controls.len(), 2);
        assert_eq!(take.controls[0].controller, CC_SUSTAIN);
        assert_eq!(take.controls[0].value, 127);
        assert!((take.controls[0].time - 0.0).abs() < 1e-3);
        assert_eq!(take.controls[1].controller, CC_SUSTAIN);
        assert_eq!(take.controls[1].value, 0);
        assert!((take.controls[1].time - 0.5).abs() < 1e-3);
    }

    #[test]
    fn finish_releases_an_unclosed_sustain_pedal() {
        let t0 = Instant::now();
        let mut rec = Recorder::new();
        rec.start(t0);
        rec.sustain(true, t0 + Duration::from_millis(50));
        rec.note_on(60, 90, t0 + Duration::from_millis(100));
        rec.note_off(60, t0 + Duration::from_millis(200));
        let take = rec.finish(t0 + Duration::from_millis(500));
        assert_eq!(take.controls.len(), 2);
        assert_eq!(take.controls[0].value, 127);
        assert_eq!(take.controls[1].value, 0);
        assert!((take.controls[1].time - 0.5).abs() < 1e-3);
    }
}
