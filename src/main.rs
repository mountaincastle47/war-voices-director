#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod director;
mod dsp;
mod export;
mod gui;
mod manifest;

use crate::config::{
    AppConfig, CONFIG_FILENAME, resolve_app_base_dir, resolve_assets_dir, resolve_bed_path,
    to_portable_path,
};
use crate::director::{DirectorConfig, DirectorFilter};
use crate::export::{ExportOptions, run_export};
use crate::gui::{GuiLaunchArgs, run_gui};
use crate::manifest::{Front, Manifest};
use anyhow::Result;
use clap::Parser;
use rand::Rng;
use std::path::PathBuf;

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    let has_cli_args = std::env::args_os().len() > 1;
    if has_cli_args {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_cli() {}

#[derive(Parser, Debug)]
#[command(
    name = "war-voices-director",
    version,
    about = "Standalone pure-Rust infinite pre-battle speech player, desktop DSP mixer, and offline exporter"
)]
struct Cli {
    /// Path to the assets directory containing manifest.json, clips/, and beds/
    #[arg(long, default_value = "assets")]
    assets: PathBuf,

    /// Optional deterministic RNG seed (defaults to OS entropy)
    #[arg(long)]
    seed: Option<u64>,

    /// Filter by front (all, western, italian, eastern, middle_east, air_assault, other)
    #[arg(long)]
    front: Option<String>,

    /// Filter by faction name (or "all")
    #[arg(long)]
    faction: Option<String>,

    /// Play English-language speeches only
    #[arg(long, default_value_t = false)]
    english_only: bool,

    /// Comma-separated language filter (e.g. --languages German,French)
    #[arg(long)]
    languages: Option<String>,

    /// Disable Woman's historical narration bridges between fronts
    #[arg(long, default_value_t = false)]
    no_narrator: bool,

    /// Optional seamless looping ambience bed file (.opus, .ogg, .flac, .wav, .mp3)
    #[arg(long)]
    bed: Option<PathBuf>,

    /// Disable ambience bed on startup
    #[arg(long, default_value_t = false)]
    no_bed: bool,

    /// Speech volume multiplier (0.0 .. 1.5)
    #[arg(long)]
    speech_vol: Option<f32>,

    /// Background ambience bed volume multiplier (0.0 .. 1.0)
    #[arg(long)]
    bed_vol: Option<f32>,

    /// Minimum inter-speech pause gap in seconds
    #[arg(long)]
    gap_min: Option<f32>,

    /// Maximum inter-speech pause gap in seconds
    #[arg(long)]
    gap_max: Option<f32>,

    /// Preferred audio output device name or endpoint ID
    #[arg(long)]
    device: Option<String>,

    /// Headless offline export mode: render N minutes faster-than-realtime
    #[arg(long)]
    export_minutes: Option<f64>,

    /// Output audio path for offline export (.flac, .wav, or .opus)
    #[arg(long)]
    out: Option<PathBuf>,

    /// Also transcode exported audio to .opus via ffmpeg alongside the primary output
    #[arg(long, default_value_t = false)]
    also_opus: bool,
}

fn main() -> Result<()> {
    attach_parent_console_if_cli();
    let cli = Cli::parse();

    let base_dir = resolve_app_base_dir();
    let assets_dir = resolve_assets_dir(&cli.assets);
    let config_path = base_dir.join(CONFIG_FILENAME);
    let mut cfg = AppConfig::load_from(&config_path);

    if let Some(sv) = cli.speech_vol {
        cfg.speech_vol = sv;
    }
    if let Some(bv) = cli.bed_vol {
        cfg.bed_vol = bv;
    }
    if let Some(f) = &cli.front {
        cfg.front_filter = f.clone();
    }
    if let Some(fac) = &cli.faction {
        cfg.faction_filter = fac.clone();
    }
    if cli.english_only {
        cfg.selected_languages = vec!["English".to_string()];
    }
    if let Some(langs) = &cli.languages {
        cfg.selected_languages = langs
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if cli.no_narrator {
        cfg.narrator_bridges = false;
    }
    if let Some(g) = cli.gap_min {
        cfg.gap_min_s = g;
        cfg.auto_delay_mode = false;
    }
    if let Some(g) = cli.gap_max {
        cfg.gap_max_s = g;
        cfg.auto_delay_mode = false;
    }
    if cli.no_bed {
        cfg.bed_enabled = false;
    }
    if let Some(bed_cli) = &cli.bed {
        cfg.selected_bed = Some(to_portable_path(&base_dir, bed_cli));
        if !cli.no_bed {
            cfg.bed_enabled = true;
        }
    }
    if let Some(dev_cli) = &cli.device {
        cfg.output_device_id = None;
        cfg.output_device_name = Some(dev_cli.clone());
    }
    cfg = cfg.sanitized();

    let seed = cli.seed.unwrap_or_else(|| {
        let mut rng = rand::rng();
        rng.random::<u64>()
    });

    if let Some(minutes) = cli.export_minutes {
        let manifest = Manifest::load(&assets_dir)?;
        let out_path = cli
            .out
            .unwrap_or_else(|| PathBuf::from(format!("voices_{}m_seed{}.flac", minutes, seed)));
        let bed_path = if cfg.bed_enabled {
            cli.bed.clone().or_else(|| {
                cfg.selected_bed
                    .as_deref()
                    .map(|s| resolve_bed_path(&base_dir, s))
                    .filter(|p| p.exists())
            })
        } else {
            None
        };

        let filter = DirectorFilter {
            front: if cfg.front_filter.eq_ignore_ascii_case("all") {
                None
            } else {
                Front::from_id(&cfg.front_filter)
            },
            faction: if cfg.faction_filter.eq_ignore_ascii_case("all") {
                None
            } else {
                Some(cfg.faction_filter.clone())
            },
            languages: cfg.selected_languages.clone(),
        };

        println!(
            "Rendering {:.2} min offline speech session (seed={}, front={}, faction={}, langs={})...",
            minutes,
            seed,
            cfg.front_filter,
            cfg.faction_filter,
            if cfg.selected_languages.is_empty() {
                "all".to_string()
            } else {
                cfg.selected_languages.join(",")
            }
        );
        let t0 = std::time::Instant::now();
        let rep = run_export(
            manifest,
            &ExportOptions {
                minutes,
                out_path,
                also_opus: cli.also_opus,
                director_cfg: DirectorConfig {
                    seed,
                    filter,
                    gap_min_s: if cfg.auto_delay_mode { 1.2 } else { cfg.gap_min_s },
                    gap_max_s: if cfg.auto_delay_mode { 3.2 } else { cfg.gap_max_s },
                    narrator_bridges: cfg.narrator_bridges,
                    speeches_per_front: cfg.speeches_per_front,
                },
                bed_path,
                speech_vol: cfg.speech_vol,
                bed_vol: cfg.bed_vol,
                progress_permille: None,
                cancel_flag: None,
            },
        )?;
        let wall_s = t0.elapsed().as_secs_f64();
        println!(
            "Export complete in {:.2}s ({:.1}x realtime):",
            wall_s,
            rep.duration_s / wall_s.max(0.001)
        );
        println!("  Audio      : {}", rep.out_path.display());
        if let Some(op) = &rep.opus_path {
            println!("  Opus       : {}", op.display());
        }
        println!("  Transcript : {}", rep.transcript_path.display());
        println!(
            "  Metrics    : {:.2}s | {} speeches | RMS {:.2} dBFS | Peak {:.2} dBFS",
            rep.duration_s, rep.speeches_played, rep.rms_dbfs, rep.peak_dbfs
        );
        return Ok(());
    }

    let manifest_res = Manifest::load(&assets_dir).map_err(|e| format!("{:#}", e));
    run_gui(GuiLaunchArgs {
        base_dir,
        assets_dir,
        config_path,
        config: cfg,
        seed,
        manifest: manifest_res,
    })
}
