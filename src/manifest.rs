use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Front {
    Western,
    Italian,
    Eastern,
    MiddleEast,
    AirAssault,
    Other,
}

impl Front {
    pub const ALL: [Front; 6] = [
        Front::Western,
        Front::Italian,
        Front::Eastern,
        Front::MiddleEast,
        Front::AirAssault,
        Front::Other,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Front::Western => "western",
            Front::Italian => "italian",
            Front::Eastern => "eastern",
            Front::MiddleEast => "middle_east",
            Front::AirAssault => "air_assault",
            Front::Other => "other",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "western" => Some(Front::Western),
            "italian" => Some(Front::Italian),
            "eastern" => Some(Front::Eastern),
            "middle_east" => Some(Front::MiddleEast),
            "air_assault" => Some(Front::AirAssault),
            "other" => Some(Front::Other),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Front::Western => "Western Front",
            Front::Italian => "Italian Front",
            Front::Eastern => "Eastern Front",
            Front::MiddleEast => "Middle East",
            Front::AirAssault => "Air Assault",
            Front::Other => "Other",
        }
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            Front::Western => "WESTERN",
            Front::Italian => "ITALIAN",
            Front::Eastern => "EASTERN",
            Front::MiddleEast => "MIDDLE EAST",
            Front::AirAssault => "AIR ASSAULT",
            Front::Other => "OTHER",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechRole {
    Attacker,
    Defender,
    Briefing,
    Narration,
    Victory,
}

impl SpeechRole {
    pub fn display_name(self) -> &'static str {
        match self {
            SpeechRole::Attacker => "Attacker",
            SpeechRole::Defender => "Defender",
            SpeechRole::Briefing => "Briefing",
            SpeechRole::Narration => "Narrator",
            SpeechRole::Victory => "Victory",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubtitleCue {
    pub start_s: f64,
    pub end_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_text: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Speech {
    pub id: String,
    pub title: String,
    pub operation: String,
    pub map: String,
    pub faction: String,
    pub language: String,
    pub front: Front,
    pub role: SpeechRole,
    pub source_video: String,
    pub clip_path: String,
    pub duration_s: f64,
    #[serde(default)]
    pub cues: Vec<SubtitleCue>,
}

impl Speech {
    #[allow(dead_code)]
    pub fn is_english(&self) -> bool {
        let lang = self.language.trim().to_ascii_lowercase();
        lang == "en" || lang.starts_with("english")
    }

    pub fn is_narration(&self) -> bool {
        self.role == SpeechRole::Narration
    }

    pub fn is_victory(&self) -> bool {
        self.role == SpeechRole::Victory
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    #[allow(dead_code)]
    pub version: u32,
    pub sample_rate: u32,
    #[allow(dead_code)]
    pub channels: u16,
    pub speeches: Vec<Speech>,
    #[serde(skip)]
    pub assets_dir: PathBuf,
    #[serde(skip)]
    pub factions: Vec<String>,
    #[serde(skip)]
    pub languages: Vec<String>,
}

impl Manifest {
    pub fn load(assets_dir: &Path) -> Result<Self> {
        let manifest_path = assets_dir.join("manifest.json");
        Self::load_file(&manifest_path, assets_dir)
    }

    pub fn load_file(manifest_path: &Path, assets_dir: &Path) -> Result<Self> {
        let raw = fs::read_to_string(manifest_path)
            .with_context(|| format!("Failed to read {}", manifest_path.display()))?;
        let mut manifest: Manifest = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse {}", manifest_path.display()))?;
        manifest.assets_dir = assets_dir.to_path_buf();
        manifest.validate_and_index()?;
        Ok(manifest)
    }

    pub fn validate_and_index(&mut self) -> Result<()> {
        if self.speeches.is_empty() {
            bail!("Manifest contains zero speeches");
        }
        if self.sample_rate != 48_000 {
            bail!(
                "Expected 48000 Hz asset manifest, found {} Hz",
                self.sample_rate
            );
        }

        let mut seen_ids = BTreeSet::new();
        let mut faction_set = BTreeSet::new();
        let mut language_set = BTreeSet::new();

        for sp in &mut self.speeches {
            if sp.id.trim().is_empty() {
                bail!("Manifest contains a speech with an empty id");
            }
            if !seen_ids.insert(sp.id.clone()) {
                bail!("Duplicate speech id in manifest: {}", sp.id);
            }
            if !sp.duration_s.is_finite() || sp.duration_s <= 0.0 {
                bail!("Speech {} has invalid duration_s: {}", sp.id, sp.duration_s);
            }
            if !sp.faction.trim().is_empty()
                && !sp.is_narration()
                && !sp.faction.trim().eq_ignore_ascii_case("narrator")
            {
                faction_set.insert(sp.faction.trim().to_string());
            }
            if !sp.language.trim().is_empty() && !sp.is_narration() {
                language_set.insert(sp.language.trim().to_string());
            }

            let mut prev_start = -1.0_f64;
            for cue in &mut sp.cues {
                if !cue.start_s.is_finite() || !cue.end_s.is_finite() {
                    bail!("Speech {} has non-finite cue timestamp", sp.id);
                }
                if cue.start_s < 0.0 {
                    cue.start_s = 0.0;
                }
                if cue.end_s < cue.start_s {
                    cue.end_s = cue.start_s;
                }
                if cue.start_s + 0.05 < prev_start {
                    bail!(
                        "Speech {} has non-monotonic cue start {} after {}",
                        sp.id,
                        cue.start_s,
                        prev_start
                    );
                }
                prev_start = cue.start_s;
            }
        }

        self.factions = faction_set.into_iter().collect();
        self.languages = language_set.into_iter().collect();
        Ok(())
    }

    pub fn clip_full_path(&self, rel: &str) -> PathBuf {
        self.assets_dir.join(rel)
    }

    #[allow(dead_code)]
    pub fn available_fronts(&self) -> Vec<Front> {
        let mut set = BTreeSet::new();
        for s in &self.speeches {
            set.insert(s.front);
        }
        set.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_roundtrip_and_english_check() {
        for f in Front::ALL {
            assert_eq!(Front::from_id(f.id()), Some(f));
        }
        let sp = Speech {
            id: "s1".to_string(),
            title: "Test".to_string(),
            operation: "Op".to_string(),
            map: "Map".to_string(),
            faction: "British Empire".to_string(),
            language: "English".to_string(),
            front: Front::Western,
            role: SpeechRole::Attacker,
            source_video: "test".to_string(),
            clip_path: "clips/s1.flac".to_string(),
            duration_s: 30.0,
            cues: vec![
                SubtitleCue {
                    start_s: 0.0,
                    end_s: 5.0,
                    original_text: None,
                    text: "Hold the line.".to_string(),
                },
                SubtitleCue {
                    start_s: 5.0,
                    end_s: 10.0,
                    original_text: None,
                    text: "Push forward.".to_string(),
                },
            ],
        };
        assert!(sp.is_english());
    }

    #[test]
    fn local_manifest_validates_if_present() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mp = dir.join("manifest.json");
        if !mp.exists() {
            return;
        }
        let m = Manifest::load(&dir).expect("local assets/manifest.json should load cleanly");
        assert!(!m.speeches.is_empty());
        for sp in &m.speeches {
            assert!(
                m.clip_full_path(&sp.clip_path).exists(),
                "Missing clip {}",
                sp.clip_path
            );
        }
    }

    #[test]
    fn stress_decode_all_speeches_if_present() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mp = dir.join("manifest.json");
        if !mp.exists() {
            return;
        }
        let m = Manifest::load(&dir).unwrap();
        let mut total_s = 0.0_f64;
        for sp in &m.speeches {
            let p = m.clip_full_path(&sp.clip_path);
            let frames = crate::dsp::decode_flac_stereo(&p)
                .unwrap_or_else(|e| panic!("Failed to decode {}: {}", sp.clip_path, e));
            assert!(!frames.is_empty(), "Empty speech {}", sp.clip_path);
            let mut sum_sq = 0.0_f64;
            let mut peak = 0.0_f32;
            for &(l, r) in &frames {
                assert!(l.is_finite() && r.is_finite(), "Non-finite sample in {}", sp.clip_path);
                peak = peak.max(l.abs()).max(r.abs());
                sum_sq += 0.5 * ((l as f64) * (l as f64) + (r as f64) * (r as f64));
            }
            let rms_db = crate::dsp::lin_to_db((sum_sq / frames.len() as f64).sqrt() as f32);
            assert!(rms_db > -45.0, "Speech {} appears silent ({:.2} dBFS)", sp.clip_path, rms_db);
            assert!(peak <= 1.001, "Speech {} exceeds 0 dBFS ({:.3})", sp.clip_path, peak);
            let actual_s = frames.len() as f64 / 48_000.0;
            assert!(
                (actual_s - sp.duration_s).abs() <= 0.25,
                "Duration mismatch in {}: manifest={:.2}s actual={:.2}s",
                sp.clip_path,
                sp.duration_s,
                actual_s
            );
            total_s += actual_s;
        }
        println!(
            "Full FLAC stress decode passed: {} speeches ({:.1} min total stereo 48kHz, 0 corrupt, 0 silent, 0 NaN)",
            m.speeches.len(),
            total_s / 60.0
        );
    }
}
