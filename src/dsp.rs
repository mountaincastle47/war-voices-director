use anyhow::{Context, Result, anyhow};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::fs::File;
use std::path::{Path, PathBuf};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia_opus::OpusDecoder;

pub const INTERNAL_SR: u32 = 48_000;
/// -1.5 dBFS master brickwall ceiling (linear).
pub const LIMITER_CEILING: f32 = 0.841_395_14;
/// 30 ms smooth gain ramp duration for click-free Ambience Bed toggling (1440 frames @ 48 kHz).
pub const BED_RAMP_FRAMES: usize = 1440;
/// 15 ms smooth gain ramp duration for click-free Speech Volume changes (720 frames @ 48 kHz).
pub const SPEECH_RAMP_FRAMES: usize = 720;

#[inline]
pub fn db_to_lin(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[inline]
pub fn lin_to_db(lin: f32) -> f32 {
    20.0 * (lin.max(1e-12)).log10()
}

/// Decode a mono or stereo 16/24-bit FLAC clip using `claxon` into normalized stereo f32 frames.
pub fn decode_flac_stereo(path: &Path) -> Result<Vec<(f32, f32)>> {
    let mut reader = claxon::FlacReader::open(path)
        .with_context(|| format!("Failed to open FLAC speech {}", path.display()))?;
    let info = reader.streaminfo();
    let channels = (info.channels as usize).max(1);
    let bps = info.bits_per_sample.clamp(1, 32);
    let scale = 1.0_f32 / ((1_u64 << (bps - 1)) as f32);

    let est_frames = info.samples.unwrap_or(0) as usize;
    let mut out = Vec::with_capacity(est_frames);

    if channels == 1 {
        for s in reader.samples() {
            let v = s.with_context(|| format!("FLAC decode error in {}", path.display()))?;
            let f = (v as f32) * scale;
            let clean = if f.is_finite() { f } else { 0.0 };
            out.push((clean, clean));
        }
    } else if channels == 2 {
        let mut iter = reader.samples();
        while let Some(sl) = iter.next() {
            let vl = sl.with_context(|| format!("FLAC decode error in {}", path.display()))?;
            let vr = match iter.next() {
                Some(sr) => sr.with_context(|| format!("FLAC decode error in {}", path.display()))?,
                None => vl,
            };
            let fl = (vl as f32) * scale;
            let fr = (vr as f32) * scale;
            out.push((
                if fl.is_finite() { fl } else { 0.0 },
                if fr.is_finite() { fr } else { 0.0 },
            ));
        }
    } else {
        let mut iter = reader.samples();
        loop {
            let mut l = 0.0_f32;
            let mut r = 0.0_f32;
            let mut got = 0usize;
            for c in 0..channels {
                if let Some(s) = iter.next() {
                    let v = s.with_context(|| format!("FLAC decode error in {}", path.display()))?;
                    let f = (v as f32) * scale;
                    let clean = if f.is_finite() { f } else { 0.0 };
                    if c == 0 {
                        l = clean;
                    } else if c == 1 {
                        r = clean;
                    }
                    got += 1;
                } else {
                    break;
                }
            }
            if got == 0 {
                break;
            }
            out.push((l, r));
        }
    }
    Ok(out)
}

/// Direct Form II Transposed 2nd-order biquad filter (used by bed speech-band loudness analyzer).
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub fn highpass(sr: f32, freq_hz: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (freq_hz.clamp(20.0, sr * 0.45) / sr);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn lowpass(sr: f32, freq_hz: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (freq_hz.clamp(50.0, sr * 0.45) / sr);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if !self.z1.is_finite() || self.z1.abs() < 1e-24 {
            self.z1 = 0.0;
        }
        if !self.z2.is_finite() || self.z2.abs() < 1e-24 {
            self.z2 = 0.0;
        }
        if y.is_finite() { y } else { 0.0 }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LimiterTelemetry {
    pub peak_l_dbfs: f32,
    pub peak_r_dbfs: f32,
    pub gr_db: f32,
    pub limiting: bool,
}

/// Hearing-safe master lookahead brickwall peak limiter at -1.5 dBFS.
pub struct MasterLimiter {
    ceiling: f32,
    delay_l: Vec<f32>,
    delay_r: Vec<f32>,
    peak_ring: Vec<f32>,
    cursor: usize,
    gain: f32,
    release_coeff: f32,
    peak_l_lin: f32,
    peak_r_lin: f32,
    min_gain: f32,
}

impl MasterLimiter {
    pub fn new(sr: u32, ceiling_lin: f32) -> Self {
        let lookahead = ((sr as usize) * 5) / 1000;
        let len = lookahead.max(32);
        let release_s = 0.080_f32;
        let release_coeff = (-1.0 / (release_s * sr as f32)).exp();
        Self {
            ceiling: ceiling_lin,
            delay_l: vec![0.0; len],
            delay_r: vec![0.0; len],
            peak_ring: vec![0.0; len],
            cursor: 0,
            gain: 1.0,
            release_coeff,
            peak_l_lin: 0.0,
            peak_r_lin: 0.0,
            min_gain: 1.0,
        }
    }

    #[inline]
    pub fn process_frame(&mut self, in_l: f32, in_r: f32) -> (f32, f32) {
        let l = if in_l.is_finite() { in_l } else { 0.0 };
        let r = if in_r.is_finite() { in_r } else { 0.0 };

        let out_l = self.delay_l[self.cursor];
        let out_r = self.delay_r[self.cursor];

        self.delay_l[self.cursor] = l;
        self.delay_r[self.cursor] = r;
        self.peak_ring[self.cursor] = l.abs().max(r.abs());
        self.cursor = (self.cursor + 1) % self.delay_l.len();

        let mut window_peak = 0.0_f32;
        for &p in &self.peak_ring {
            if p > window_peak {
                window_peak = p;
            }
        }

        let target_gain = if window_peak > self.ceiling {
            self.ceiling / window_peak
        } else {
            1.0
        };

        if target_gain < self.gain {
            let attack = 1.0 - (-6.0 / (self.delay_l.len() as f32)).exp();
            self.gain += (target_gain - self.gain) * attack;
            let out_mag = out_l.abs().max(out_r.abs());
            if self.gain * out_mag > self.ceiling {
                self.gain = self.ceiling / out_mag.max(1e-9);
            }
        } else {
            self.gain = self.release_coeff * self.gain + (1.0 - self.release_coeff) * target_gain;
        }

        let mut yl = out_l * self.gain;
        let mut yr = out_r * self.gain;

        let hard_cap = self.ceiling * 1.005;
        yl = yl.clamp(-hard_cap, hard_cap);
        yr = yr.clamp(-hard_cap, hard_cap);
        if !yl.is_finite() {
            yl = 0.0;
        }
        if !yr.is_finite() {
            yr = 0.0;
        }

        self.peak_l_lin = self.peak_l_lin.max(yl.abs());
        self.peak_r_lin = self.peak_r_lin.max(yr.abs());
        self.min_gain = self.min_gain.min(self.gain);
        (yl, yr)
    }

    pub fn take_telemetry(&mut self) -> LimiterTelemetry {
        let peak_l_dbfs = lin_to_db(self.peak_l_lin).max(-60.0);
        let peak_r_dbfs = lin_to_db(self.peak_r_lin).max(-60.0);
        let gr_db = (-lin_to_db(self.min_gain)).max(0.0);
        let limiting = gr_db > 0.1;
        self.peak_l_lin = 0.0;
        self.peak_r_lin = 0.0;
        self.min_gain = 1.0;
        LimiterTelemetry {
            peak_l_dbfs,
            peak_r_dbfs,
            gr_db,
            limiting,
        }
    }
}

fn build_codec_registry() -> CodecRegistry {
    let mut codecs = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut codecs);
    codecs.register_audio_decoder::<OpusDecoder>();
    codecs
}

/// Pure-Rust streaming seamless ambience bed decoder supporting `.opus`, `.ogg`, `.flac`, `.wav`, and `.mp3`.
pub struct BedStreamer {
    path: PathBuf,
    codecs: CodecRegistry,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    src_sr: u32,
    src_channels: usize,
    fifo: VecDeque<(f32, f32)>,
    resample_phase: f64,
    prev_frame: (f32, f32),
    curr_frame: (f32, f32),
    resample_primed: bool,
    wrap_count: u64,
}

impl BedStreamer {
    pub fn open(path: &Path) -> Result<Self> {
        let codecs = build_codec_registry();
        let (format, decoder, track_id, src_sr, src_channels) = Self::open_inner(path, &codecs)?;
        Ok(Self {
            path: path.to_path_buf(),
            codecs,
            format,
            decoder,
            track_id,
            src_sr,
            src_channels,
            fifo: VecDeque::with_capacity(16_384),
            resample_phase: 0.0,
            prev_frame: (0.0, 0.0),
            curr_frame: (0.0, 0.0),
            resample_primed: false,
            wrap_count: 0,
        })
    }

    fn open_inner(
        path: &Path,
        codecs: &CodecRegistry,
    ) -> Result<(
        Box<dyn FormatReader>,
        Box<dyn AudioDecoder>,
        u32,
        u32,
        usize,
    )> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open ambience bed {}", path.display()))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .with_context(|| format!("Unsupported ambience bed format: {}", path.display()))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| anyhow!("No audio track found in {}", path.display()))?;
        let track_id = track.id;
        let codec_params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| anyhow!("Track has no audio codec params in {}", path.display()))?
            .clone();

        let src_sr = codec_params.sample_rate.unwrap_or(INTERNAL_SR);
        let src_channels = codec_params
            .channels
            .as_ref()
            .map(|c| c.count())
            .unwrap_or(2)
            .max(1);

        let decoder = codecs
            .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
            .with_context(|| format!("Failed to create decoder for {}", path.display()))?;

        Ok((format, decoder, track_id, src_sr, src_channels))
    }

    #[allow(dead_code)]
    pub fn wrap_count(&self) -> u64 {
        self.wrap_count
    }

    #[allow(dead_code)]
    pub fn source_info(&self) -> (u32, usize) {
        (self.src_sr, self.src_channels)
    }

    fn rewind_seamless(&mut self) -> Result<()> {
        let (format, decoder, track_id, src_sr, src_channels) =
            Self::open_inner(&self.path, &self.codecs)?;
        self.format = format;
        self.decoder = decoder;
        self.track_id = track_id;
        self.src_sr = src_sr;
        self.src_channels = src_channels;
        self.wrap_count += 1;
        Ok(())
    }

    fn decode_next_packet_into_fifo(&mut self) -> bool {
        let mut reopened_this_call = false;
        let mut consecutive_skips = 0usize;
        loop {
            if consecutive_skips >= 64 {
                return false;
            }
            match self.format.next_packet() {
                Ok(Some(packet)) => {
                    if packet.track_id != self.track_id {
                        consecutive_skips += 1;
                        continue;
                    }
                    match self.decoder.decode(&packet) {
                        Ok(audio_buf) => {
                            let frames = audio_buf.frames();
                            if frames == 0 {
                                consecutive_skips += 1;
                                continue;
                            }
                            let ch = audio_buf.num_planes().max(1);
                            let mut interleaved: Vec<f32> = Vec::with_capacity(frames * ch);
                            audio_buf.copy_to_vec_interleaved(&mut interleaved);
                            if ch == 1 {
                                for s in interleaved {
                                    let v = if s.is_finite() { s } else { 0.0 };
                                    self.fifo.push_back((v, v));
                                }
                            } else {
                                for chunk in interleaved.chunks_exact(ch) {
                                    let l = if chunk[0].is_finite() { chunk[0] } else { 0.0 };
                                    let r = if chunk[1].is_finite() { chunk[1] } else { 0.0 };
                                    self.fifo.push_back((l, r));
                                }
                            }
                            return true;
                        }
                        Err(SymphError::DecodeError(_)) => {
                            consecutive_skips += 1;
                            continue;
                        }
                        Err(_) => {
                            if reopened_this_call || self.rewind_seamless().is_err() {
                                return false;
                            }
                            reopened_this_call = true;
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    if reopened_this_call || self.rewind_seamless().is_err() {
                        return false;
                    }
                    reopened_this_call = true;
                }
            }
        }
    }

    fn next_src_frame(&mut self) -> (f32, f32) {
        while self.fifo.is_empty() {
            if !self.decode_next_packet_into_fifo() {
                return (0.0, 0.0);
            }
        }
        self.fifo.pop_front().unwrap_or((0.0, 0.0))
    }

    pub fn next_frame_48k(&mut self) -> (f32, f32) {
        if self.src_sr == INTERNAL_SR {
            return self.next_src_frame();
        }

        if !self.resample_primed {
            self.prev_frame = self.next_src_frame();
            self.curr_frame = self.next_src_frame();
            self.resample_primed = true;
        }

        let step = (self.src_sr as f64) / (INTERNAL_SR as f64);
        while self.resample_phase >= 1.0 {
            self.resample_phase -= 1.0;
            self.prev_frame = self.curr_frame;
            self.curr_frame = self.next_src_frame();
        }

        let frac = self.resample_phase as f32;
        let l = self.prev_frame.0 + (self.curr_frame.0 - self.prev_frame.0) * frac;
        let r = self.prev_frame.1 + (self.curr_frame.1 - self.prev_frame.1) * frac;
        self.resample_phase += step;
        (l, r)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BedAnalysis {
    pub rms_dbfs: f32,
    pub speech_band_dbfs: f32,
    pub peak_dbfs: f32,
    pub analyzed_s: f32,
    pub optimal_bed_vol: f32,
}

pub fn analyze_bed_loudness(path: &Path) -> Result<BedAnalysis> {
    let mut streamer = BedStreamer::open(path)?;
    let max_frames: usize = (INTERNAL_SR as usize) * 45;
    let sr = INTERNAL_SR as f32;
    let mut hp = Biquad::highpass(sr, 300.0, 0.707);
    let mut lp = Biquad::lowpass(sr, 3400.0, 0.707);

    let block_len = 2400usize;
    let mut active_sq_sum = 0.0_f64;
    let mut speech_sq_sum = 0.0_f64;
    let mut active_frames = 0usize;
    let mut total_frames = 0usize;
    let mut peak_lin = 0.0_f32;
    let silence_gate_lin = db_to_lin(-55.0);

    while total_frames < max_frames {
        let mut blk_sq = 0.0_f64;
        let mut blk_speech_sq = 0.0_f64;
        let mut blk_n = 0usize;

        for _ in 0..block_len {
            if total_frames >= max_frames || streamer.wrap_count() >= 1 {
                break;
            }
            let (l, r) = streamer.next_frame_48k();
            let mono = 0.5 * (l + r);
            let sb = lp.process(hp.process(mono));
            peak_lin = peak_lin.max(l.abs()).max(r.abs());
            blk_sq += 0.5 * ((l as f64) * (l as f64) + (r as f64) * (r as f64));
            blk_speech_sq += (sb as f64) * (sb as f64);
            blk_n += 1;
            total_frames += 1;
        }

        if blk_n == 0 {
            break;
        }
        let blk_rms = (blk_sq / (blk_n as f64)).sqrt() as f32;
        if blk_rms >= silence_gate_lin {
            active_sq_sum += blk_sq;
            speech_sq_sum += blk_speech_sq;
            active_frames += blk_n;
        }
        if streamer.wrap_count() >= 1 {
            break;
        }
    }

    let denom = active_frames.max(1) as f64;
    let rms_lin = (active_sq_sum / denom).sqrt() as f32;
    let speech_lin = (speech_sq_sum / denom).sqrt() as f32;
    let rms_dbfs = lin_to_db(rms_lin).max(-60.0);
    let speech_band_dbfs = lin_to_db(speech_lin).max(-60.0);
    let peak_dbfs = lin_to_db(peak_lin).max(-60.0);

    let speech_mask_penalty = if speech_band_dbfs > rms_dbfs - 2.5 {
        1.5_f32
    } else {
        0.0_f32
    };
    let target_bed_dbfs = -29.5 - speech_mask_penalty;
    let effective_bed_db = rms_dbfs * 0.70 + speech_band_dbfs * 0.30;
    let optimal_bed_vol = db_to_lin(target_bed_dbfs - effective_bed_db).clamp(0.05, 1.0);

    Ok(BedAnalysis {
        rms_dbfs,
        speech_band_dbfs,
        peak_dbfs,
        analyzed_s: (total_frames as f32) / (INTERNAL_SR as f32),
        optimal_bed_vol,
    })
}

/// 4-point Catmull-Rom cubic Hermite resampler from internal 48 kHz stereo to arbitrary WASAPI sample rates.
pub struct StereoResampler {
    in_sr: u32,
    out_sr: u32,
    step: f64,
    phase: f64,
    win: [(f32, f32); 4],
    primed: bool,
}

impl StereoResampler {
    pub fn new(in_sr: u32, out_sr: u32) -> Self {
        Self {
            in_sr,
            out_sr,
            step: (in_sr as f64) / (out_sr.max(1) as f64),
            phase: 0.0,
            win: [(0.0, 0.0); 4],
            primed: false,
        }
    }

    #[inline]
    fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
        let t2 = t * t;
        let t3 = t2 * t;
        0.5 * ((2.0 * y1)
            + (-y0 + y2) * t
            + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
            + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
    }

    pub fn render_into<F>(&mut self, out_stereo: &mut Vec<f32>, out_frames: usize, mut next_in: F)
    where
        F: FnMut() -> (f32, f32),
    {
        out_stereo.clear();
        out_stereo.reserve(out_frames * 2);

        if self.in_sr == self.out_sr {
            for _ in 0..out_frames {
                let (l, r) = next_in();
                out_stereo.push(l);
                out_stereo.push(r);
            }
            return;
        }

        if !self.primed {
            self.win[0] = next_in();
            self.win[1] = self.win[0];
            self.win[2] = next_in();
            self.win[3] = next_in();
            self.primed = true;
        }

        for _ in 0..out_frames {
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.win[0] = self.win[1];
                self.win[1] = self.win[2];
                self.win[2] = self.win[3];
                self.win[3] = next_in();
            }
            let t = self.phase as f32;
            let l = Self::catmull_rom(
                self.win[0].0,
                self.win[1].0,
                self.win[2].0,
                self.win[3].0,
                t,
            );
            let r = Self::catmull_rom(
                self.win[0].1,
                self.win[1].1,
                self.win[2].1,
                self.win[3].1,
                t,
            );
            out_stereo.push(if l.is_finite() { l } else { 0.0 });
            out_stereo.push(if r.is_finite() { r } else { 0.0 });
            self.phase += self.step;
        }
    }
}

/// Core stateful 48 kHz clean stereo speech + ambience bed + brickwall limiter mixer.
/// NO radio bandpass, NO RF hiss, NO PTT clicks — preserves full cinematic voice quality.
pub struct MixEngine {
    pub bed: Option<BedStreamer>,
    pub limiter: MasterLimiter,
    pub speech_vol: f32,
    speech_gain_current: f32,
    pub bed_vol: f32,
    pub bed_enabled: bool,
    bed_gain_current: f32,
    bed_ramp_step: f32,
    speech_ramp_step: f32,
    current_clip: Vec<(f32, f32)>,
    current_pos: usize,
    gap_frames_remaining: usize,
}

impl MixEngine {
    pub fn new(
        bed: Option<BedStreamer>,
        speech_vol: f32,
        bed_vol: f32,
        bed_enabled: bool,
    ) -> Self {
        let init_speech = if speech_vol.is_finite() {
            speech_vol.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let init_bed = if bed_enabled && bed.is_some() && bed_vol.is_finite() {
            bed_vol.clamp(0.0, 2.0)
        } else {
            0.0
        };
        Self {
            bed,
            limiter: MasterLimiter::new(INTERNAL_SR, LIMITER_CEILING),
            speech_vol: init_speech,
            speech_gain_current: init_speech,
            bed_vol: if bed_vol.is_finite() {
                bed_vol.clamp(0.0, 2.0)
            } else {
                0.25
            },
            bed_enabled,
            bed_gain_current: init_bed,
            bed_ramp_step: 1.0 / (BED_RAMP_FRAMES as f32),
            speech_ramp_step: 1.0 / (SPEECH_RAMP_FRAMES as f32),
            current_clip: Vec::new(),
            current_pos: 0,
            gap_frames_remaining: 0,
        }
    }

    pub fn swap_bed(&mut self, new_bed: Option<BedStreamer>) {
        self.bed = new_bed;
        self.bed_gain_current = 0.0;
    }

    #[allow(dead_code)]
    pub fn bed_gain_current(&self) -> f32 {
        self.bed_gain_current
    }

    pub fn is_speech_finished(&self) -> bool {
        self.current_pos >= self.current_clip.len() && self.gap_frames_remaining == 0
    }

    pub fn speech_pos_frames(&self) -> usize {
        self.current_pos.min(self.current_clip.len())
    }

    pub fn speech_len_frames(&self) -> usize {
        self.current_clip.len()
    }

    pub fn in_pause_gap(&self) -> bool {
        self.current_pos >= self.current_clip.len() && self.gap_frames_remaining > 0
    }

    /// Smoothly fade out the currently playing speech over 15 ms and skip any trailing pause gap.
    pub fn skip_current_speech(&mut self) {
        self.gap_frames_remaining = 0;
        let remain = self.current_clip.len().saturating_sub(self.current_pos);
        if remain > SPEECH_RAMP_FRAMES {
            let end = self.current_pos + SPEECH_RAMP_FRAMES;
            for i in 0..SPEECH_RAMP_FRAMES {
                let g = 1.0 - (i as f32 / SPEECH_RAMP_FRAMES as f32);
                self.current_clip[self.current_pos + i].0 *= g;
                self.current_clip[self.current_pos + i].1 *= g;
            }
            self.current_clip.truncate(end);
        }
    }

    pub fn load_speech_buffer(&mut self, samples: Vec<(f32, f32)>, post_gap_ms: u32) {
        self.current_clip = samples;
        self.current_pos = 0;
        self.gap_frames_remaining = ((post_gap_ms as u64 * INTERNAL_SR as u64) / 1000) as usize;
    }

    #[inline]
    pub fn next_frame_48k(&mut self) -> (f32, f32) {
        let target_speech = if self.speech_vol.is_finite() {
            self.speech_vol.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let sdiff = target_speech - self.speech_gain_current;
        if sdiff.abs() <= self.speech_ramp_step {
            self.speech_gain_current = target_speech;
        } else {
            self.speech_gain_current += sdiff.signum() * self.speech_ramp_step;
        }

        let (sl, sr) = if self.current_pos < self.current_clip.len() {
            let f = self.current_clip[self.current_pos];
            self.current_pos += 1;
            (
                f.0 * self.speech_gain_current,
                f.1 * self.speech_gain_current,
            )
        } else {
            if self.gap_frames_remaining > 0 {
                self.gap_frames_remaining -= 1;
            }
            (0.0, 0.0)
        };

        let mut mix_l = sl;
        let mut mix_r = sr;

        let target_bed_gain = if self.bed_enabled && self.bed.is_some() && self.bed_vol.is_finite() {
            self.bed_vol.clamp(0.0, 2.0)
        } else {
            0.0
        };
        let bdiff = target_bed_gain - self.bed_gain_current;
        let max_bstep = self.bed_ramp_step * self.bed_vol.max(0.25);
        if bdiff.abs() <= max_bstep {
            self.bed_gain_current = target_bed_gain;
        } else {
            self.bed_gain_current += bdiff.signum() * max_bstep;
        }

        if let Some(bed) = &mut self.bed {
            if self.bed_gain_current > 1e-6 {
                let (bl, br) = bed.next_frame_48k();
                mix_l += bl * self.bed_gain_current;
                mix_r += br * self.bed_gain_current;
            }
        }

        self.limiter.process_frame(mix_l, mix_r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wav(path: &Path, freq_hz: f32, amp: f32, frames: usize, channels: u16) {
        let spec = hound::WavSpec {
            channels,
            sample_rate: INTERNAL_SR,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..frames {
            let s = (2.0 * PI * freq_hz * (i as f32) / (INTERNAL_SR as f32)).sin() * amp;
            let v = (s * 32767.0).round() as i16;
            for _ in 0..channels {
                w.write_sample(v).unwrap();
            }
        }
        w.finalize().unwrap();
    }

    #[test]
    fn dsp_chaos_ramps_spikes_and_resampling() {
        let tmp = std::env::temp_dir().join("war_voices_dsp_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let bed_path = tmp.join("bed.wav");
        write_wav(&bed_path, 220.0, 0.3, 4800, 2);

        let bed = BedStreamer::open(&bed_path).unwrap();
        let mut mix = MixEngine::new(Some(bed), 1.0, 0.4, true);

        let mut speech = vec![(0.35_f32, 0.35_f32); 4500];
        speech[1200] = (100.0, -100.0);
        speech[1300] = (f32::NAN, f32::INFINITY);
        mix.load_speech_buffer(speech, 500);

        let mut max_delta = 0.0_f32;
        let mut prev_l = 0.0_f32;
        for i in 0..4500 {
            if i == 350 {
                mix.speech_vol = 0.0;
                mix.bed_enabled = false;
            }
            if i == 2000 {
                mix.speech_vol = 1.5;
                mix.bed_enabled = true;
            }
            if i == 3000 {
                mix.skip_current_speech();
            }
            let (l, r) = mix.next_frame_48k();
            assert!(l.is_finite() && r.is_finite());
            let peak_db = lin_to_db(l.abs().max(r.abs()));
            assert!(peak_db <= -1.40, "Limiter breached: {:.2} dBFS", peak_db);
            if i > 360 && i < 1100 {
                max_delta = max_delta.max((l - prev_l).abs());
            }
            prev_l = l;
        }
        assert!(max_delta < 0.04, "Speech/bed ramp clicked: {}", max_delta);

        // Resampler across 44.1 / 48 / 96 / 192 kHz
        for out_sr in [44_100_u32, 48_000, 96_000, 192_000] {
            let mut rs = StereoResampler::new(INTERNAL_SR, out_sr);
            let mut out = Vec::new();
            let mut idx = 0usize;
            rs.render_into(&mut out, 2048, || {
                idx += 1;
                let s = (2.0 * PI * 440.0 * (idx as f32) / (INTERNAL_SR as f32)).sin() * 0.4;
                (s, -s)
            });
            assert_eq!(out.len(), 2048 * 2);
            assert!(out.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }

        // Loudness analyzer sanity + corrupt file rejection
        let loud = tmp.join("loud.wav");
        let quiet = tmp.join("quiet.wav");
        write_wav(&loud, 800.0, 0.7, INTERNAL_SR as usize, 2);
        write_wav(&quiet, 800.0, 0.06, INTERNAL_SR as usize, 2);
        let al = analyze_bed_loudness(&loud).unwrap();
        let aq = analyze_bed_loudness(&quiet).unwrap();
        assert!(al.optimal_bed_vol < aq.optimal_bed_vol * 0.35);

        let bad = tmp.join("bad.opus");
        std::fs::write(&bad, b"not an opus file").unwrap();
        assert!(BedStreamer::open(&bad).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
