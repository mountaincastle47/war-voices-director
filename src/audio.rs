use crate::director::{DirectorConfig, DirectorFilter, SpeechDirector};
use crate::dsp::{BedStreamer, INTERNAL_SR, MixEngine, StereoResampler, decode_flac_stereo};
use crate::manifest::{Front, Manifest, SpeechRole, SubtitleCue};
use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, I24, OutputCallbackInfo, SampleFormat, SizedSample, Stream, StreamConfig};
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct SubtitleLogLine {
    pub timestamp_s: f64,
    pub faction: String,
    pub original_text: Option<String>,
    pub text: String,
    pub is_header: bool,
    pub is_narration: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub sample_rate: u32,
    pub channels: u16,
}

pub fn enumerate_output_devices() -> Vec<OutputDeviceInfo> {
    let host = cpal::default_host();
    let default_id = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());

    let mut list = Vec::new();
    let Ok(devices) = host.output_devices() else {
        return list;
    };

    for dev in devices {
        let Ok(cfg) = dev.default_output_config() else {
            continue;
        };
        let id = dev.id().map(|i| i.to_string()).unwrap_or_default();
        let name = dev
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Unknown Output".to_string());
        let is_default = default_id.as_deref() == Some(id.as_str()) && !id.is_empty();
        list.push(OutputDeviceInfo {
            id,
            name,
            is_default,
            sample_rate: cfg.sample_rate(),
            channels: cfg.channels(),
        });
    }

    list.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    list
}

fn resolve_output_device(
    preferred_id: Option<&str>,
    preferred_name: Option<&str>,
) -> Result<(cpal::Device, OutputDeviceInfo, Option<String>)> {
    let host = cpal::default_host();
    let default_dev = host.default_output_device();
    let default_id = default_dev
        .as_ref()
        .and_then(|d| d.id().ok())
        .map(|i| i.to_string());

    let describe = |dev: &cpal::Device| -> Result<OutputDeviceInfo> {
        let cfg = dev
            .default_output_config()
            .context("Failed to query output device config")?;
        let id = dev.id().map(|i| i.to_string()).unwrap_or_default();
        let name = dev
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Default Output".to_string());
        let is_default = default_id.as_deref() == Some(id.as_str()) && !id.is_empty();
        Ok(OutputDeviceInfo {
            id,
            name,
            is_default,
            sample_rate: cfg.sample_rate(),
            channels: cfg.channels(),
        })
    };

    let want_specific = preferred_id.is_some() || preferred_name.is_some();
    if want_specific {
        if let Ok(devices) = host.output_devices() {
            let mut all_devs: Vec<(cpal::Device, String, String)> = Vec::new();
            for dev in devices {
                let id = dev.id().map(|i| i.to_string()).unwrap_or_default();
                let name = dev
                    .description()
                    .map(|d| d.name().to_string())
                    .unwrap_or_default();
                all_devs.push((dev, id, name));
            }

            if let Some(pid) = preferred_id {
                if let Some(pos) = all_devs.iter().position(|(_, id, _)| id == pid) {
                    let (dev, _, _) = all_devs.swap_remove(pos);
                    if let Ok(info) = describe(&dev) {
                        return Ok((dev, info, None));
                    }
                }
            }

            if let Some(pname) = preferred_name {
                if let Some(pos) = all_devs
                    .iter()
                    .position(|(_, _, name)| name.eq_ignore_ascii_case(pname))
                {
                    let (dev, _, _) = all_devs.swap_remove(pos);
                    if let Ok(info) = describe(&dev) {
                        return Ok((dev, info, None));
                    }
                }
                let needle = pname.to_ascii_lowercase();
                if let Some(pos) = all_devs
                    .iter()
                    .position(|(_, _, name)| name.to_ascii_lowercase().contains(&needle))
                {
                    let (dev, _, _) = all_devs.swap_remove(pos);
                    if let Ok(info) = describe(&dev) {
                        return Ok((dev, info, None));
                    }
                }
            }
        }
    }

    let dev = default_dev.ok_or_else(|| anyhow!("No default WASAPI audio output device found"))?;
    let info = describe(&dev)?;
    let fallback_notice = if want_specific {
        let missing = preferred_name
            .or(preferred_id)
            .unwrap_or("saved device");
        Some(format!(
            "Saved device '{}' is currently offline — using System Default",
            missing
        ))
    } else {
        None
    };
    Ok((dev, info, fallback_notice))
}

#[derive(Debug, Clone)]
pub struct HudState {
    pub elapsed_s: f64,
    pub paused: bool,
    pub speech_vol: f32,
    pub bed_vol: f32,
    pub bed_enabled: bool,
    pub bed_name: Option<String>,
    pub bed_error: Option<String>,
    pub device_id: String,
    pub device_name: String,
    pub device_sr: u32,
    pub device_channels: u16,
    pub device_notice: Option<String>,
    pub peak_l_dbfs: f32,
    pub peak_r_dbfs: f32,
    pub limiter_gr_db: f32,
    pub limiter_active: bool,
    pub seed: u64,
    // Current speech metadata & live progress
    pub current_title: String,
    pub current_operation: String,
    pub current_map: String,
    pub current_faction: String,
    pub current_language: String,
    pub current_front: Front,
    pub current_role: SpeechRole,
    pub clip_elapsed_s: f64,
    pub clip_duration_s: f64,
    pub in_pause_gap: bool,
    pub matching_pool_size: usize,
    pub used_fallback_pool: bool,
    pub history_version: u64,
    pub history: VecDeque<SubtitleLogLine>,
}

impl HudState {
    pub fn clone_without_history(&self) -> Self {
        Self {
            elapsed_s: self.elapsed_s,
            paused: self.paused,
            speech_vol: self.speech_vol,
            bed_vol: self.bed_vol,
            bed_enabled: self.bed_enabled,
            bed_name: self.bed_name.clone(),
            bed_error: self.bed_error.clone(),
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            device_sr: self.device_sr,
            device_channels: self.device_channels,
            device_notice: self.device_notice.clone(),
            peak_l_dbfs: self.peak_l_dbfs,
            peak_r_dbfs: self.peak_r_dbfs,
            limiter_gr_db: self.limiter_gr_db,
            limiter_active: self.limiter_active,
            seed: self.seed,
            current_title: self.current_title.clone(),
            current_operation: self.current_operation.clone(),
            current_map: self.current_map.clone(),
            current_faction: self.current_faction.clone(),
            current_language: self.current_language.clone(),
            current_front: self.current_front,
            current_role: self.current_role,
            clip_elapsed_s: self.clip_elapsed_s,
            clip_duration_s: self.clip_duration_s,
            in_pause_gap: self.in_pause_gap,
            matching_pool_size: self.matching_pool_size,
            used_fallback_pool: self.used_fallback_pool,
            history_version: self.history_version,
            history: VecDeque::new(),
        }
    }
}

pub enum ControlCommand {
    SkipSpeech,
    NextFront,
    SetNarratorBridges {
        enabled: bool,
        speeches_per_front: u8,
    },
    SetFilter(DirectorFilter),
    SetGapRange {
        min_s: f32,
        max_s: f32,
    },
    SwapBed(Option<PathBuf>),
    SwitchOutputSink {
        prod: ringbuf::HeapProd<f32>,
        device_id: String,
        device_name: String,
        device_sr: u32,
        device_channels: u16,
        device_notice: Option<String>,
    },
    SetLogLimit {
        auto_clear: bool,
        max_lines: usize,
    },
    ClearHistory,
}

pub struct LiveControls {
    pub paused: AtomicBool,
    pub quit: AtomicBool,
    pub bed_enabled: AtomicBool,
    speech_vol_bits: AtomicU32,
    bed_vol_bits: AtomicU32,
    pub cmds: Mutex<VecDeque<ControlCommand>>,
}

impl LiveControls {
    pub fn new(speech_vol: f32, bed_vol: f32, bed_enabled: bool) -> Self {
        Self {
            paused: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            bed_enabled: AtomicBool::new(bed_enabled),
            speech_vol_bits: AtomicU32::new(speech_vol.to_bits()),
            bed_vol_bits: AtomicU32::new(bed_vol.to_bits()),
            cmds: Mutex::new(VecDeque::new()),
        }
    }

    pub fn speech_vol(&self) -> f32 {
        f32::from_bits(self.speech_vol_bits.load(Ordering::Relaxed))
    }

    pub fn bed_vol(&self) -> f32 {
        f32::from_bits(self.bed_vol_bits.load(Ordering::Relaxed))
    }

    pub fn set_speech_vol(&self, val: f32) {
        self.speech_vol_bits
            .store(val.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
    }

    pub fn set_bed_vol(&self, val: f32) {
        self.bed_vol_bits
            .store(val.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_bed_enabled(&self, enabled: bool) {
        self.bed_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_bed_enabled(&self) -> bool {
        self.bed_enabled.load(Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn send(&self, cmd: ControlCommand) {
        if let Ok(mut q) = self.cmds.lock() {
            q.push_back(cmd);
        }
    }
}

pub struct LiveAudioConfig {
    pub director_cfg: DirectorConfig,
    pub output_device_id: Option<String>,
    pub output_device_name: Option<String>,
    pub bed_path: Option<PathBuf>,
    pub bed_enabled: bool,
    pub speech_vol: f32,
    pub bed_vol: f32,
    pub log_auto_clear: bool,
    pub log_max_lines: usize,
}

pub struct LiveSession {
    stream: Stream,
    producer_handle: Option<JoinHandle<()>>,
    pub controls: Arc<LiveControls>,
    pub hud_state: Arc<Mutex<HudState>>,
}

fn open_device_stream(
    device: &cpal::Device,
    controls: Arc<LiveControls>,
) -> Result<(Stream, ringbuf::HeapProd<f32>, u32, u16)> {
    let supported = device
        .default_output_config()
        .context("Failed to query WASAPI output config")?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let device_sr = stream_config.sample_rate;
    let device_channels = stream_config.channels;

    let rb_cap = ((device_sr as usize) * 2).max(16_384);
    let rb = HeapRb::<f32>::new(rb_cap);
    let (prod, cons) = rb.split();

    let stream = match sample_format {
        SampleFormat::F32 => build_output_stream::<f32>(device, stream_config, cons, controls)?,
        SampleFormat::I16 => build_output_stream::<i16>(device, stream_config, cons, controls)?,
        SampleFormat::I24 => build_output_stream::<I24>(device, stream_config, cons, controls)?,
        SampleFormat::I32 => build_output_stream::<i32>(device, stream_config, cons, controls)?,
        SampleFormat::U16 => build_output_stream::<u16>(device, stream_config, cons, controls)?,
        SampleFormat::F64 => build_output_stream::<f64>(device, stream_config, cons, controls)?,
        other => {
            return Err(anyhow!("Unsupported WASAPI sample format: {:?}", other));
        }
    };

    Ok((stream, prod, device_sr, device_channels))
}

fn push_log_line(h: &mut HudState, line: SubtitleLogLine, auto_clear: bool, max_lines: usize) {
    h.history.push_back(line);
    let cap = if auto_clear { max_lines } else { 5000 };
    while h.history.len() > cap {
        h.history.pop_front();
    }
    h.history_version = h.history_version.wrapping_add(1);
}

impl LiveSession {
    pub fn start(manifest: Manifest, cfg: LiveAudioConfig) -> Result<Self> {
        let (device, dev_info, device_notice) = resolve_output_device(
            cfg.output_device_id.as_deref(),
            cfg.output_device_name.as_deref(),
        )?;

        let mut bed_error = None;
        let (bed_streamer, bed_name) = match &cfg.bed_path {
            Some(p) => match BedStreamer::open(p) {
                Ok(b) => (
                    Some(b),
                    p.file_name().map(|n| n.to_string_lossy().to_string()),
                ),
                Err(e) => {
                    bed_error = Some(format!("Bed load failed: {}", e));
                    (None, None)
                }
            },
            None => (None, None),
        };

        let controls = Arc::new(LiveControls::new(
            cfg.speech_vol,
            cfg.bed_vol,
            cfg.bed_enabled,
        ));
        let (stream, mut prod, mut device_sr, device_channels) =
            open_device_stream(&device, Arc::clone(&controls))?;

        let hud_state = Arc::new(Mutex::new(HudState {
            elapsed_s: 0.0,
            paused: false,
            speech_vol: cfg.speech_vol,
            bed_vol: cfg.bed_vol,
            bed_enabled: cfg.bed_enabled,
            bed_name,
            bed_error,
            device_id: dev_info.id,
            device_name: dev_info.name,
            device_sr,
            device_channels,
            device_notice,
            peak_l_dbfs: -60.0,
            peak_r_dbfs: -60.0,
            limiter_gr_db: 0.0,
            limiter_active: false,
            seed: cfg.director_cfg.seed,
            current_title: "Initializing...".to_string(),
            current_operation: String::new(),
            current_map: String::new(),
            current_faction: String::new(),
            current_language: String::new(),
            current_front: Front::Other,
            current_role: SpeechRole::Briefing,
            clip_elapsed_s: 0.0,
            clip_duration_s: 0.0,
            in_pause_gap: false,
            matching_pool_size: manifest.speeches.len(),
            used_fallback_pool: false,
            history_version: 0,
            history: VecDeque::with_capacity(cfg.log_max_lines.clamp(10, 2000)),
        }));

        let prod_controls = Arc::clone(&controls);
        let prod_hud = Arc::clone(&hud_state);
        let mut log_auto_clear = cfg.log_auto_clear;
        let mut log_max_lines = cfg.log_max_lines.clamp(10, 2000);
        let dir_cfg = cfg.director_cfg.clone();

        let producer_handle = thread::Builder::new()
            .name("war-voices-dsp-producer".to_string())
            .spawn(move || {
                let mut director = SpeechDirector::new(manifest, dir_cfg);
                let mut mix = MixEngine::new(
                    bed_streamer,
                    prod_controls.speech_vol(),
                    prod_controls.bed_vol(),
                    prod_controls.is_bed_enabled(),
                );
                let mut resampler = StereoResampler::new(INTERNAL_SR, device_sr);
                let mut block = Vec::with_capacity(2048);
                let mut elapsed_s: f64 = 0.0;
                let mut ui_frames_acc: u64 = 0;

                // Timed subtitle cue queue for the currently playing speech
                let mut active_faction = String::new();
                let mut active_is_narration = false;
                let mut active_cues: Vec<SubtitleCue> = Vec::new();
                let mut next_cue_idx: usize = 0;

                while !prod_controls.quit.load(Ordering::Relaxed) {
                    if let Ok(mut q) = prod_controls.cmds.lock() {
                        while let Some(cmd) = q.pop_front() {
                            match cmd {
                                ControlCommand::SkipSpeech => mix.skip_current_speech(),
                                ControlCommand::NextFront => {
                                    director.trigger_next_front();
                                    mix.skip_current_speech();
                                }
                                ControlCommand::SetNarratorBridges {
                                    enabled,
                                    speeches_per_front,
                                } => {
                                    director.set_narrator_bridges(enabled, speeches_per_front);
                                }
                                ControlCommand::SetFilter(filter) => {
                                    director.set_filter(filter);
                                    let count = director.matching_count();
                                    if let Ok(mut h) = prod_hud.lock() {
                                        h.matching_pool_size = count;
                                    }
                                }
                                ControlCommand::SetGapRange { min_s, max_s } => {
                                    director.set_gap_range(min_s, max_s);
                                }
                                ControlCommand::SwapBed(opt_path) => match opt_path {
                                    Some(p) => match BedStreamer::open(&p) {
                                        Ok(b) => {
                                            mix.swap_bed(Some(b));
                                            if let Ok(mut h) = prod_hud.lock() {
                                                h.bed_name = p
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().to_string());
                                                h.bed_error = None;
                                            }
                                        }
                                        Err(e) => {
                                            if let Ok(mut h) = prod_hud.lock() {
                                                h.bed_error = Some(format!("{}", e));
                                            }
                                        }
                                    },
                                    None => {
                                        mix.swap_bed(None);
                                        if let Ok(mut h) = prod_hud.lock() {
                                            h.bed_name = None;
                                            h.bed_error = None;
                                        }
                                    }
                                },
                                ControlCommand::SwitchOutputSink {
                                    prod: new_prod,
                                    device_id: new_id,
                                    device_name: new_name,
                                    device_sr: new_sr,
                                    device_channels: new_ch,
                                    device_notice: new_notice,
                                } => {
                                    prod = new_prod;
                                    device_sr = new_sr;
                                    resampler = StereoResampler::new(INTERNAL_SR, device_sr);
                                    ui_frames_acc = 0;
                                    if let Ok(mut h) = prod_hud.lock() {
                                        h.device_id = new_id;
                                        h.device_name = new_name;
                                        h.device_sr = new_sr;
                                        h.device_channels = new_ch;
                                        h.device_notice = new_notice;
                                    }
                                }
                                ControlCommand::SetLogLimit {
                                    auto_clear,
                                    max_lines,
                                } => {
                                    log_auto_clear = auto_clear;
                                    log_max_lines = max_lines.clamp(10, 2000);
                                    if log_auto_clear {
                                        if let Ok(mut h) = prod_hud.lock() {
                                            let mut trimmed = false;
                                            while h.history.len() > log_max_lines {
                                                h.history.pop_front();
                                                trimmed = true;
                                            }
                                            if trimmed {
                                                h.history_version =
                                                    h.history_version.wrapping_add(1);
                                            }
                                        }
                                    }
                                }
                                ControlCommand::ClearHistory => {
                                    if let Ok(mut h) = prod_hud.lock() {
                                        h.history.clear();
                                        h.history_version = h.history_version.wrapping_add(1);
                                    }
                                }
                            }
                        }
                    }

                    mix.speech_vol = prod_controls.speech_vol();
                    mix.bed_vol = prod_controls.bed_vol();
                    mix.bed_enabled = prod_controls.is_bed_enabled();

                    if prod_controls.paused.load(Ordering::Relaxed) {
                        if let Ok(mut h) = prod_hud.lock() {
                            h.paused = true;
                            h.speech_vol = mix.speech_vol;
                            h.bed_vol = mix.bed_vol;
                            h.bed_enabled = mix.bed_enabled;
                            h.peak_l_dbfs = -60.0;
                            h.peak_r_dbfs = -60.0;
                            h.limiter_active = false;
                            h.limiter_gr_db = 0.0;
                        }
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }

                    let free_samples = prod.vacant_len();
                    let block_frames = 512usize;
                    if free_samples < block_frames * 2 {
                        thread::sleep(Duration::from_millis(4));
                        continue;
                    }

                    if mix.is_speech_finished() {
                        let ev = director.next_speech();
                        let sp = ev.speech;
                        let full_path = director.manifest().clip_full_path(&sp.clip_path);
                        let stereo = decode_flac_stereo(&full_path)
                            .unwrap_or_else(|_| vec![(0.0, 0.0); 24_000]);
                        let dur_s = stereo.len() as f64 / (INTERNAL_SR as f64);
                        mix.load_speech_buffer(stereo, ev.post_gap_ms);

                        active_faction = sp.faction.clone();
                        active_is_narration = sp.is_narration();
                        active_cues = sp.cues.clone();
                        next_cue_idx = 0;

                        if let Ok(mut h) = prod_hud.lock() {
                            h.current_title = sp.title.clone();
                            h.current_operation = sp.operation.clone();
                            h.current_map = sp.map.clone();
                            h.current_faction = sp.faction.clone();
                            h.current_language = sp.language.clone();
                            h.current_front = sp.front;
                            h.current_role = sp.role;
                            h.clip_elapsed_s = 0.0;
                            h.clip_duration_s = dur_s;
                            h.in_pause_gap = false;
                            h.matching_pool_size = ev.matching_pool_size;
                            h.used_fallback_pool = ev.used_fallback_pool;

                            let header_faction = if sp.is_narration() {
                                "NARRATOR".to_string()
                            } else if sp.is_victory() {
                                format!("VICTORY — {}", sp.faction.to_uppercase())
                            } else {
                                sp.faction.clone()
                            };
                            push_log_line(
                                &mut h,
                                SubtitleLogLine {
                                    timestamp_s: elapsed_s,
                                    faction: header_faction,
                                    original_text: None,
                                    text: format!(
                                        "— {} | {} ({}, {}) —",
                                        sp.operation,
                                        sp.map,
                                        sp.language,
                                        sp.role.display_name()
                                    ),
                                    is_header: true,
                                    is_narration: sp.is_narration(),
                                },
                                log_auto_clear,
                                log_max_lines,
                            );
                        }
                    }

                    // Emit any timed subtitle cues that have become due
                    let clip_elapsed_s = (mix.speech_pos_frames() as f64) / (INTERNAL_SR as f64);
                    while next_cue_idx < active_cues.len()
                        && active_cues[next_cue_idx].start_s <= clip_elapsed_s
                    {
                        let cue = &active_cues[next_cue_idx];
                        next_cue_idx += 1;
                        if cue.text.trim().is_empty() && cue.original_text.as_deref().unwrap_or("").trim().is_empty() {
                            continue;
                        }
                        if let Ok(mut h) = prod_hud.lock() {
                            push_log_line(
                                &mut h,
                                SubtitleLogLine {
                                    timestamp_s: elapsed_s,
                                    faction: active_faction.clone(),
                                    original_text: cue.original_text.clone(),
                                    text: cue.text.clone(),
                                    is_header: false,
                                    is_narration: active_is_narration,
                                },
                                log_auto_clear,
                                log_max_lines,
                            );
                        }
                    }

                    resampler.render_into(&mut block, block_frames, || mix.next_frame_48k());
                    let pushed = prod.push_slice(&block);
                    let pushed_frames = (pushed / 2) as u64;
                    elapsed_s += (pushed_frames as f64) / (device_sr.max(1) as f64);
                    ui_frames_acc += pushed_frames;

                    if ui_frames_acc >= (device_sr as u64 / 30) {
                        ui_frames_acc = 0;
                        let tel = mix.limiter.take_telemetry();
                        let clip_pos = (mix.speech_pos_frames() as f64) / (INTERNAL_SR as f64);
                        let clip_dur = (mix.speech_len_frames() as f64) / (INTERNAL_SR as f64);
                        let in_gap = mix.in_pause_gap();
                        if let Ok(mut h) = prod_hud.lock() {
                            h.paused = false;
                            h.elapsed_s = elapsed_s;
                            h.speech_vol = mix.speech_vol;
                            h.bed_vol = mix.bed_vol;
                            h.bed_enabled = mix.bed_enabled;
                            h.peak_l_dbfs = tel.peak_l_dbfs;
                            h.peak_r_dbfs = tel.peak_r_dbfs;
                            h.limiter_gr_db = tel.gr_db;
                            h.limiter_active = tel.limiting;
                            h.clip_elapsed_s = clip_pos;
                            h.clip_duration_s = clip_dur;
                            h.in_pause_gap = in_gap;
                        }
                    }
                }
            })
            .context("Failed to spawn audio producer thread")?;

        thread::sleep(Duration::from_millis(80));
        stream.play().context("Failed to start WASAPI output stream")?;

        Ok(Self {
            stream,
            producer_handle: Some(producer_handle),
            controls,
            hud_state,
        })
    }

    pub fn switch_output_device(
        &mut self,
        preferred_id: Option<&str>,
        preferred_name: Option<&str>,
    ) -> Result<OutputDeviceInfo> {
        let (device, info, device_notice) = resolve_output_device(preferred_id, preferred_name)?;
        let (new_stream, new_prod, new_sr, new_ch) =
            open_device_stream(&device, Arc::clone(&self.controls))?;

        new_stream
            .play()
            .context("Failed to start playback on newly selected WASAPI device")?;

        self.controls.send(ControlCommand::SwitchOutputSink {
            prod: new_prod,
            device_id: info.id.clone(),
            device_name: info.name.clone(),
            device_sr: new_sr,
            device_channels: new_ch,
            device_notice,
        });

        self.stream = new_stream;
        Ok(info)
    }

    pub fn shutdown(&mut self) {
        self.controls.quit.store(true, Ordering::Relaxed);
        if let Some(handle) = self.producer_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut cons: ringbuf::HeapCons<f32>,
    controls: Arc<LiveControls>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let ramp_step = 1.0_f32 / ((config.sample_rate.max(8_000) as f32) * 0.010);
    let mut pause_gain = 1.0_f32;
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &OutputCallbackInfo| {
                let paused = controls.paused.load(Ordering::Relaxed)
                    || controls.quit.load(Ordering::Relaxed);

                if paused && pause_gain <= 1e-6 {
                    let zero = T::from_sample(0.0_f32);
                    for s in data.iter_mut() {
                        *s = zero;
                    }
                    return;
                }

                for frame in data.chunks_mut(channels) {
                    if paused {
                        pause_gain = (pause_gain - ramp_step).max(0.0);
                    } else if pause_gain < 1.0 {
                        pause_gain = (pause_gain + ramp_step).min(1.0);
                    }

                    let (raw_l, raw_r) = if pause_gain > 1e-6 && cons.occupied_len() >= 2 {
                        (
                            cons.try_pop().unwrap_or(0.0_f32),
                            cons.try_pop().unwrap_or(0.0_f32),
                        )
                    } else {
                        (0.0_f32, 0.0_f32)
                    };
                    let l = raw_l * pause_gain;
                    let r = raw_r * pause_gain;
                    match channels {
                        0 => {}
                        1 => {
                            frame[0] = T::from_sample((l + r) * 0.5);
                        }
                        2 => {
                            frame[0] = T::from_sample(l);
                            frame[1] = T::from_sample(r);
                        }
                        _ => {
                            frame[0] = T::from_sample(l);
                            frame[1] = T::from_sample(r);
                            let zero = T::from_sample(0.0_f32);
                            for extra in &mut frame[2..] {
                                *extra = zero;
                            }
                        }
                    }
                }
            },
            |_err| {},
            None,
        )
        .context("Failed to build CPAL WASAPI output stream")?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_device_enumeration_and_offline_fallback_work() {
        let devs = enumerate_output_devices();
        println!("Enumerated {} Windows audio output devices", devs.len());
        if !devs.is_empty() {
            let (_dev, info, notice) = resolve_output_device(
                Some("wasapi:{nonexistent-offline-id}"),
                Some("Offline Headset"),
            )
            .expect("Offline saved device should fall back cleanly to system default");
            assert!(!info.name.is_empty());
            assert!(notice.as_deref().unwrap_or("").contains("Offline Headset"));
        }
    }
}
