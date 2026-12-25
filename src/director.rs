use crate::manifest::{Front, Manifest, Speech};
use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

#[derive(Debug, Clone)]
pub struct DirectorFilter {
    pub front: Option<Front>,
    pub faction: Option<String>,
    pub languages: Vec<String>,
}

impl Default for DirectorFilter {
    fn default() -> Self {
        Self {
            front: None,
            faction: None,
            languages: Vec::new(),
        }
    }
}

impl DirectorFilter {
    pub fn matches_language(&self, sp: &Speech) -> bool {
        if self.languages.is_empty() {
            return true;
        }
        self.languages
            .iter()
            .any(|l| l.eq_ignore_ascii_case(sp.language.trim()))
    }
}

use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct DirectorConfig {
    pub seed: u64,
    pub filter: DirectorFilter,
    pub gap_min_s: f32,
    pub gap_max_s: f32,
    pub narrator_bridges: bool,
    pub speeches_per_front: u8,
}

impl Default for DirectorConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            filter: DirectorFilter::default(),
            gap_min_s: 2.0,
            gap_max_s: 5.0,
            narrator_bridges: true,
            speeches_per_front: 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScheduledSpeech {
    #[allow(dead_code)]
    pub speech_idx: usize,
    pub speech: Speech,
    pub post_gap_ms: u32,
    pub used_fallback_pool: bool,
    pub matching_pool_size: usize,
}

pub struct SpeechDirector {
    manifest: Manifest,
    cfg: DirectorConfig,
    rng: ChaCha8Rng,
    global_play_seq: u64,
    last_played_seq: Vec<Option<u64>>,
    play_counts: Vec<u32>,
    last_speech_idx: Option<usize>,
    total_started: u64,
    active_front: Option<Front>,
    last_front: Option<Front>,
    speeches_in_current_front: u8,
    front_play_counts: HashMap<Front, u32>,
    pending_front_transition: bool,
    pending_victory_for_front: Option<Front>,
}

impl SpeechDirector {
    pub fn new(manifest: Manifest, mut cfg: DirectorConfig) -> Self {
        cfg.speeches_per_front = cfg.speeches_per_front.clamp(1, 10);
        let n = manifest.speeches.len();
        let rng = ChaCha8Rng::seed_from_u64(cfg.seed);
        Self {
            manifest,
            cfg,
            rng,
            global_play_seq: 0,
            last_played_seq: vec![None; n],
            play_counts: vec![0; n],
            last_speech_idx: None,
            total_started: 0,
            active_front: None,
            last_front: None,
            speeches_in_current_front: 0,
            front_play_counts: HashMap::new(),
            pending_front_transition: false,
            pending_victory_for_front: None,
        }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    #[allow(dead_code)]
    pub fn filter(&self) -> &DirectorFilter {
        &self.cfg.filter
    }

    pub fn set_filter(&mut self, filter: DirectorFilter) {
        let front_changed = self.cfg.filter.front != filter.front;
        self.cfg.filter = filter;
        if front_changed {
            self.active_front = self.cfg.filter.front;
            self.speeches_in_current_front = 0;
            self.pending_front_transition = self.cfg.narrator_bridges;
            self.pending_victory_for_front = None;
        }
    }

    pub fn set_narrator_bridges(&mut self, enabled: bool, speeches_per_front: u8) {
        self.cfg.narrator_bridges = enabled;
        self.cfg.speeches_per_front = speeches_per_front.clamp(1, 10);
    }

    pub fn trigger_next_front(&mut self) {
        self.pending_victory_for_front = None;
        self.pending_front_transition = true;
    }

    pub fn set_gap_range(&mut self, min_s: f32, max_s: f32) {
        let lo = if min_s.is_finite() {
            min_s.clamp(0.0, 15.0)
        } else {
            2.0
        };
        let hi = if max_s.is_finite() {
            max_s.clamp(lo, 20.0)
        } else {
            lo.max(5.0)
        };
        self.cfg.gap_min_s = lo;
        self.cfg.gap_max_s = hi;
    }

    pub fn matching_indices(&self) -> Vec<usize> {
        let f = &self.cfg.filter;
        self.manifest
            .speeches
            .iter()
            .enumerate()
            .filter_map(|(idx, sp)| {
                if sp.is_narration() {
                    return None;
                }
                if self.cfg.narrator_bridges && sp.is_victory() {
                    return None;
                }
                if let Some(front) = f.front {
                    if sp.front != front {
                        return None;
                    }
                }
                if let Some(fac) = f.faction.as_deref() {
                    if !fac.eq_ignore_ascii_case("all") && !sp.faction.eq_ignore_ascii_case(fac) {
                        return None;
                    }
                }
                if !f.matches_language(sp) {
                    return None;
                }
                Some(idx)
            })
            .collect()
    }

    fn narrations_for_front(&self, front: Front) -> Vec<usize> {
        self.manifest
            .speeches
            .iter()
            .enumerate()
            .filter_map(|(idx, sp)| {
                if sp.is_narration() && sp.front == front {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    fn intro_narrations_for_front(&self, front: Front) -> Vec<usize> {
        let intros: Vec<usize> = self
            .manifest
            .speeches
            .iter()
            .enumerate()
            .filter_map(|(idx, sp)| {
                if sp.is_narration()
                    && sp.front == front
                    && !sp.id.to_ascii_lowercase().contains("outro")
                {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect();
        if !intros.is_empty() {
            intros
        } else {
            self.narrations_for_front(front)
        }
    }

    fn victories_for_front(&self, front: Front) -> Vec<usize> {
        let f = &self.cfg.filter;
        let strict: Vec<usize> = self
            .manifest
            .speeches
            .iter()
            .enumerate()
            .filter_map(|(idx, sp)| {
                if !sp.is_victory() || sp.front != front {
                    return None;
                }
                if let Some(fac) = f.faction.as_deref() {
                    if !fac.eq_ignore_ascii_case("all") && !sp.faction.eq_ignore_ascii_case(fac) {
                        return None;
                    }
                }
                if !f.matches_language(sp) {
                    return None;
                }
                Some(idx)
            })
            .collect();
        if !strict.is_empty() {
            return strict;
        }
        self.manifest
            .speeches
            .iter()
            .enumerate()
            .filter_map(|(idx, sp)| {
                if sp.is_victory() && sp.front == front {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    fn pick_next_front(&mut self, available: &[Front]) -> Front {
        debug_assert!(!available.is_empty());
        if available.len() == 1 {
            return available[0];
        }
        let candidates: Vec<Front> = available
            .iter()
            .copied()
            .filter(|&f| self.last_front != Some(f))
            .collect();
        let active = if candidates.is_empty() {
            available
        } else {
            &candidates
        };
        let min_plays = active
            .iter()
            .map(|f| self.front_play_counts.get(f).copied().unwrap_or(0))
            .min()
            .unwrap_or(0);
        let tier: Vec<Front> = active
            .iter()
            .copied()
            .filter(|f| self.front_play_counts.get(f).copied().unwrap_or(0) == min_plays)
            .collect();
        tier[self.rng.random_range(0..tier.len())]
    }

    pub fn matching_count(&self) -> usize {
        self.matching_indices().len()
    }

    #[allow(dead_code)]
    pub fn total_started(&self) -> u64 {
        self.total_started
    }

    fn pick_shuffle_bag(&mut self, pool: &[usize]) -> usize {
        debug_assert!(!pool.is_empty());
        if pool.len() == 1 {
            return pool[0];
        }

        // Exclude the immediately previous speech whenever at least 2 options exist
        let candidates: Vec<usize> = pool
            .iter()
            .copied()
            .filter(|&i| self.last_speech_idx != Some(i))
            .collect();
        let active = if candidates.is_empty() {
            pool
        } else {
            &candidates
        };

        // Strict shuffle-bag fairness: pick only among speeches with the minimum play count
        let min_plays = active
            .iter()
            .map(|&i| self.play_counts[i])
            .min()
            .unwrap_or(0);
        let mut tier: Vec<usize> = active
            .iter()
            .copied()
            .filter(|&i| self.play_counts[i] == min_plays)
            .collect();

        // Among equal play count, prefer unplayed speeches uniformly at random first;
        // otherwise pick randomly from the stalest half so cycles stay unpredictable.
        tier.sort_by_key(|&i| self.last_played_seq[i].unwrap_or(0));
        let unplayed = tier
            .iter()
            .take_while(|&&i| self.last_played_seq[i].is_none())
            .count();
        if unplayed > 0 {
            return tier[self.rng.random_range(0..unplayed)];
        }

        let window = (tier.len() / 2).max(1).min(tier.len());
        tier[self.rng.random_range(0..window)]
    }

    pub fn next_speech(&mut self) -> ScheduledSpeech {
        let matched = self.matching_indices();
        let (speech_pool, used_fallback_pool) = if matched.is_empty() {
            let non_narr: Vec<usize> = self
                .manifest
                .speeches
                .iter()
                .enumerate()
                .filter_map(|(i, s)| if !s.is_narration() { Some(i) } else { None })
                .collect();
            if non_narr.is_empty() {
                ((0..self.manifest.speeches.len()).collect::<Vec<_>>(), true)
            } else {
                (non_narr, true)
            }
        } else {
            (matched, false)
        };

        let matching_pool_size = speech_pool.len();
        let mut chosen_idx: Option<usize> = None;

        if self.cfg.narrator_bridges {
            if let Some(pinned_front) = self.cfg.filter.front {
                let want_victory = self.pending_victory_for_front == Some(pinned_front)
                    || (!self.pending_front_transition
                        && self.active_front == Some(pinned_front)
                        && self.speeches_in_current_front >= self.cfg.speeches_per_front.saturating_mul(2));
                if want_victory {
                    let vics = self.victories_for_front(pinned_front);
                    self.pending_victory_for_front = None;
                    self.speeches_in_current_front = 0;
                    self.pending_front_transition = true;
                    if !vics.is_empty() {
                        chosen_idx = Some(self.pick_shuffle_bag(&vics));
                    }
                }
                if chosen_idx.is_none() {
                    let want_narr = self.pending_front_transition
                        || self.active_front != Some(pinned_front);
                    self.active_front = Some(pinned_front);
                    self.pending_front_transition = false;
                    if want_narr {
                        let narrs = self.intro_narrations_for_front(pinned_front);
                        if !narrs.is_empty() {
                            self.speeches_in_current_front = 0;
                            chosen_idx = Some(self.pick_shuffle_bag(&narrs));
                        }
                    }
                }
            } else {
                let mut fronts: Vec<Front> = Vec::new();
                for &i in &speech_pool {
                    let fr = self.manifest.speeches[i].front;
                    if !fronts.contains(&fr) {
                        fronts.push(fr);
                    }
                }

                let active_valid = self
                    .active_front
                    .map(|af| fronts.contains(&af))
                    .unwrap_or(false);

                // Play post-battle victory speech after finishing speeches_per_front, right before switching fronts
                if active_valid
                    && !self.pending_front_transition
                    && self.speeches_in_current_front >= self.cfg.speeches_per_front
                {
                    if let Some(af) = self.active_front {
                        let vics = self.victories_for_front(af);
                        self.pending_victory_for_front = None;
                        self.pending_front_transition = true;
                        self.speeches_in_current_front = 0;
                        if !vics.is_empty() {
                            chosen_idx = Some(self.pick_shuffle_bag(&vics));
                        }
                    }
                }

                if chosen_idx.is_none() {
                    let need_transition = !active_valid || self.pending_front_transition;

                    if need_transition && !fronts.is_empty() {
                        // On initial launch (total_started == 0), ALWAYS pick a front that has a Narration Intro!
                        let front_candidates: Vec<Front> = if self.total_started == 0 {
                            let with_narr: Vec<Front> = fronts
                                .iter()
                                .copied()
                                .filter(|&fr| !self.intro_narrations_for_front(fr).is_empty())
                                .collect();
                            if with_narr.is_empty() {
                                fronts.clone()
                            } else {
                                with_narr
                            }
                        } else {
                            fronts.clone()
                        };
                        let next_front = self.pick_next_front(&front_candidates);
                        self.active_front = Some(next_front);
                        self.last_front = Some(next_front);
                        *self.front_play_counts.entry(next_front).or_insert(0) += 1;
                        self.speeches_in_current_front = 0;
                        self.pending_front_transition = false;
                        self.pending_victory_for_front = None;

                        let narrs = self.intro_narrations_for_front(next_front);
                        if !narrs.is_empty() {
                            chosen_idx = Some(self.pick_shuffle_bag(&narrs));
                        }
                    }
                }

                if chosen_idx.is_none() {
                    if let Some(af) = self.active_front {
                        let front_pool: Vec<usize> = speech_pool
                            .iter()
                            .copied()
                            .filter(|&i| self.manifest.speeches[i].front == af)
                            .collect();
                        if !front_pool.is_empty() {
                            chosen_idx = Some(self.pick_shuffle_bag(&front_pool));
                            self.speeches_in_current_front =
                                self.speeches_in_current_front.saturating_add(1);
                        }
                    }
                }
            }
        }

        let chosen_idx = match chosen_idx {
            Some(idx) => idx,
            None => {
                let idx = self.pick_shuffle_bag(&speech_pool);
                self.speeches_in_current_front = self.speeches_in_current_front.saturating_add(1);
                idx
            }
        };

        self.global_play_seq += 1;
        self.last_played_seq[chosen_idx] = Some(self.global_play_seq);
        self.play_counts[chosen_idx] = self.play_counts[chosen_idx].saturating_add(1);
        self.last_speech_idx = Some(chosen_idx);
        self.total_started += 1;

        let lo_ms = (self.cfg.gap_min_s.clamp(0.0, 15.0) * 1000.0).round() as u32;
        let hi_ms = (self.cfg.gap_max_s.clamp(self.cfg.gap_min_s, 20.0) * 1000.0).round() as u32;
        let post_gap_ms = if hi_ms > lo_ms {
            self.rng.random_range(lo_ms..=hi_ms)
        } else {
            lo_ms
        };

        ScheduledSpeech {
            speech_idx: chosen_idx,
            speech: self.manifest.speeches[chosen_idx].clone(),
            post_gap_ms,
            used_fallback_pool,
            matching_pool_size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::SpeechRole;
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn synthetic_manifest(count: usize) -> Manifest {
        let fronts = [
            Front::Western,
            Front::Italian,
            Front::Eastern,
            Front::MiddleEast,
            Front::AirAssault,
        ];
        let factions = [
            ("British Empire", "English"),
            ("German Empire", "German"),
            ("Kingdom of Italy", "Italian"),
            ("Ottoman Empire", "Turkish"),
            ("Russian Empire", "Russian"),
        ];
        let speeches = (0..count)
            .map(|i| {
                let (fac, lang) = factions[i % factions.len()];
                Speech {
                    id: format!("sp_{:02}", i),
                    title: format!("Speech {}", i),
                    operation: format!("Op {}", i / 2),
                    map: format!("Map {}", i),
                    faction: fac.to_string(),
                    language: lang.to_string(),
                    front: fronts[i % fronts.len()],
                    role: if i % 2 == 0 {
                        SpeechRole::Attacker
                    } else {
                        SpeechRole::Defender
                    },
                    source_video: "test".to_string(),
                    clip_path: format!("clips/sp_{:02}.flac", i),
                    duration_s: 30.0,
                    cues: vec![],
                }
            })
            .collect();

        Manifest {
            version: 1,
            sample_rate: 48_000,
            channels: 2,
            speeches,
            assets_dir: PathBuf::new(),
            factions: factions.iter().map(|(f, _)| f.to_string()).collect(),
            languages: factions.iter().map(|(_, l)| l.to_string()).collect(),
        }
    }

    #[test]
    fn shuffle_bag_cycles_100_percent_with_zero_back_to_back_across_5_seeds() {
        let m = synthetic_manifest(25);
        for seed in [1_u64, 42, 1337, 20261224, 999_999] {
            let mut dir = SpeechDirector::new(
                m.clone(),
                DirectorConfig {
                    seed,
                    narrator_bridges: false,
                    ..Default::default()
                },
            );
            let mut seen = HashSet::new();
            let mut prev = None;
            for step in 0..25 {
                let ev = dir.next_speech();
                assert_ne!(prev, Some(ev.speech_idx), "Back-to-back repeat at step {}", step);
                assert!(seen.insert(ev.speech_idx), "Repeated before full cycle at step {}", step);
                prev = Some(ev.speech_idx);
            }
            assert_eq!(seen.len(), 25);

            // Second cycle also never repeats back-to-back and hits all 25
            let mut seen2 = HashSet::new();
            for _ in 0..25 {
                let ev = dir.next_speech();
                assert_ne!(prev, Some(ev.speech_idx));
                assert!(seen2.insert(ev.speech_idx));
                prev = Some(ev.speech_idx);
            }
            assert_eq!(seen2.len(), 25);
        }
    }

    #[test]
    fn filters_and_empty_filter_fallback_work_cleanly() {
        let m = synthetic_manifest(20);
        let mut dir = SpeechDirector::new(
            m,
            DirectorConfig {
                seed: 7,
                filter: DirectorFilter {
                    front: None,
                    faction: None,
                    languages: vec!["English".to_string()],
                },
                gap_min_s: 1.0,
                gap_max_s: 3.0,
                narrator_bridges: false,
                speeches_per_front: 3,
            },
        );
        for _ in 0..10 {
            let ev = dir.next_speech();
            assert!(ev.speech.is_english());
            assert!(!ev.used_fallback_pool);
            assert!((1000..=3000).contains(&ev.post_gap_ms));
        }

        // Impossible combination falls back gracefully instead of panicking
        dir.set_filter(DirectorFilter {
            front: Some(Front::Western),
            faction: Some("Ottoman Empire".to_string()),
            languages: vec!["English".to_string()],
        });
        let ev = dir.next_speech();
        assert!(ev.used_fallback_pool);
        assert_eq!(ev.matching_pool_size, 20);

        dir.set_filter(DirectorFilter {
            front: None,
            faction: None,
            languages: vec!["German".to_string(), "Russian".to_string()],
        });
        for _ in 0..10 {
            let e = dir.next_speech();
            assert!(
                e.speech.language == "German" || e.speech.language == "Russian",
                "Unexpected language: {}",
                e.speech.language
            );
        }
    }

    #[test]
    fn deterministic_with_same_seed() {
        let m = synthetic_manifest(15);
        let mut d1 = SpeechDirector::new(
            m.clone(),
            DirectorConfig {
                seed: 123456,
                ..Default::default()
            },
        );
        let mut d2 = SpeechDirector::new(
            m,
            DirectorConfig {
                seed: 123456,
                ..Default::default()
            },
        );
        for _ in 0..30 {
            let e1 = d1.next_speech();
            let e2 = d2.next_speech();
            assert_eq!(e1.speech.id, e2.speech.id);
            assert_eq!(e1.post_gap_ms, e2.post_gap_ms);
        }
    }

    #[test]
    fn narrator_bridges_transition_between_fronts_cleanly() {
        let mut m = synthetic_manifest(10);
        for (i, fr) in [
            Front::Western,
            Front::Italian,
            Front::Eastern,
            Front::MiddleEast,
            Front::AirAssault,
        ]
        .iter()
        .copied()
        .enumerate()
        {
            m.speeches.push(Speech {
                id: format!("narr_{}", i),
                title: format!("{} Intro", fr.display_name()),
                operation: "Op".to_string(),
                map: "Map".to_string(),
                faction: "Narrator".to_string(),
                language: "English".to_string(),
                front: fr,
                role: SpeechRole::Narration,
                source_video: "test".to_string(),
                clip_path: format!("clips/narr_{}.flac", i),
                duration_s: 20.0,
                cues: vec![],
            });
            m.speeches.push(Speech {
                id: format!("vic_{}", i),
                title: format!("{} Victory", fr.display_name()),
                operation: "Op".to_string(),
                map: "Map".to_string(),
                faction: "British Empire".to_string(),
                language: "English".to_string(),
                front: fr,
                role: SpeechRole::Victory,
                source_video: "test".to_string(),
                clip_path: format!("clips/vic_{}.flac", i),
                duration_s: 18.0,
                cues: vec![],
            });
        }

        let mut dir = SpeechDirector::new(
            m,
            DirectorConfig {
                seed: 99,
                narrator_bridges: true,
                speeches_per_front: 2,
                filter: DirectorFilter {
                    front: None,
                    faction: None,
                    languages: Vec::new(),
                },
                ..Default::default()
            },
        );

        let e0 = dir.next_speech();
        let e1 = dir.next_speech();
        let e2 = dir.next_speech();
        let e3 = dir.next_speech();
        let e4 = dir.next_speech();
        if e0.speech.is_narration() {
            assert_eq!(e1.speech.front, e0.speech.front);
            assert!(!e1.speech.is_narration() && !e1.speech.is_victory());
            assert_eq!(e2.speech.front, e0.speech.front);
            assert!(!e2.speech.is_narration() && !e2.speech.is_victory());
            // Post-battle Victory speech plays right before transitioning to the next Front
            assert_eq!(e3.speech.front, e0.speech.front);
            assert!(e3.speech.is_victory());
            // Next Front starts with a new Woman's Narration bridge
            assert_ne!(e4.speech.front, e0.speech.front);
            assert!(e4.speech.is_narration());
        }

        let prev_front = e4.speech.front;
        dir.trigger_next_front();
        let e5 = dir.next_speech();
        assert_ne!(e5.speech.front, prev_front);
    }

    #[test]
    fn always_starts_with_narrator_intro_across_50_seeds() {
        // Synthetic pack where AirAssault has NO narrations (mirrors real pack)
        let mut m = synthetic_manifest(10);
        for (i, fr) in [Front::Western, Front::Italian, Front::Eastern, Front::MiddleEast]
            .iter()
            .copied()
            .enumerate()
        {
            m.speeches.push(Speech {
                id: format!("narr_intro_{}", i),
                title: format!("{} Intro", fr.display_name()),
                operation: "Op".to_string(),
                map: "Map".to_string(),
                faction: "Narrator".to_string(),
                language: "English".to_string(),
                front: fr,
                role: SpeechRole::Narration,
                source_video: "test".to_string(),
                clip_path: format!("clips/narr_intro_{}.flac", i),
                duration_s: 20.0,
                cues: vec![],
            });
            m.speeches.push(Speech {
                id: format!("narr_outro_{}", i),
                title: format!("{} Outro", fr.display_name()),
                operation: "Op".to_string(),
                map: "Map".to_string(),
                faction: "Narrator".to_string(),
                language: "English".to_string(),
                front: fr,
                role: SpeechRole::Narration,
                source_video: "test".to_string(),
                clip_path: format!("clips/narr_outro_{}.flac", i),
                duration_s: 20.0,
                cues: vec![],
            });
        }
        for seed in 0_u64..50 {
            let mut dir = SpeechDirector::new(
                m.clone(),
                DirectorConfig {
                    seed,
                    narrator_bridges: true,
                    speeches_per_front: 3,
                    ..Default::default()
                },
            );
            let first = dir.next_speech();
            assert!(
                first.speech.is_narration(),
                "Seed {} did not start with narration: {:?}",
                seed,
                first.speech.id
            );
            assert!(
                !first.speech.id.contains("outro"),
                "Seed {} started with outro instead of intro: {}",
                seed,
                first.speech.id
            );
        }

        // Also check real manifest if present
        let assets_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        if assets_dir.join("manifest.json").exists() {
            let real_m = Manifest::load(&assets_dir).unwrap();
            for seed in 0_u64..50 {
                let mut dir = SpeechDirector::new(
                    real_m.clone(),
                    DirectorConfig {
                        seed,
                        narrator_bridges: true,
                        speeches_per_front: 3,
                        ..Default::default()
                    },
                );
                let first = dir.next_speech();
                assert!(
                    first.speech.is_narration() && !first.speech.id.contains("outro"),
                    "Real manifest seed {} started with {:?}",
                    seed,
                    first.speech.id
                );
            }
        }
    }
}
