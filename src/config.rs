use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_FILENAME: &str = "war_voices_config.json";
const BED_EXTENSIONS: &[&str] = &["opus", "ogg", "flac", "wav", "mp3"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppConfig {
    pub speech_vol: f32,
    pub bed_vol: f32,
    pub bed_enabled: bool,
    /// Relative path (e.g. "assets/beds/loop.opus") when inside app dir, or absolute for external browse.
    pub selected_bed: Option<String>,
    /// Keep Ambience Bed volume locked proportionally to Speech Volume.
    pub volume_ratio_lock: bool,
    /// Locked ratio `bed_vol / speech_vol` applied whenever Speech Volume moves while locked.
    pub bed_to_speech_ratio: f32,
    /// Automatically analyze ambience loudness when loading/swapping a bed loop.
    pub auto_analyze_bed: bool,
    /// Filter speeches by front ("all", "western", "italian", "eastern", "middle_east", "air_assault", "other").
    pub front_filter: String,
    /// Filter speeches by faction ("all" or exact faction string).
    pub faction_filter: String,
    /// Legacy flag kept for backward compatibility (migrated into `selected_languages`).
    pub english_only: bool,
    /// Multi-select language filter (empty = all languages).
    pub selected_languages: Vec<String>,
    /// Play Woman's historical narration bridges when transitioning between fronts.
    pub narrator_bridges: bool,
    /// Number of officer speeches to play in a front before transitioning to the next front (1..=10).
    pub speeches_per_front: u8,
    /// Automatically use optimal randomized inter-speech pauses (1.2–3.2 s).
    pub auto_delay_mode: bool,
    /// Minimum inter-speech breathing pause in seconds.
    pub gap_min_s: f32,
    /// Maximum inter-speech breathing pause in seconds.
    pub gap_max_s: f32,
    /// Stable WASAPI/CPAL output device ID (None = System Default).
    pub output_device_id: Option<String>,
    /// Human-readable output device name fallback if OS re-enumerates endpoint IDs.
    pub output_device_name: Option<String>,
    /// Automatically trim oldest subtitle log lines after `log_max_lines`.
    pub log_auto_clear: bool,
    /// Maximum number of lines retained in the live subtitle log (10..=2000).
    pub log_max_lines: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            speech_vol: 1.0,
            bed_vol: 0.25,
            bed_enabled: false,
            selected_bed: None,
            volume_ratio_lock: true,
            bed_to_speech_ratio: 0.25,
            auto_analyze_bed: true,
            front_filter: "all".to_string(),
            faction_filter: "all".to_string(),
            english_only: false,
            selected_languages: Vec::new(),
            narrator_bridges: true,
            speeches_per_front: 3,
            auto_delay_mode: true,
            gap_min_s: 1.2,
            gap_max_s: 3.2,
            output_device_id: None,
            output_device_name: None,
            log_auto_clear: true,
            log_max_lines: 150,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedOption {
    pub stored_path: String,
    pub full_path: PathBuf,
    pub label: String,
}

pub fn format_bed_label(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Ambience Loop");
    let cleaned = stem.replace(['_', '-'], " ");
    let collapsed: Vec<&str> = cleaned.split_whitespace().collect();
    if collapsed.is_empty() {
        "Ambience Loop".to_string()
    } else {
        collapsed.join(" ")
    }
}

pub fn resolve_app_base_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("assets").exists() || dir.join(CONFIG_FILENAME).exists() {
                return dir.to_path_buf();
            }
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                if root.join("assets").exists() || root.join(CONFIG_FILENAME).exists() {
                    return root.to_path_buf();
                }
            }
            if !dir.ends_with("debug") && !dir.ends_with("release") && !dir.ends_with("deps") {
                return dir.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn resolve_assets_dir(cli_path: &Path) -> PathBuf {
    if cli_path.is_absolute() && cli_path.exists() {
        return cli_path.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join(cli_path);
            if beside.join("manifest.json").exists() || beside.join("beds").exists() {
                return beside;
            }
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let from_root = root.join(cli_path);
                if from_root.join("manifest.json").exists() || from_root.join("beds").exists() {
                    return from_root;
                }
            }
        }
    }
    if cli_path.exists() {
        return cli_path.to_path_buf();
    }
    resolve_app_base_dir().join(cli_path)
}

pub fn to_portable_path(base_dir: &Path, full_path: &Path) -> String {
    if let Ok(rel) = full_path.strip_prefix(base_dir) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if let (Ok(c_base), Ok(c_full)) = (fs::canonicalize(base_dir), fs::canonicalize(full_path)) {
        if let Ok(rel) = c_full.strip_prefix(&c_base) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    full_path.to_string_lossy().to_string()
}

pub fn resolve_bed_path(base_dir: &Path, stored: &str) -> PathBuf {
    let p = PathBuf::from(stored);
    if p.is_absolute() {
        p
    } else {
        base_dir.join(p)
    }
}

pub fn scan_beds_dir(base_dir: &Path, assets_dir: &Path) -> Vec<BedOption> {
    let beds_dir = assets_dir.join("beds");
    let mut results = Vec::new();
    let Ok(entries) = fs::read_dir(&beds_dir) else {
        return results;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_supported = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| BED_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false);
        if !is_supported {
            continue;
        }
        let stored_path = to_portable_path(base_dir, &path);
        let label = format_bed_label(&path);
        results.push(BedOption {
            stored_path,
            full_path: path,
            label,
        });
    }

    results.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    results
}

impl AppConfig {
    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<AppConfig>(&raw)
                .map(|c| c.sanitized())
                .unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let clean = self.clone().sanitized();
        let json = serde_json::to_string_pretty(&clean)?;
        let tmp_path = path.with_extension("json.tmp");
        if fs::write(&tmp_path, &json).is_ok() {
            if fs::rename(&tmp_path, path).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(&tmp_path);
        }
        fs::write(path, json)
            .with_context(|| format!("Failed to save config to {}", path.display()))?;
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        if !self.speech_vol.is_finite() {
            self.speech_vol = 1.0;
        }
        if !self.bed_vol.is_finite() {
            self.bed_vol = 0.25;
        }
        if !self.bed_to_speech_ratio.is_finite() {
            self.bed_to_speech_ratio = 0.25;
        }
        if !self.gap_min_s.is_finite() {
            self.gap_min_s = 2.0;
        }
        if !self.gap_max_s.is_finite() {
            self.gap_max_s = 5.0;
        }
        self.speech_vol = self.speech_vol.clamp(0.0, 1.5);
        self.bed_vol = self.bed_vol.clamp(0.0, 1.0);
        self.bed_to_speech_ratio = self.bed_to_speech_ratio.clamp(0.0, 1.5);
        self.gap_min_s = self.gap_min_s.clamp(0.0, 15.0);
        self.gap_max_s = self.gap_max_s.clamp(self.gap_min_s, 20.0);
        if self.front_filter.trim().is_empty() {
            self.front_filter = "all".to_string();
        }
        if self.faction_filter.trim().is_empty() {
            self.faction_filter = "all".to_string();
        }
        if self.english_only && self.selected_languages.is_empty() {
            self.selected_languages.push("English".to_string());
            self.english_only = false;
        }
        let mut dedup: Vec<String> = Vec::new();
        for lang in self.selected_languages.drain(..) {
            let trimmed = lang.trim();
            if !trimmed.is_empty() && !dedup.iter().any(|x| x.eq_ignore_ascii_case(trimmed)) {
                dedup.push(trimmed.to_string());
            }
        }
        dedup.sort_by_key(|s| s.to_ascii_lowercase());
        self.selected_languages = dedup;
        self.speeches_per_front = self.speeches_per_front.clamp(1, 10);
        self.log_max_lines = self.log_max_lines.clamp(10, 2000);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_portable_paths() {
        let tmp = std::env::temp_dir().join("war_voices_cfg_test");
        let _ = fs::remove_dir_all(&tmp);
        let beds_dir = tmp.join("assets").join("beds");
        fs::create_dir_all(&beds_dir).unwrap();
        let sample_bed = beds_dir.join("Trench_Rain_Loop.opus");
        fs::write(&sample_bed, b"dummy").unwrap();

        let scanned = scan_beds_dir(&tmp, &tmp.join("assets"));
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].stored_path, "assets/beds/Trench_Rain_Loop.opus");
        assert_eq!(scanned[0].label, "Trench Rain Loop");

        let cfg = AppConfig {
            speech_vol: 1.15,
            bed_vol: 0.32,
            bed_enabled: true,
            selected_bed: Some(scanned[0].stored_path.clone()),
            volume_ratio_lock: true,
            bed_to_speech_ratio: 0.28,
            auto_analyze_bed: true,
            front_filter: "western".to_string(),
            faction_filter: "British Empire".to_string(),
            english_only: false,
            selected_languages: vec!["English".to_string()],
            narrator_bridges: true,
            speeches_per_front: 4,
            auto_delay_mode: false,
            gap_min_s: 1.5,
            gap_max_s: 4.5,
            output_device_id: Some("wasapi:{test-id}".to_string()),
            output_device_name: Some("Test Speakers".to_string()),
            log_auto_clear: true,
            log_max_lines: 120,
        };
        let cfg_path = tmp.join(CONFIG_FILENAME);
        cfg.save_to(&cfg_path).unwrap();
        let loaded = AppConfig::load_from(&cfg_path);
        assert_eq!(loaded, cfg);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn config_handles_nan_infinity_corrupt_json_and_legacy() {
        let dirty = AppConfig {
            speech_vol: f32::NAN,
            bed_vol: f32::INFINITY,
            bed_enabled: false,
            selected_bed: None,
            volume_ratio_lock: true,
            bed_to_speech_ratio: f32::NAN,
            auto_analyze_bed: true,
            front_filter: "".to_string(),
            faction_filter: "  ".to_string(),
            english_only: false,
            selected_languages: Vec::new(),
            narrator_bridges: false,
            speeches_per_front: 0,
            auto_delay_mode: true,
            gap_min_s: f32::NEG_INFINITY,
            gap_max_s: 0.5,
            output_device_id: None,
            output_device_name: None,
            log_auto_clear: true,
            log_max_lines: 0,
        }
        .sanitized();

        assert!(dirty.speech_vol.is_finite() && (0.0..=1.5).contains(&dirty.speech_vol));
        assert!(dirty.bed_vol.is_finite() && (0.0..=1.0).contains(&dirty.bed_vol));
        assert!(dirty.bed_to_speech_ratio.is_finite());
        assert_eq!(dirty.front_filter, "all");
        assert_eq!(dirty.faction_filter, "all");
        assert!(dirty.gap_max_s >= dirty.gap_min_s);
        assert_eq!(dirty.speeches_per_front, 1);
        assert_eq!(dirty.log_max_lines, 10);

        let tmp = std::env::temp_dir().join("war_voices_corrupt_cfg.json");
        fs::write(&tmp, "{broken json").unwrap();
        assert_eq!(AppConfig::load_from(&tmp), AppConfig::default());

        fs::write(&tmp, r#"{"speech_vol": 0.75}"#).unwrap();
        let legacy = AppConfig::load_from(&tmp);
        assert!((legacy.speech_vol - 0.75).abs() < 1e-6);
        assert!(legacy.volume_ratio_lock);
        assert_eq!(legacy.log_max_lines, 150);

        let _ = fs::remove_file(&tmp);
    }
}
