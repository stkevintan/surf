//! Which instrument each track plays, and the engine slots behind them.
//!
//! Every track on the built-in piano gets its own piano in its own slot, so
//! its fader is a real gain stage. Tracks that name the same plugin share one
//! `surf-vst-host` (Kontakt multi style) and are told apart by MIDI channel;
//! their audio comes back already mixed, so a shared plugin's tracks are
//! balanced with CC 7 (channel volume) instead.
//!
//! Slot 0 is a spare piano that tracks fall back to when every other slot is
//! taken. [`plan`] is the pure part: given what each slot holds, where does
//! each track go and how loud is each slot.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use surf_audio::{MAX_SLOTS, Route};
use surf_core::project::{Id, Project, Track};

use crate::plugin_host::HostHandle;

/// What an engine slot holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A built-in piano (or default sampled piano) for one track.
    Piano(Id),
    /// A SoundFont (`.sf2`) instrument for one track; shares its parsed sample
    /// bank in memory while keeping a dedicated engine slot and fader gain.
    SoundFont(Id, PathBuf),
    /// A plugin host, shared by every track that names this plugin.
    Plugin(PathBuf),
}

/// A running plugin host.
pub struct Host {
    pub path: PathBuf,
    pub name: String,
    pub(crate) handle: HostHandle,
    pub slot: u8,
}

impl Host {
    /// OS process ID of the backing `surf-vst-host` helper, when running
    /// out-of-process.
    pub fn pid(&self) -> Option<u32> {
        self.handle.pid()
    }
}

#[derive(Default)]
pub struct Rack {
    /// Slot contents, by slot index. Slot 0 is the spare piano.
    pub slots: Vec<Option<Source>>,
    pub hosts: Vec<Host>,
    /// Plugins that failed to load or crashed this session. Their tracks play
    /// the piano until the user picks the plugin again.
    pub failed: HashSet<PathBuf>,
    /// CC 7 last sent per (slot, channel), so it is only sent on change.
    pub sent_cc7: BTreeMap<(u8, u8), u8>,
    /// `(bank, program)` last sent per (slot, channel), so it is only sent on change.
    pub sent_program: BTreeMap<(u8, u8), (u8, u8)>,
}

impl Rack {
    pub fn new() -> Self {
        Self {
            slots: vec![None; MAX_SLOTS],
            ..Default::default()
        }
    }

    pub fn host(&self, path: &Path) -> Option<&Host> {
        self.hosts.iter().find(|h| h.path == path)
    }

    pub fn host_mut(&mut self, path: &Path) -> Option<&mut Host> {
        self.hosts.iter_mut().find(|h| h.path == path)
    }

    /// The first slot nothing uses (never the spare).
    pub fn free_slot(&self) -> Option<u8> {
        self.free_slot_reserving(0)
    }

    /// The first free slot while keeping at least `reserved` slots free for
    /// plugins that are still loading asynchronously.
    pub fn free_slot_reserving(&self, reserved: usize) -> Option<u8> {
        let free: Vec<usize> = (1..self.slots.len())
            .filter(|i| self.slots[*i].is_none())
            .collect();
        (free.len() > reserved).then(|| free[0] as u8)
    }

    /// Number of currently unoccupied non-spare slots.
    pub fn free_slot_count(&self) -> usize {
        (1..self.slots.len())
            .filter(|i| self.slots[*i].is_none())
            .count()
    }
}

/// What a track should play, given the plugins or SoundFonts that failed.
pub fn wanted(track: &Track, failed: &HashSet<PathBuf>) -> Source {
    match &track.instrument {
        Some(path) if !failed.contains(path) => {
            if surf_audio::is_soundfont_path(path) {
                Source::SoundFont(track.id, path.clone())
            } else {
                Source::Plugin(path.clone())
            }
        }
        _ => Source::Piano(track.id),
    }
}

/// Where each track plays and how loud each slot is.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// By track index, as the timeline numbers them.
    pub routes: Vec<Route>,
    /// Gain of every slot in use.
    pub gains: Vec<(u8, f32)>,
    /// (slot, channel, value) for tracks on a shared plugin.
    pub cc7: Vec<(u8, u8, u8)>,
    /// (slot, channel, bank, program) for tracks on a SoundFont or default piano slot.
    pub programs: Vec<(u8, u8, u8, u8)>,
}

/// CC 7 for a track volume: 1.0 is 100, the General MIDI default.
pub fn cc7(volume: f32) -> u8 {
    (volume * 100.0).round().clamp(0.0, 127.0) as u8
}

pub fn plan(p: &Project, slots: &[Option<Source>], failed: &HashSet<PathBuf>) -> Plan {
    let slot_of = |track: &Track| {
        let source = wanted(track, failed);
        slots
            .iter()
            .position(|s| s.as_ref() == Some(&source))
            .unwrap_or(0) as u8
    };
    let routes: Vec<Route> = p
        .tracks
        .iter()
        .map(|t| Route {
            slot: slot_of(t),
            channel: t.channel,
        })
        .collect();

    let mut users: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
    for (i, r) in routes.iter().enumerate() {
        users.entry(r.slot).or_default().push(i);
    }
    let mut plan = Plan {
        routes,
        ..Default::default()
    };
    for (slot, tracks) in users {
        let is_plugin = matches!(slots.get(slot as usize), Some(Some(Source::Plugin(_))));
        if !is_plugin {
            for &i in &tracks {
                let t = &p.tracks[i];
                plan.programs
                    .push((slot, t.channel, t.bank & 127, t.program & 127));
            }
        }
        match tracks.as_slice() {
            // One track: the slot's gain is its fader. The spare piano is
            // shared by whoever fell back to it, so it stays at unity.
            [one] if slot != 0 => plan.gains.push((slot, p.tracks[*one].volume)),
            _ => {
                plan.gains.push((slot, 1.0));
                if is_plugin {
                    for i in tracks {
                        let t = &p.tracks[i];
                        plan.cc7.push((slot, t.channel, cc7(t.volume)));
                    }
                }
            }
        }
    }
    plan
}

/// Where a plugin's state is parked while no track uses it, so undoing a
/// change of instrument brings the plugin back as it was. Scoped to
/// `(session_id, project_gen)` so concurrent sessions or a late park from an
/// earlier project never overwrite another project's state.
pub fn parked_state_path(session_id: u64, project_gen: u64, plugin: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    plugin.hash(&mut hasher);
    std::env::temp_dir().join(format!(
        "surf-{}-{session_id}-{project_gen}-vst-{:016x}.state",
        std::process::id(),
        hasher.finish()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use surf_core::song::Song;

    fn project(n: usize) -> Project {
        let mut song = Song::demo();
        for (i, note) in song.notes.iter_mut().enumerate() {
            note.channel = (i % n) as u8;
        }
        Project::from_song(&song)
    }

    fn kontakt() -> PathBuf {
        PathBuf::from("/plugins/Kontakt 8.vst3")
    }

    #[test]
    fn each_piano_track_has_its_own_slot_and_gain() {
        let mut p = project(2);
        p.tracks[1].volume = 0.5;
        let mut slots = vec![None; MAX_SLOTS];
        slots[1] = Some(Source::Piano(p.tracks[0].id));
        slots[2] = Some(Source::Piano(p.tracks[1].id));
        let plan = plan(&p, &slots, &HashSet::new());
        assert_eq!(
            plan.routes,
            vec![
                Route {
                    slot: 1,
                    channel: 0
                },
                Route {
                    slot: 2,
                    channel: 1
                }
            ]
        );
        assert_eq!(plan.gains, vec![(1, 1.0), (2, 0.5)]);
        assert!(plan.cc7.is_empty());
    }

    #[test]
    fn tracks_on_one_plugin_share_its_slot_and_balance_with_cc7() {
        let mut p = project(3);
        for t in &mut p.tracks[1..] {
            t.instrument = Some(kontakt());
        }
        p.tracks[2].volume = 0.5;
        let mut slots = vec![None; MAX_SLOTS];
        slots[1] = Some(Source::Piano(p.tracks[0].id));
        slots[2] = Some(Source::Plugin(kontakt()));
        let plan = plan(&p, &slots, &HashSet::new());
        assert_eq!(
            plan.routes[1],
            Route {
                slot: 2,
                channel: 1
            }
        );
        assert_eq!(
            plan.routes[2],
            Route {
                slot: 2,
                channel: 2
            }
        );
        assert_eq!(plan.gains, vec![(1, 1.0), (2, 1.0)]);
        assert_eq!(plan.cc7, vec![(2, 1, 100), (2, 2, 50)]);
    }

    #[test]
    fn one_track_on_a_plugin_uses_the_slot_gain() {
        let mut p = project(1);
        p.tracks[0].instrument = Some(kontakt());
        p.tracks[0].volume = 1.2;
        let mut slots = vec![None; MAX_SLOTS];
        slots[3] = Some(Source::Plugin(kontakt()));
        let plan = plan(&p, &slots, &HashSet::new());
        assert_eq!(
            plan.routes,
            vec![Route {
                slot: 3,
                channel: 0
            }]
        );
        assert_eq!(plan.gains, vec![(3, 1.2)]);
        assert!(plan.cc7.is_empty());
    }

    #[test]
    fn a_failed_plugin_or_a_full_rack_falls_back_to_a_piano() {
        let mut p = project(2);
        p.tracks[0].instrument = Some(kontakt());
        let mut slots = vec![None; MAX_SLOTS];
        slots[1] = Some(Source::Piano(p.tracks[0].id));
        let failed: HashSet<PathBuf> = [kontakt()].into();
        let plan = plan(&p, &slots, &failed);
        assert_eq!(
            plan.routes[0].slot, 1,
            "its own piano while Kontakt is down"
        );
        assert_eq!(plan.routes[1].slot, 0, "no slot of its own: the spare");
        assert!(plan.gains.contains(&(0, 1.0)));
    }

    #[test]
    fn soundfont_tracks_get_dedicated_slots_and_gains_without_cc7() {
        let sf2 = PathBuf::from("/soundfonts/UprightPiano.sf2");
        let mut p = project(2);
        p.tracks[0].instrument = Some(sf2.clone());
        p.tracks[0].volume = 0.8;
        p.tracks[1].instrument = Some(sf2.clone());
        p.tracks[1].volume = 0.4;
        let mut slots = vec![None; MAX_SLOTS];
        slots[1] = Some(Source::SoundFont(p.tracks[0].id, sf2.clone()));
        slots[2] = Some(Source::SoundFont(p.tracks[1].id, sf2));
        let plan = plan(&p, &slots, &HashSet::new());
        assert_eq!(plan.routes[0].slot, 1);
        assert_eq!(plan.routes[1].slot, 2);
        assert_eq!(plan.gains, vec![(1, 0.8), (2, 0.4)]);
        assert!(plan.cc7.is_empty());
    }

    #[test]
    fn failed_soundfont_falls_back_to_track_piano() {
        let sf2 = PathBuf::from("/soundfonts/Missing.sf2");
        let mut p = project(1);
        p.tracks[0].instrument = Some(sf2.clone());
        let failed: HashSet<PathBuf> = [sf2].into();
        assert_eq!(wanted(&p.tracks[0], &failed), Source::Piano(p.tracks[0].id));
    }

    #[test]
    fn plan_emits_programs_for_soundfont_and_piano_slots_not_plugins() {
        let sf2 = PathBuf::from("/soundfonts/A320U.sf2");
        let mut p = project(3);
        p.tracks[0].bank = 0;
        p.tracks[0].program = 40; // Violin on default GM piano slot
        p.tracks[1].instrument = Some(sf2.clone());
        p.tracks[1].channel = 9;
        p.tracks[1].program = 32; // Jazz Kit on SF2 slot
        p.tracks[2].instrument = Some(kontakt());
        p.tracks[2].program = 12; // Plugin track — must NOT receive GM program change

        let mut slots = vec![None; MAX_SLOTS];
        slots[1] = Some(Source::Piano(p.tracks[0].id));
        slots[2] = Some(Source::SoundFont(p.tracks[1].id, sf2));
        slots[3] = Some(Source::Plugin(kontakt()));

        let plan = plan(&p, &slots, &HashSet::new());
        assert_eq!(plan.programs, vec![(1, 0, 0, 40), (2, 9, 0, 32)]);
    }
}
