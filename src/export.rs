use crate::director::{DirectorConfig, SpeechDirector};
use crate::dsp::{BedStreamer, INTERNAL_SR, MixEngine, decode_flac_stereo, lin_to_db};
use crate::manifest::Manifest;
use anyhow::{Context, Result, bail};
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub struct ExportOptions {
    pub minutes: f64,
    pub out_path: PathBuf,
    pub also_opus: bool,
    pub director_cfg: DirectorConfig,
    pub bed_path: Option<PathBuf>,
    pub speech_vol: f32,
    pub bed_vol: f32,
    pub progress_permille: Option<Arc<AtomicU32>>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct ExportTranscriptEntry {
    pub time_s: f64,
    pub label: String,
    pub original_text: Option<String>,
    pub text: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ExportReport {
    pub out_path: PathBuf,
    pub opus_path: Option<PathBuf>,
    pub transcript_path: PathBuf,
    pub total_frames: usize,
    pub duration_s: f64,
    pub peak_dbfs: f32,
    pub rms_dbfs: f32,
    pub speeches_played: usize,
    pub transcript_entries: Vec<ExportTranscriptEntry>,
}

pub fn run_export(manifest: Manifest, opts: &ExportOptions) -> Result<ExportReport> {
    if !opts.minutes.is_finite() || opts.minutes <= 0.0 {
        bail!("--export-minutes must be a positive finite number");
    }

    let total_frames = ((opts.minutes * 60.0) * (INTERNAL_SR as f64)).round() as usize;
    let bed = match &opts.bed_path {
        Some(p) => Some(BedStreamer::open(p)?),
        None => None,
    };
    let bed_enabled = bed.is_some();
    let mut director = SpeechDirector::new(manifest, opts.director_cfg.clone());
    let mut mix = MixEngine::new(bed, opts.speech_vol, opts.bed_vol, bed_enabled);

    let mut interleaved_i32: Vec<i32> = Vec::with_capacity(total_frames * 2);
    let mut peak_lin = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    let mut transcript_entries = Vec::new();
    let mut speeches_played = 0usize;

    let report_stride = (total_frames / 100).max(4096);

    for frame_idx in 0..total_frames {
        if frame_idx % report_stride == 0 {
            if let Some(cancel) = &opts.cancel_flag {
                if cancel.load(Ordering::Relaxed) {
                    bail!("Export cancelled by user");
                }
            }
            if let Some(prog) = &opts.progress_permille {
                let pm = ((frame_idx as f64 / total_frames.max(1) as f64) * 850.0) as u32;
                prog.store(pm.min(850), Ordering::Relaxed);
            }
        }

        if mix.is_speech_finished() {
            let start_s = (frame_idx as f64) / (INTERNAL_SR as f64);
            let ev = director.next_speech();
            let full_path = director.manifest().clip_full_path(&ev.speech.clip_path);
            let stereo = decode_flac_stereo(&full_path)?;
            mix.load_speech_buffer(stereo, ev.post_gap_ms);
            speeches_played += 1;

            transcript_entries.push(ExportTranscriptEntry {
                time_s: start_s,
                label: if ev.speech.is_narration() {
                    "=== NARRATOR ===".to_string()
                } else if ev.speech.is_victory() {
                    format!("=== VICTORY — {} ===", ev.speech.faction.to_uppercase())
                } else {
                    format!("=== {} ===", ev.speech.faction.to_uppercase())
                },
                original_text: None,
                text: format!(
                    "{} — {} ({}, {})",
                    ev.speech.operation,
                    ev.speech.map,
                    ev.speech.language,
                    ev.speech.role.display_name()
                ),
            });
            for cue in &ev.speech.cues {
                let cue_t = start_s + cue.start_s;
                if cue_t < (total_frames as f64 / INTERNAL_SR as f64) {
                    transcript_entries.push(ExportTranscriptEntry {
                        time_s: cue_t,
                        label: ev.speech.faction.clone(),
                        original_text: cue.original_text.clone(),
                        text: cue.text.clone(),
                    });
                }
            }
        }

        let (mut l, mut r) = mix.next_frame_48k();
        let remain = total_frames - frame_idx;
        if remain < 1440 {
            let g = (remain as f32) / 1440.0;
            l *= g;
            r *= g;
        }
        if !l.is_finite() || !r.is_finite() {
            bail!(
                "Non-finite sample encountered during export at frame {}",
                frame_idx
            );
        }

        peak_lin = peak_lin.max(l.abs()).max(r.abs());
        sum_sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);

        let il = (l.clamp(-1.0, 1.0) * 32767.0).round() as i32;
        let ir = (r.clamp(-1.0, 1.0) * 32767.0).round() as i32;
        interleaved_i32.push(il.clamp(-32768, 32767));
        interleaved_i32.push(ir.clamp(-32768, 32767));
    }

    if let Some(prog) = &opts.progress_permille {
        prog.store(880, Ordering::Relaxed);
    }

    if let Some(parent) = opts.out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let ext = opts
        .out_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("flac")
        .to_ascii_lowercase();

    let mut opus_path = None;
    match ext.as_str() {
        "wav" => {
            write_wav_i16(&opts.out_path, &interleaved_i32)?;
            if opts.also_opus {
                let op = opts.out_path.with_extension("opus");
                transcode_to_opus(&opts.out_path, &op)?;
                opus_path = Some(op);
            }
        }
        "opus" => {
            let tmp_flac = opts.out_path.with_extension("tmp.flac");
            write_flac_i16(&tmp_flac, &interleaved_i32)?;
            let res = transcode_to_opus(&tmp_flac, &opts.out_path);
            let _ = std::fs::remove_file(&tmp_flac);
            res?;
            opus_path = Some(opts.out_path.clone());
        }
        _ => {
            write_flac_i16(&opts.out_path, &interleaved_i32)?;
            if opts.also_opus {
                let op = opts.out_path.with_extension("opus");
                transcode_to_opus(&opts.out_path, &op)?;
                opus_path = Some(op);
            }
        }
    }

    let transcript_path = opts.out_path.with_extension("transcript.txt");
    let mut tf = File::create(&transcript_path)?;
    writeln!(
        tf,
        "# war-voices-director export | seed={} | duration={:.1}s | speeches={}",
        opts.director_cfg.seed,
        total_frames as f64 / INTERNAL_SR as f64,
        speeches_played
    )?;
    for entry in &transcript_entries {
        let mins = (entry.time_s / 60.0).floor() as u32;
        let secs = entry.time_s - (mins as f64) * 60.0;
        if let Some(orig) = entry.original_text.as_deref() {
            if !orig.trim().is_empty() && orig.trim() != entry.text.trim() {
                writeln!(tf, "[{:02}:{:04.1}] <{}> {}", mins, secs, entry.label, orig)?;
                writeln!(tf, "           [EN] {}", entry.text)?;
                continue;
            }
        }
        writeln!(tf, "[{:02}:{:04.1}] <{}> {}", mins, secs, entry.label, entry.text)?;
    }

    if let Some(prog) = &opts.progress_permille {
        prog.store(1000, Ordering::Relaxed);
    }

    let rms_lin = (sum_sq / ((total_frames * 2).max(1) as f64)).sqrt() as f32;
    Ok(ExportReport {
        out_path: opts.out_path.clone(),
        opus_path,
        transcript_path,
        total_frames,
        duration_s: (total_frames as f64) / (INTERNAL_SR as f64),
        peak_dbfs: lin_to_db(peak_lin),
        rms_dbfs: lin_to_db(rms_lin),
        speeches_played,
        transcript_entries,
    })
}

fn write_flac_i16(path: &Path, samples_interleaved: &[i32]) -> Result<()> {
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| anyhow::anyhow!("FLAC encoder config error: {:?}", e))?;
    let source =
        flacenc::source::MemSource::from_samples(samples_interleaved, 2, 16, INTERNAL_SR as usize);
    let flac_stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| anyhow::anyhow!("FLAC encode failed: {:?}", e))?;
    let mut sink = ByteSink::new();
    flac_stream
        .write(&mut sink)
        .map_err(|e| anyhow::anyhow!("FLAC bitstream write failed: {:?}", e))?;
    std::fs::write(path, sink.as_slice())
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn write_wav_i16(path: &Path, samples_interleaved: &[i32]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: INTERNAL_SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("Failed to create WAV {}", path.display()))?;
    for &s in samples_interleaved {
        writer.write_sample(s as i16)?;
    }
    writer.finalize()?;
    Ok(())
}

fn transcode_to_opus(src: &Path, dst: &Path) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-v",
        "warning",
        "-i",
        src.to_str().unwrap_or_default(),
        "-c:a",
        "libopus",
        "-b:a",
        "128k",
        "-vbr",
        "on",
        dst.to_str().unwrap_or_default(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let status = cmd
        .status()
        .context("Failed to invoke ffmpeg for .opus conversion (ensure ffmpeg is in PATH)")?;
    if !status.success() {
        bail!("ffmpeg opus encoding failed with status {}", status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Front, Speech, SpeechRole, SubtitleCue};

    fn write_stereo_tone_flac(path: &Path, freq_hz: f32, frames: usize) {
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * freq_hz * (i as f32) / (INTERNAL_SR as f32)).sin() * 0.4;
            let v = (s * 32767.0).round() as i32;
            pcm.push(v);
            pcm.push(v);
        }
        let cfg = flacenc::config::Encoder::default().into_verified().unwrap();
        let src = flacenc::source::MemSource::from_samples(&pcm, 2, 16, INTERNAL_SR as usize);
        let stream = flacenc::encode_with_fixed_block_size(&cfg, src, cfg.block_size).unwrap();
        let mut sink = ByteSink::new();
        stream.write(&mut sink).unwrap();
        std::fs::write(path, sink.as_slice()).unwrap();
    }

    #[test]
    fn export_flac_wav_cancel_and_invalid_duration() {
        let tmp = std::env::temp_dir().join("war_voices_export_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let clips = tmp.join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        write_stereo_tone_flac(&clips.join("s0.flac"), 520.0, 24_000);

        let mut manifest = Manifest {
            version: 1,
            sample_rate: INTERNAL_SR,
            channels: 2,
            speeches: vec![Speech {
                id: "s0".to_string(),
                title: "Test Speech".to_string(),
                operation: "Op Test".to_string(),
                map: "Test Map".to_string(),
                faction: "British Empire".to_string(),
                language: "English".to_string(),
                front: Front::Western,
                role: SpeechRole::Attacker,
                source_video: "test".to_string(),
                clip_path: "clips/s0.flac".to_string(),
                duration_s: 0.5,
                cues: vec![SubtitleCue {
                    start_s: 0.0,
                    end_s: 0.5,
                    original_text: None,
                    text: "Forward!".to_string(),
                }],
            }],
            assets_dir: tmp.clone(),
            factions: vec!["British Empire".to_string()],
            languages: vec!["English".to_string()],
        };
        manifest.validate_and_index().unwrap();

        // Invalid duration
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let opts = ExportOptions {
                minutes: bad,
                out_path: tmp.join("bad.flac"),
                also_opus: false,
                director_cfg: DirectorConfig::default(),
                bed_path: None,
                speech_vol: 1.0,
                bed_vol: 0.25,
                progress_permille: None,
                cancel_flag: None,
            };
            assert!(run_export(manifest.clone(), &opts).is_err());
        }

        // Cancel
        let cancel = Arc::new(AtomicBool::new(true));
        let cancel_opts = ExportOptions {
            minutes: 0.1,
            out_path: tmp.join("cancel.flac"),
            also_opus: false,
            director_cfg: DirectorConfig::default(),
            bed_path: None,
            speech_vol: 1.0,
            bed_vol: 0.25,
            progress_permille: None,
            cancel_flag: Some(cancel),
        };
        assert!(run_export(manifest.clone(), &cancel_opts).is_err());

        // FLAC + WAV
        let p_flac = tmp.join("out.flac");
        let rep = run_export(
            manifest.clone(),
            &ExportOptions {
                minutes: 0.05,
                out_path: p_flac.clone(),
                also_opus: false,
                director_cfg: DirectorConfig {
                    seed: 42,
                    gap_min_s: 0.2,
                    gap_max_s: 0.2,
                    ..Default::default()
                },
                bed_path: None,
                speech_vol: 1.0,
                bed_vol: 0.25,
                progress_permille: None,
                cancel_flag: None,
            },
        )
        .unwrap();
        assert!(p_flac.exists() && rep.transcript_path.exists());
        assert!(rep.peak_dbfs <= -1.40);
        assert!(rep.rms_dbfs > -35.0);

        let p_wav = tmp.join("out.wav");
        let rep_w = run_export(
            manifest,
            &ExportOptions {
                minutes: 0.05,
                out_path: p_wav.clone(),
                also_opus: false,
                director_cfg: DirectorConfig {
                    seed: 42,
                    gap_min_s: 0.2,
                    gap_max_s: 0.2,
                    ..Default::default()
                },
                bed_path: None,
                speech_vol: 1.0,
                bed_vol: 0.25,
                progress_permille: None,
                cancel_flag: None,
            },
        )
        .unwrap();
        assert!(p_wav.exists() && rep_w.peak_dbfs <= -1.40);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
