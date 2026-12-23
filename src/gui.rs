use crate::audio::{
    ControlCommand, HudState, LiveAudioConfig, LiveSession, OutputDeviceInfo, SubtitleLogLine,
    enumerate_output_devices,
};
use crate::config::{
    AppConfig, BedOption, CONFIG_FILENAME, format_bed_label, resolve_bed_path, scan_beds_dir,
    to_portable_path,
};
use crate::director::{DirectorConfig, DirectorFilter};
use crate::dsp::{BedAnalysis, analyze_bed_loudness};
use crate::export::{ExportOptions, ExportReport, run_export};
use crate::manifest::{Front, Manifest, SpeechRole};
use anyhow::Result;
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Vec2};
use rand::Rng;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    LivePlayer,
    OfflineExport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Flac,
    Opus,
}

struct ExportJobState {
    running: bool,
    progress_permille: Arc<AtomicU32>,
    cancel_flag: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<ExportReport, String>>>>,
    last_report: Option<ExportReport>,
    last_error: Option<String>,
}

impl Default for ExportJobState {
    fn default() -> Self {
        Self {
            running: false,
            progress_permille: Arc::new(AtomicU32::new(0)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            result: Arc::new(Mutex::new(None)),
            last_report: None,
            last_error: None,
        }
    }
}

pub struct GuiLaunchArgs {
    pub base_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub config_path: PathBuf,
    pub config: AppConfig,
    pub seed: u64,
    pub manifest: Result<Manifest, String>,
}

const APP_ICON_RGBA: &[u8] = include_bytes!("../assets/app_icon_64.rgba");

pub fn run_gui(args: GuiLaunchArgs) -> Result<()> {
    let icon = Arc::new(egui::IconData {
        rgba: APP_ICON_RGBA.to_vec(),
        width: 64,
        height: 64,
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VOICES OF WAR DIRECTOR")
            .with_icon(icon)
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([860.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "VOICES OF WAR DIRECTOR",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(VoicesApp::new(args)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Failed to launch desktop GUI: {}", e))?;

    Ok(())
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(16, 15, 14);
    visuals.panel_fill = Color32::from_rgb(16, 15, 14);
    visuals.faint_bg_color = Color32::from_rgb(24, 22, 20);
    visuals.extreme_bg_color = Color32::from_rgb(11, 10, 9);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(26, 24, 22);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(56, 50, 44));
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(34, 31, 27);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(68, 60, 52));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 42, 34);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(212, 162, 76));
    visuals.widgets.active.bg_fill = Color32::from_rgb(62, 52, 38);
    visuals.selection.bg_fill = Color32::from_rgb(112, 82, 34);
    visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(238, 198, 118));
    ctx.set_visuals(visuals);
}

struct VoicesApp {
    base_dir: PathBuf,
    assets_dir: PathBuf,
    config_path: PathBuf,
    config: AppConfig,
    beds: Vec<BedOption>,
    output_devices: Vec<OutputDeviceInfo>,
    device_picker_open: bool,
    device_search: String,
    device_switch_error: Option<String>,
    bed_analyzing: bool,
    bed_analysis_result: Arc<Mutex<Option<(String, bool, Result<BedAnalysis, String>)>>>,
    bed_analysis: Option<(String, BedAnalysis)>,
    bed_analysis_error: Option<String>,
    manifest: Option<Manifest>,
    startup_error: Option<String>,
    session: Option<LiveSession>,
    tab: ActiveTab,
    auto_scroll: bool,
    seed: u64,
    cached_history_ver: u64,
    cached_history: Vec<SubtitleLogLine>,

    // Export tab state
    export_minutes: f64,
    export_seed_text: String,
    export_front: String,
    export_faction: String,
    export_languages: Vec<String>,
    export_include_bed: bool,
    export_format: ExportFormat,
    export_out_path: PathBuf,
    export_job: ExportJobState,
}

impl VoicesApp {
    fn new(args: GuiLaunchArgs) -> Self {
        let mut config = args.config.sanitized();
        let beds = scan_beds_dir(&args.base_dir, &args.assets_dir);
        let output_devices = enumerate_output_devices();

        if config.selected_bed.is_none() {
            if let Some(first) = beds.first() {
                config.selected_bed = Some(first.stored_path.clone());
            }
        }

        let resolved_bed = config
            .selected_bed
            .as_deref()
            .map(|s| resolve_bed_path(&args.base_dir, s))
            .filter(|p| p.exists());

        let init_filter = make_filter(&config.front_filter, &config.faction_filter, &config.selected_languages);

        let (manifest_opt, session_opt, startup_error) = match args.manifest {
            Ok(m) => {
                let live_cfg = LiveAudioConfig {
                    director_cfg: DirectorConfig {
                        seed: args.seed,
                        filter: init_filter,
                        gap_min_s: if config.auto_delay_mode { 1.2 } else { config.gap_min_s },
                        gap_max_s: if config.auto_delay_mode { 3.2 } else { config.gap_max_s },
                        narrator_bridges: config.narrator_bridges,
                        speeches_per_front: config.speeches_per_front,
                    },
                    output_device_id: config.output_device_id.clone(),
                    output_device_name: config.output_device_name.clone(),
                    bed_path: resolved_bed,
                    bed_enabled: config.bed_enabled,
                    speech_vol: config.speech_vol,
                    bed_vol: config.bed_vol,
                    log_auto_clear: config.log_auto_clear,
                    log_max_lines: config.log_max_lines,
                };
                match LiveSession::start(m.clone(), live_cfg) {
                    Ok(sess) => (Some(m), Some(sess), None),
                    Err(e) => (Some(m), None, Some(format!("Audio engine failed: {}", e))),
                }
            }
            Err(err) => (None, None, Some(err)),
        };

        let default_export_path = args.base_dir.join("voices_of_war_30m.flac");
        let export_seed_text = args.seed.to_string();
        let export_front = config.front_filter.clone();
        let export_faction = config.faction_filter.clone();
        let export_languages = config.selected_languages.clone();
        let export_include_bed = config.bed_enabled && config.selected_bed.is_some();

        let mut app = Self {
            base_dir: args.base_dir,
            assets_dir: args.assets_dir,
            config_path: args.config_path,
            config,
            beds,
            output_devices,
            device_picker_open: false,
            device_search: String::new(),
            device_switch_error: None,
            bed_analyzing: false,
            bed_analysis_result: Arc::new(Mutex::new(None)),
            bed_analysis: None,
            bed_analysis_error: None,
            manifest: manifest_opt,
            startup_error,
            session: session_opt,
            tab: ActiveTab::LivePlayer,
            auto_scroll: true,
            seed: args.seed,
            cached_history_ver: u64::MAX,
            cached_history: Vec::new(),
            export_minutes: 30.0,
            export_seed_text,
            export_front,
            export_faction,
            export_languages,
            export_include_bed,
            export_format: ExportFormat::Flac,
            export_out_path: default_export_path,
            export_job: ExportJobState::default(),
        };
        if app.config.selected_bed.is_some() {
            app.trigger_bed_analysis(false);
        }
        app
    }

    fn save_config(&self) {
        let _ = self.config.save_to(&self.config_path);
    }

    fn reset_all_settings(&mut self) {
        let saved_dev_id = self.config.output_device_id.clone();
        let saved_dev_name = self.config.output_device_name.clone();
        let mut defaults = AppConfig::default();
        defaults.output_device_id = saved_dev_id;
        defaults.output_device_name = saved_dev_name;
        self.config = defaults;
        self.bed_analyzing = false;
        self.bed_analysis = None;
        self.bed_analysis_error = None;
        if let Some(sess) = &self.session {
            sess.controls.set_speech_vol(self.config.speech_vol);
            sess.controls.set_bed_vol(self.config.bed_vol);
            sess.controls.set_bed_enabled(self.config.bed_enabled);
            sess.controls.send(ControlCommand::SwapBed(None));
            sess.controls.send(ControlCommand::SetNarratorBridges {
                enabled: self.config.narrator_bridges,
                speeches_per_front: self.config.speeches_per_front,
            });
            sess.controls.send(ControlCommand::SetGapRange {
                min_s: self.config.gap_min_s,
                max_s: self.config.gap_max_s,
            });
            sess.controls.send(ControlCommand::SetLogLimit {
                auto_clear: self.config.log_auto_clear,
                max_lines: self.config.log_max_lines,
            });
        }
        self.push_filter();
        self.save_config();
    }

    fn push_filter(&self) {
        if let Some(sess) = &self.session {
            let f = make_filter(
                &self.config.front_filter,
                &self.config.faction_filter,
                &self.config.selected_languages,
            );
            sess.controls.send(ControlCommand::SetFilter(f));
        }
    }

    fn current_bed_label(&self) -> String {
        match self.config.selected_bed.as_deref() {
            None => "None (Speech Only)".to_string(),
            Some(stored) => {
                if let Some(opt) = self.beds.iter().find(|b| b.stored_path == stored) {
                    opt.label.clone()
                } else {
                    format_bed_label(&PathBuf::from(stored))
                }
            }
        }
    }

    fn apply_bed_selection(&mut self, stored_path: Option<String>) {
        self.config.selected_bed = stored_path.clone();
        self.bed_analysis = None;
        self.bed_analysis_error = None;
        if let Some(sess) = &self.session {
            let resolved = stored_path
                .as_deref()
                .map(|s| resolve_bed_path(&self.base_dir, s));
            sess.controls.send(ControlCommand::SwapBed(resolved));
        }
        self.save_config();
        if stored_path.is_some() {
            self.trigger_bed_analysis(self.config.auto_analyze_bed);
        } else {
            self.bed_analyzing = false;
        }
    }

    fn toggle_bed(&mut self) {
        self.config.bed_enabled = !self.config.bed_enabled;
        if let Some(sess) = &self.session {
            sess.controls.set_bed_enabled(self.config.bed_enabled);
        }
        self.save_config();
    }

    fn trigger_bed_analysis(&mut self, apply_on_finish: bool) {
        let Some(stored) = self.config.selected_bed.clone() else {
            self.bed_analyzing = false;
            self.bed_analysis = None;
            self.bed_analysis_error = None;
            return;
        };
        let full_path = resolve_bed_path(&self.base_dir, &stored);
        if !full_path.exists() {
            self.bed_analyzing = false;
            self.bed_analysis_error = Some(format!("Ambience file not found: {}", full_path.display()));
            return;
        }
        self.bed_analyzing = true;
        self.bed_analysis_error = None;
        let slot = Arc::clone(&self.bed_analysis_result);
        thread::spawn(move || {
            let res = analyze_bed_loudness(&full_path).map_err(|e| format!("{:#}", e));
            if let Ok(mut g) = slot.lock() {
                *g = Some((stored, apply_on_finish, res));
            }
        });
    }

    fn poll_bed_analysis(&mut self) {
        let finished = self
            .bed_analysis_result
            .try_lock()
            .ok()
            .and_then(|mut g| g.take());
        let Some((stored, apply_on_finish, res)) = finished else {
            return;
        };
        if self.config.selected_bed.as_deref() != Some(stored.as_str()) {
            return;
        }
        self.bed_analyzing = false;
        match res {
            Ok(analysis) => {
                self.bed_analysis = Some((stored, analysis));
                self.bed_analysis_error = None;
                if apply_on_finish {
                    self.config.bed_to_speech_ratio = analysis.optimal_bed_vol.clamp(0.0, 1.5);
                    self.config.bed_vol =
                        (self.config.speech_vol * self.config.bed_to_speech_ratio).clamp(0.0, 1.0);
                    if let Some(sess) = &self.session {
                        sess.controls.set_bed_vol(self.config.bed_vol);
                    }
                    self.save_config();
                }
            }
            Err(err) => {
                self.bed_analysis_error = Some(err);
            }
        }
    }

    fn apply_optimal_volume_defaults(&mut self) {
        self.config.speech_vol = 1.0;
        self.config.volume_ratio_lock = true;
        if let Some(sess) = &self.session {
            sess.controls.set_speech_vol(self.config.speech_vol);
        }

        let cached_opt = self.bed_analysis.as_ref().and_then(|(stored, a)| {
            if self.config.selected_bed.as_deref() == Some(stored.as_str()) {
                Some(a.optimal_bed_vol)
            } else {
                None
            }
        });

        if let Some(opt_bed) = cached_opt {
            self.config.bed_to_speech_ratio = opt_bed.clamp(0.0, 1.5);
            self.config.bed_vol = opt_bed.clamp(0.0, 1.0);
            if let Some(sess) = &self.session {
                sess.controls.set_bed_vol(self.config.bed_vol);
            }
            self.save_config();
        } else {
            self.config.bed_to_speech_ratio = 0.25;
            self.config.bed_vol = 0.25;
            if let Some(sess) = &self.session {
                sess.controls.set_bed_vol(self.config.bed_vol);
            }
            self.save_config();
            if self.config.selected_bed.is_some() {
                self.trigger_bed_analysis(true);
            }
        }
    }

    fn refresh_output_devices(&mut self, try_reconnect_saved: bool) {
        self.output_devices = enumerate_output_devices();
        if try_reconnect_saved
            && (self.config.output_device_id.is_some() || self.config.output_device_name.is_some())
        {
            if let Some(sess) = &mut self.session {
                let id = self.config.output_device_id.clone();
                let name = self.config.output_device_name.clone();
                match sess.switch_output_device(id.as_deref(), name.as_deref()) {
                    Ok(_) => self.device_switch_error = None,
                    Err(e) => self.device_switch_error = Some(format!("{:#}", e)),
                }
            }
        }
    }

    fn select_output_device(&mut self, dev: Option<OutputDeviceInfo>) {
        let (new_id, new_name) = match dev {
            Some(d) => (Some(d.id), Some(d.name)),
            None => (None, None),
        };
        if let Some(sess) = &mut self.session {
            match sess.switch_output_device(new_id.as_deref(), new_name.as_deref()) {
                Ok(_) => {
                    self.config.output_device_id = new_id;
                    self.config.output_device_name = new_name;
                    self.device_switch_error = None;
                    self.save_config();
                }
                Err(e) => {
                    self.device_switch_error = Some(format!("Failed to switch output: {:#}", e));
                }
            }
        } else {
            self.config.output_device_id = new_id;
            self.config.output_device_name = new_name;
            self.save_config();
        }
    }

    fn handle_hotkeys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            if let Some(sess) = &self.session {
                sess.controls.toggle_pause();
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::N)) {
            if let Some(sess) = &self.session {
                sess.controls.send(ControlCommand::SkipSpeech);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F)) {
            if let Some(sess) = &self.session {
                sess.controls.send(ControlCommand::NextFront);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::B)) {
            self.toggle_bed();
        }
    }

    fn poll_export_job(&mut self) {
        if !self.export_job.running {
            return;
        }
        let finished = self
            .export_job
            .result
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        if let Some(res) = finished {
            self.export_job.running = false;
            match res {
                Ok(rep) => {
                    self.export_job.last_report = Some(rep);
                    self.export_job.last_error = None;
                }
                Err(e) => {
                    self.export_job.last_error = Some(e);
                }
            }
        }
    }

    fn start_background_export(&mut self) {
        let Some(manifest) = self.manifest.clone() else {
            self.export_job.last_error =
                Some("No valid speech pack loaded (assets/manifest.json missing).".to_string());
            return;
        };
        let parsed_seed: u64 = self.export_seed_text.trim().parse().unwrap_or_else(|_| {
            let mut rng = rand::rng();
            rng.random::<u64>()
        });

        let mut out_path = self.export_out_path.clone();
        match self.export_format {
            ExportFormat::Flac => out_path.set_extension("flac"),
            ExportFormat::Opus => out_path.set_extension("opus"),
        };
        self.export_out_path = out_path.clone();

        let bed_path = if self.export_include_bed {
            self.config
                .selected_bed
                .as_deref()
                .map(|s| resolve_bed_path(&self.base_dir, s))
                .filter(|p| p.exists())
        } else {
            None
        };

        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let result_slot = Arc::new(Mutex::new(None));

        self.export_job = ExportJobState {
            running: true,
            progress_permille: Arc::clone(&progress),
            cancel_flag: Arc::clone(&cancel),
            result: Arc::clone(&result_slot),
            last_report: None,
            last_error: None,
        };

        let opts = ExportOptions {
            minutes: self.export_minutes.clamp(0.5, 240.0),
            out_path,
            also_opus: false,
            director_cfg: DirectorConfig {
                seed: parsed_seed,
                filter: make_filter(
                    &self.export_front,
                    &self.export_faction,
                    &self.export_languages,
                ),
                gap_min_s: self.config.gap_min_s,
                gap_max_s: self.config.gap_max_s,
                narrator_bridges: self.config.narrator_bridges,
                speeches_per_front: self.config.speeches_per_front,
            },
            bed_path,
            speech_vol: self.config.speech_vol,
            bed_vol: self.config.bed_vol,
            progress_permille: Some(progress),
            cancel_flag: Some(cancel),
        };

        thread::spawn(move || {
            let res = run_export(manifest, &opts).map_err(|e| format!("{:#}", e));
            if let Ok(mut g) = result_slot.lock() {
                *g = Some(res);
            }
        });
    }

    fn draw_header(&mut self, ui: &mut egui::Ui, snap: Option<&HudState>) {
        let card = Frame::new()
            .fill(Color32::from_rgb(24, 21, 18))
            .stroke(Stroke::new(1.0, Color32::from_rgb(66, 56, 44)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(12, 9));

        card.show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("VOICES OF WAR DIRECTOR")
                                .strong()
                                .size(19.0)
                                .color(Color32::from_rgb(232, 186, 98)),
                        );
                        ui.add_space(8.0);
                        if let Some(st) = snap {
                            let badge_color = match st.current_front {
                                Front::Western => Color32::from_rgb(84, 72, 48),
                                Front::Italian => Color32::from_rgb(56, 96, 68),
                                Front::Eastern => Color32::from_rgb(76, 82, 108),
                                Front::MiddleEast => Color32::from_rgb(138, 92, 42),
                                Front::AirAssault => Color32::from_rgb(62, 96, 126),
                                Front::Other => Color32::from_rgb(74, 74, 74),
                            };
                            Frame::new()
                                .fill(badge_color)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(st.current_front.badge_label())
                                            .strong()
                                            .size(11.5)
                                            .color(Color32::WHITE),
                                    );
                                });
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "{}  |  {} speeches  |  SEED {}",
                                    fmt_hhmmss(st.elapsed_s),
                                    st.matching_pool_size,
                                    st.seed
                                ))
                                .monospace()
                                .size(11.5)
                                .color(Color32::from_rgb(196, 186, 170)),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!("OFFLINE  |  SEED {}", self.seed))
                                    .monospace()
                                    .size(11.5)
                                    .color(Color32::from_rgb(220, 120, 100)),
                            );
                        }
                    });

                    if let Some(st) = snap {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let mode_prefix = if self.config.output_device_id.is_none()
                                && self.config.output_device_name.is_none()
                            {
                                "Default: "
                            } else {
                                ""
                            };
                            let out_label = format!(
                                "🔊 {}{} ({} Hz · {}ch) ▾",
                                mode_prefix,
                                truncate_chars(&st.device_name, 38),
                                st.device_sr,
                                st.device_channels
                            );
                            if ui
                                .button(
                                    RichText::new(out_label)
                                        .size(11.5)
                                        .color(Color32::from_rgb(228, 210, 176)),
                                )
                                .on_hover_text(
                                    "Select a Windows audio output device (searchable list). Your choice is saved persistently across restarts.",
                                )
                                .clicked()
                            {
                                self.device_picker_open = !self.device_picker_open;
                                if self.device_picker_open {
                                    self.output_devices = enumerate_output_devices();
                                }
                            }
                            if ui
                                .button("↻")
                                .on_hover_text(
                                    "Rescan Windows playback devices and reconnect your saved output device if available.",
                                )
                                .clicked()
                            {
                                self.refresh_output_devices(true);
                            }
                        });
                        if let Some(notice) = &st.device_notice {
                            ui.label(
                                RichText::new(format!("⚠ {}", notice))
                                    .size(10.5)
                                    .color(Color32::from_rgb(240, 192, 86)),
                            );
                        }
                    } else {
                        ui.add_space(4.0);
                        let saved_lbl = self
                            .config
                            .output_device_name
                            .as_deref()
                            .unwrap_or("System Default");
                        if ui
                            .button(format!("🔊 Output: {} ▾", truncate_chars(saved_lbl, 38)))
                            .on_hover_text("Select and save your preferred Windows audio output device.")
                            .clicked()
                        {
                            self.device_picker_open = !self.device_picker_open;
                            if self.device_picker_open {
                                self.output_devices = enumerate_output_devices();
                            }
                        }
                    }

                    if let Some(err) = &self.device_switch_error {
                        ui.label(
                            RichText::new(err)
                                .size(10.5)
                                .color(Color32::from_rgb(245, 110, 100)),
                        );
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (l_db, r_db, lim_on, gr_db) = snap
                        .map(|s| (s.peak_l_dbfs, s.peak_r_dbfs, s.limiter_active, s.limiter_gr_db))
                        .unwrap_or((-60.0, -60.0, false, 0.0));

                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let led_bg = if lim_on {
                                Color32::from_rgb(200, 62, 48)
                            } else {
                                Color32::from_rgb(40, 36, 30)
                            };
                            let led_fg = if lim_on {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(176, 158, 128)
                            };
                            Frame::new()
                                .fill(led_bg)
                                .corner_radius(CornerRadius::same(3))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    let txt = if lim_on {
                                        format!("LIM -1.5 dBFS (-{:.1} dB)", gr_db)
                                    } else {
                                        "LIM -1.5 dBFS OK".to_string()
                                    };
                                    ui.label(RichText::new(txt).monospace().size(10.5).color(led_fg))
                                        .on_hover_text("Hearing-safe 5 ms lookahead brickwall peak limiter capped at -1.5 dBFS.");
                                });
                        });
                        ui.add_space(4.0);
                        draw_vu_row(ui, "L", l_db);
                        ui.add_space(2.0);
                        draw_vu_row(ui, "R", r_db);
                    });
                });
            });
        });
    }

    fn draw_device_picker_window(&mut self, ctx: &egui::Context, snap: Option<&HudState>) {
        if !self.device_picker_open {
            return;
        }
        let mut open = self.device_picker_open;
        let mut chosen_action: Option<Option<OutputDeviceInfo>> = None;
        let mut do_refresh = false;

        let active_id = snap.map(|s| s.device_id.as_str()).unwrap_or("");
        let using_system_default =
            self.config.output_device_id.is_none() && self.config.output_device_name.is_none();

        egui::Window::new("Select Audio Output Device")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .default_height(430.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Search:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.device_search)
                            .hint_text("Type to filter playback devices...")
                            .desired_width(320.0),
                    );
                    if ui
                        .button("✕")
                        .on_hover_text("Clear the output device search filter.")
                        .clicked()
                    {
                        self.device_search.clear();
                    }
                    if ui
                        .button("↻ Refresh")
                        .on_hover_text("Rescan Windows playback devices.")
                        .clicked()
                    {
                        do_refresh = true;
                    }
                });

                let needle = self.device_search.trim().to_ascii_lowercase();
                let filtered: Vec<&OutputDeviceInfo> = self
                    .output_devices
                    .iter()
                    .filter(|d| needle.is_empty() || d.name.to_ascii_lowercase().contains(&needle))
                    .collect();

                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Showing {} of {} playback devices  •  Saved to {}",
                        filtered.len(),
                        self.output_devices.len(),
                        CONFIG_FILENAME
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(168, 158, 142)),
                );
                ui.separator();

                let sys_bg = if using_system_default {
                    Color32::from_rgb(66, 54, 32)
                } else {
                    Color32::from_rgb(28, 25, 22)
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(if using_system_default {
                                "✓ System Default (Follow Windows Default Output)"
                            } else {
                                "  System Default (Follow Windows Default Output)"
                            })
                            .strong(),
                        )
                        .fill(sys_bg)
                        .min_size(Vec2::new(ui.available_width(), 28.0)),
                    )
                    .on_hover_text("Always route audio to whatever playback device is currently set as Default in Windows.")
                    .clicked()
                {
                    chosen_action = Some(None);
                }

                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(ui.available_height().max(180.0))
                    .show(ui, |ui| {
                        for dev in filtered {
                            let is_saved = !using_system_default
                                && (self.config.output_device_id.as_deref()
                                    == Some(dev.id.as_str())
                                    || (!active_id.is_empty() && active_id == dev.id));
                            let fill = if is_saved {
                                Color32::from_rgb(60, 48, 28)
                            } else {
                                Color32::from_rgb(22, 20, 18)
                            };
                            let stroke = if is_saved {
                                Stroke::new(1.0, Color32::from_rgb(224, 178, 86))
                            } else {
                                Stroke::new(1.0, Color32::from_rgb(48, 42, 36))
                            };

                            let resp = Frame::new()
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let prefix = if is_saved { "✓ " } else { "" };
                                        ui.label(
                                            RichText::new(format!("{}{}", prefix, dev.name))
                                                .strong()
                                                .size(12.0)
                                                .color(if is_saved {
                                                    Color32::from_rgb(242, 204, 118)
                                                } else {
                                                    Color32::WHITE
                                                }),
                                        );
                                        if dev.is_default {
                                            ui.label(
                                                RichText::new("[WIN DEFAULT]")
                                                    .monospace()
                                                    .size(10.0)
                                                    .color(Color32::from_rgb(168, 198, 224)),
                                            );
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{:.1} kHz · {}ch",
                                                        dev.sample_rate as f32 / 1000.0,
                                                        dev.channels
                                                    ))
                                                    .monospace()
                                                    .size(10.5)
                                                    .color(Color32::from_rgb(164, 154, 140)),
                                                );
                                            },
                                        );
                                    });
                                })
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_text(format!(
                                    "Switch live audio output to '{}' and remember it across restarts.",
                                    dev.name
                                ));
                            if resp.clicked() {
                                chosen_action = Some(Some(dev.clone()));
                            }
                            ui.add_space(3.0);
                        }
                    });
            });

        self.device_picker_open = open;
        if do_refresh {
            self.refresh_output_devices(false);
        }
        if let Some(pick) = chosen_action {
            self.select_output_device(pick);
            self.device_picker_open = false;
        }
    }

    fn draw_live_tab(&mut self, ui: &mut egui::Ui, snap: Option<&HudState>) {
        if let Some(err) = &self.startup_error {
            Frame::new()
                .fill(Color32::from_rgb(48, 24, 22))
                .stroke(Stroke::new(1.0, Color32::from_rgb(186, 76, 70)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("SPEECH PACK NOT LOADED")
                            .strong()
                            .color(Color32::from_rgb(255, 148, 132)),
                    );
                    ui.label(err);
                });
            ui.add_space(8.0);
        }

        let factions: Vec<String> = self
            .manifest
            .as_ref()
            .map(|m| m.factions.clone())
            .unwrap_or_default();

        ui.columns(2, |cols| {
            // Left card: Transport, Filters & Mix
            Frame::new()
                .fill(Color32::from_rgb(24, 21, 18))
                .stroke(Stroke::new(1.0, Color32::from_rgb(56, 48, 40)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(10))
                .show(&mut cols[0], |ui| {
                    ui.label(
                        RichText::new("TRANSPORT, FILTERS & MIX")
                            .strong()
                            .size(12.0)
                            .color(Color32::from_rgb(224, 182, 102)),
                    );
                    ui.add_space(6.0);

                    let paused = snap.map(|s| s.paused).unwrap_or(false);
                    ui.horizontal_wrapped(|ui| {
                        let play_lbl = if paused {
                            "▶ Resume [Space]"
                        } else {
                            "⏸ Pause [Space]"
                        };
                        if ui
                            .button(RichText::new(play_lbl).strong())
                            .on_hover_text("Pause or resume live speech and ambience playback (Hotkey: Space).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.toggle_pause();
                            }
                        }
                        if ui
                            .button("⏭ Next Speech [N]")
                            .on_hover_text("Smoothly fade out the current speech and jump to the next speech in the shuffle bag (Hotkey: N).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::SkipSpeech);
                            }
                        }
                        if ui
                            .button("🗺 Next Front [F]")
                            .on_hover_text("Transition immediately to a new front and play a Woman's historical narration bridge (Hotkey: F).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::NextFront);
                            }
                        }
                    });

                    ui.add_space(6.0);
                    egui::Grid::new("filter_grid")
                        .num_columns(2)
                        .spacing([8.0, 5.0])
                        .show(ui, |ui| {
                            ui.label("Front:");
                            let front_lbl = if self.config.front_filter.eq_ignore_ascii_case("all") {
                                "All Fronts".to_string()
                            } else {
                                Front::from_id(&self.config.front_filter)
                                    .map(|f| f.display_name().to_string())
                                    .unwrap_or_else(|| "All Fronts".to_string())
                            };
                            let mut front_changed = false;
                            egui::ComboBox::from_id_salt("front_filter_combo")
                                .selected_text(front_lbl)
                                .width(190.0)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.front_filter,
                                            "all".to_string(),
                                            "All Fronts",
                                        )
                                        .clicked()
                                    {
                                        front_changed = true;
                                    }
                                    for f in Front::ALL {
                                        if ui
                                            .selectable_value(
                                                &mut self.config.front_filter,
                                                f.id().to_string(),
                                                f.display_name(),
                                            )
                                            .clicked()
                                        {
                                            front_changed = true;
                                        }
                                    }
                                })
                                .response
                                .on_hover_text("Filter playback to speeches from a specific front or play all fronts.");
                            if front_changed {
                                self.push_filter();
                                self.save_config();
                            }
                            ui.end_row();

                            ui.label("Faction:");
                            let fac_lbl = if self.config.faction_filter.eq_ignore_ascii_case("all") {
                                "All Factions".to_string()
                            } else {
                                self.config.faction_filter.clone()
                            };
                            let mut fac_changed = false;
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt("faction_filter_combo")
                                    .selected_text(truncate_chars(&fac_lbl, 22))
                                    .width(190.0)
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_value(
                                                &mut self.config.faction_filter,
                                                "all".to_string(),
                                                "All Factions",
                                            )
                                            .clicked()
                                        {
                                            fac_changed = true;
                                        }
                                        for fac in &factions {
                                            if ui
                                                .selectable_value(
                                                    &mut self.config.faction_filter,
                                                    fac.clone(),
                                                    fac,
                                                )
                                                .clicked()
                                            {
                                                fac_changed = true;
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text("Filter playback to a single faction or rotate across all factions.");
                            });
                            if fac_changed {
                                self.push_filter();
                                self.save_config();
                            }
                            ui.end_row();

                            ui.label("Languages:");
                            let avail_langs: Vec<String> = self
                                .manifest
                                .as_ref()
                                .map(|m| m.languages.clone())
                                .unwrap_or_default();
                            if draw_language_chips(ui, &avail_langs, &mut self.config.selected_languages) {
                                self.push_filter();
                                self.save_config();
                            }
                            ui.end_row();

                            ui.label("Bridges:");
                            ui.horizontal(|ui| {
                                let mut nb = self.config.narrator_bridges;
                                if ui
                                    .checkbox(&mut nb, "Narrator Bridges")
                                    .on_hover_text("Play Woman's historical narrations between fronts/operations.")
                                    .changed()
                                {
                                    self.config.narrator_bridges = nb;
                                    if let Some(sess) = &self.session {
                                        sess.controls.send(ControlCommand::SetNarratorBridges {
                                            enabled: self.config.narrator_bridges,
                                            speeches_per_front: self.config.speeches_per_front,
                                        });
                                    }
                                    self.save_config();
                                }
                            });
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    const MIX_BOX_W: f32 = 84.0;
                    const MIX_SLIDER_W: f32 = 150.0;
                    egui::Grid::new("speech_mix_grid")
                        .num_columns(4)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            // Row 1: Speech Volume (0..150%)
                            ui.label("Speech Vol:");
                            let mut sv_pct = (self.config.speech_vol * 100.0).round() as f64;
                            let box_ch = numeric_input_box(
                                ui,
                                "speech_vol_input",
                                &mut sv_pct,
                                0.0..=150.0,
                                0,
                                "%",
                                MIX_BOX_W,
                                true,
                                "Click to type an exact Speech Volume percentage (0-150%) and press Enter.",
                            );
                            let mut sv_f32 = sv_pct as f32;
                            ui.spacing_mut().slider_width = MIX_SLIDER_W;
                            let sl_ch = ui
                                .add(
                                    egui::Slider::new(&mut sv_f32, 0.0..=150.0)
                                        .show_value(false)
                                        .step_by(1.0),
                                )
                                .on_hover_text("Drag to adjust master speech volume (0%-150%). Scales Ambience Bed proportionally when Ratio Locked.")
                                .changed();
                            ui.label("");
                            ui.end_row();

                            if box_ch || sl_ch {
                                let pct = if sl_ch { sv_f32 } else { sv_pct as f32 };
                                self.config.speech_vol = (pct / 100.0).clamp(0.0, 1.5);
                                if self.config.volume_ratio_lock {
                                    self.config.bed_vol = (self.config.speech_vol
                                        * self.config.bed_to_speech_ratio)
                                        .clamp(0.0, 1.0);
                                }
                                if let Some(sess) = &self.session {
                                    sess.controls.set_speech_vol(self.config.speech_vol);
                                    if self.config.volume_ratio_lock {
                                        sess.controls.set_bed_vol(self.config.bed_vol);
                                    }
                                }
                                self.save_config();
                            }

                            // Row 2: Pause Gap (0.5..15 s) with Auto Delay toggle
                            ui.label("Pause Gap:");
                            let auto_delay = self.config.auto_delay_mode;
                            let mut gap_max = if auto_delay {
                                3.2_f64
                            } else {
                                self.config.gap_max_s as f64
                            };
                            let gbox_ch = numeric_input_box(
                                ui,
                                "gap_max_input",
                                &mut gap_max,
                                0.5..=15.0,
                                1,
                                " s",
                                MIX_BOX_W,
                                !auto_delay,
                                if auto_delay {
                                    "Auto Delay is ON (optimal 1.2–3.2 s randomized pauses). Uncheck Auto to set manually."
                                } else {
                                    "Click to type the maximum breathing pause between speeches (0.5-15 s) and press Enter."
                                },
                            );
                            let mut gm_f32 = gap_max as f32;
                            ui.spacing_mut().slider_width = MIX_SLIDER_W;
                            let gsl_ch = ui
                                .add_enabled(
                                    !auto_delay,
                                    egui::Slider::new(&mut gm_f32, 0.5..=15.0)
                                        .show_value(false)
                                        .step_by(0.5),
                                )
                                .on_hover_text("Drag to adjust the manual breathing pause between speeches (0.5-15 s).")
                                .changed();
                            let mut auto_cb = self.config.auto_delay_mode;
                            if ui
                                .checkbox(&mut auto_cb, "Auto")
                                .on_hover_text("Automatically use optimal randomized pauses (1.2–3.2 s) between speeches. Uncheck for manual gap control.")
                                .changed()
                            {
                                self.config.auto_delay_mode = auto_cb;
                                let (mn, mx) = if auto_cb {
                                    (1.2, 3.2)
                                } else {
                                    (self.config.gap_min_s, self.config.gap_max_s)
                                };
                                if let Some(sess) = &self.session {
                                    sess.controls.send(ControlCommand::SetGapRange {
                                        min_s: mn,
                                        max_s: mx,
                                    });
                                }
                                self.save_config();
                            }
                            ui.end_row();

                            if !auto_delay && (gbox_ch || gsl_ch) {
                                let mx = if gsl_ch { gm_f32 } else { gap_max as f32 };
                                self.config.auto_delay_mode = false;
                                self.config.gap_max_s = mx.clamp(0.5, 15.0);
                                self.config.gap_min_s = (self.config.gap_max_s * 0.4).clamp(0.3, self.config.gap_max_s);
                                if let Some(sess) = &self.session {
                                    sess.controls.send(ControlCommand::SetGapRange {
                                        min_s: self.config.gap_min_s,
                                        max_s: self.config.gap_max_s,
                                    });
                                }
                                self.save_config();
                            }
                        });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let locked = self.config.volume_ratio_lock;
                        let lock_bg = if locked {
                            Color32::from_rgb(122, 88, 34)
                        } else {
                            Color32::from_rgb(40, 36, 32)
                        };
                        let lock_label = if locked {
                            format!(
                                "🔒 Ratio Locked ({:.0}%)",
                                self.config.bed_to_speech_ratio * 100.0
                            )
                        } else {
                            "🔓 Ratio Unlocked".to_string()
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(lock_label).size(11.5).color(Color32::WHITE),
                                )
                                .fill(lock_bg),
                            )
                            .on_hover_text("Lock Ambience Bed volume proportionally to Speech Volume. Adjusting Bed Vol while locked updates the ratio.")
                            .clicked()
                        {
                            self.config.volume_ratio_lock = !self.config.volume_ratio_lock;
                            if self.config.volume_ratio_lock && self.config.speech_vol > 0.01 {
                                self.config.bed_to_speech_ratio =
                                    (self.config.bed_vol / self.config.speech_vol).clamp(0.0, 1.5);
                            }
                            self.save_config();
                        }

                        if ui
                            .button(RichText::new("↺ Reset Volumes").size(11.5))
                            .on_hover_text("Reset Speech Volume to 100%, set Ambience Bed to its analyzed optimal level, and enable Ratio Locked.")
                            .clicked()
                        {
                            self.apply_optimal_volume_defaults();
                        }

                        if ui
                            .button(
                                RichText::new("↺ Reset All")
                                    .size(11.5)
                                    .color(Color32::from_rgb(255, 180, 170)),
                            )
                            .on_hover_text("Reset all filters, languages, volumes, Auto Delay, ambience bed, and subtitle log settings to defaults (keeps your selected output device).")
                            .clicked()
                        {
                            self.reset_all_settings();
                        }
                    });
                });

            // Right card: Ambience Bed Panel
            Frame::new()
                .fill(Color32::from_rgb(24, 21, 18))
                .stroke(Stroke::new(1.0, Color32::from_rgb(56, 48, 40)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(10))
                .show(&mut cols[1], |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("AMBIENCE BED (CLICK-FREE 30ms RAMP)")
                                .strong()
                                .size(12.0)
                                .color(Color32::from_rgb(224, 182, 102)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let is_on = self.config.bed_enabled;
                            let btn_color = if is_on {
                                Color32::from_rgb(122, 88, 34)
                            } else {
                                Color32::from_rgb(76, 40, 38)
                            };
                            let btn_text = if is_on { "BED: ON  [B]" } else { "BED: OFF [B]" };
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(btn_text).strong().color(Color32::WHITE),
                                    )
                                    .fill(btn_color)
                                    .min_size(Vec2::new(108.0, 24.0)),
                                )
                                .on_hover_text("Toggle background ambience ON or OFF with a click-free 30 ms fade (Hotkey: B).")
                                .clicked()
                            {
                                self.toggle_bed();
                            }
                        });
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Loop:");
                        let current_label = self.current_bed_label();
                        let mut newly_picked: Option<Option<String>> = None;
                        let combo_w = (ui.available_width() - 120.0).clamp(130.0, 235.0);
                        egui::ComboBox::from_id_salt("bed_selector_combo")
                            .selected_text(current_label)
                            .width(combo_w)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        self.config.selected_bed.is_none(),
                                        "None (Speech Only)",
                                    )
                                    .clicked()
                                {
                                    newly_picked = Some(None);
                                }
                                for opt in &self.beds {
                                    let sel = self.config.selected_bed.as_deref()
                                        == Some(opt.stored_path.as_str());
                                    if ui.selectable_label(sel, &opt.label).clicked() {
                                        newly_picked = Some(Some(opt.stored_path.clone()));
                                    }
                                }
                            })
                            .response
                            .on_hover_text("Select a seamless ambience loop from assets/beds/ or play speeches only.");
                        if let Some(pick) = newly_picked {
                            self.apply_bed_selection(pick);
                        }
                        if ui
                            .button("Browse...")
                            .on_hover_text("Browse for any .opus, .ogg, .flac, .wav, or .mp3 seamless loop and hot-swap it live.")
                            .clicked()
                        {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Audio Loops", &["opus", "ogg", "flac", "wav", "mp3"])
                                .pick_file()
                            {
                                let stored = to_portable_path(&self.base_dir, &path);
                                self.beds = scan_beds_dir(&self.base_dir, &self.assets_dir);
                                self.apply_bed_selection(Some(stored));
                                if !self.config.bed_enabled {
                                    self.toggle_bed();
                                }
                            }
                        }
                        if ui
                            .button("↻")
                            .on_hover_text("Rescan assets/beds/ for ambience loop files.")
                            .clicked()
                        {
                            self.beds = scan_beds_dir(&self.base_dir, &self.assets_dir);
                        }
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Bed Vol:");
                        let mut bv_pct = (self.config.bed_vol * 100.0).round() as f64;
                        let box_ch = numeric_input_box(
                            ui,
                            "bed_vol_input",
                            &mut bv_pct,
                            0.0..=100.0,
                            0,
                            "%",
                            84.0,
                            true,
                            "Click to type an exact Ambience Bed volume percentage (0-100%) and press Enter.",
                        );
                        let mut bv_f32 = bv_pct as f32;
                        ui.spacing_mut().slider_width = 150.0;
                        let sl_ch = ui
                            .add(
                                egui::Slider::new(&mut bv_f32, 0.0..=100.0)
                                    .show_value(false)
                                    .step_by(1.0),
                            )
                            .on_hover_text("Drag to adjust background ambience bed volume (0%-100%). Updates the locked ratio when Ratio Locked.")
                            .changed();
                        if box_ch || sl_ch {
                            let pct = if sl_ch { bv_f32 } else { bv_pct as f32 };
                            self.config.bed_vol = (pct / 100.0).clamp(0.0, 1.0);
                            if self.config.volume_ratio_lock && self.config.speech_vol > 0.01 {
                                self.config.bed_to_speech_ratio =
                                    (self.config.bed_vol / self.config.speech_vol).clamp(0.0, 1.5);
                            }
                            if let Some(sess) = &self.session {
                                sess.controls.set_bed_vol(self.config.bed_vol);
                            }
                            self.save_config();
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let mut auto_an = self.config.auto_analyze_bed;
                        if ui
                            .checkbox(&mut auto_an, "Auto-Analyze")
                            .on_hover_text("Automatically analyze ambience loudness when loading or swapping a loop.")
                            .changed()
                        {
                            self.config.auto_analyze_bed = auto_an;
                            self.save_config();
                            if auto_an && self.config.selected_bed.is_some() {
                                self.config.volume_ratio_lock = true;
                                self.trigger_bed_analysis(true);
                            }
                        }
                        let can_an = self.config.selected_bed.is_some() && !self.bed_analyzing;
                        if ui
                            .add_enabled(
                                can_an,
                                egui::Button::new(RichText::new("⚡ Analyze").size(11.5)),
                            )
                            .on_hover_text("Analyze the selected loop's RMS and speech-band energy, set Bed Vol to optimal level, and lock the ratio.")
                            .clicked()
                        {
                            self.config.volume_ratio_lock = true;
                            self.trigger_bed_analysis(true);
                        }
                    });

                    if self.bed_analyzing {
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new("Analyzing ambience loudness...")
                                .monospace()
                                .size(10.5)
                                .color(Color32::from_rgb(236, 196, 88)),
                        );
                    } else if let Some((_, a)) = &self.bed_analysis {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "Analyzed ({:.0}s): RMS {:.1} · Speech {:.1} · Peak {:.1} dBFS → Opt {:.0}%",
                                    a.analyzed_s,
                                    a.rms_dbfs,
                                    a.speech_band_dbfs,
                                    a.peak_dbfs,
                                    a.optimal_bed_vol * 100.0
                                ))
                                .monospace()
                                .size(10.5)
                                .color(Color32::from_rgb(196, 178, 138)),
                            )
                            .wrap(),
                        );
                    } else if let Some(err) = &self.bed_analysis_error {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Analysis error: {}", err))
                                    .size(10.5)
                                    .color(Color32::from_rgb(240, 120, 100)),
                            )
                            .wrap(),
                        );
                    } else if self.beds.is_empty() && self.config.selected_bed.is_none() {
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new("Optional: drop seamless .opus/.flac/.ogg loops into assets/beds/ or click Browse...")
                                    .size(11.0)
                                    .color(Color32::from_rgb(154, 144, 130)),
                            )
                            .wrap(),
                        );
                    }
                });
        });

        ui.add_space(8.0);

        // Now Playing Banner with live progress bar
        Frame::new()
            .fill(Color32::from_rgb(28, 24, 20))
            .stroke(Stroke::new(1.0, Color32::from_rgb(92, 74, 46)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                if let Some(st) = snap {
                    ui.horizontal_wrapped(|ui| {
                        let status = if st.in_pause_gap {
                            "BETWEEN SPEECHES"
                        } else if st.paused {
                            "PAUSED"
                        } else if st.current_role == SpeechRole::Narration {
                            "NARRATOR"
                        } else if st.current_role == SpeechRole::Victory {
                            "VICTORY"
                        } else {
                            "NOW PLAYING"
                        };
                        let status_color = if st.current_role == SpeechRole::Narration {
                            Color32::from_rgb(245, 206, 122)
                        } else if st.current_role == SpeechRole::Victory {
                            Color32::from_rgb(245, 210, 110)
                        } else {
                            Color32::from_rgb(236, 192, 104)
                        };
                        ui.label(
                            RichText::new(format!("{}:", status))
                                .strong()
                                .monospace()
                                .size(11.5)
                                .color(status_color),
                        );
                        ui.label(
                            RichText::new(format!("{} — {}", st.current_operation, st.current_map))
                                .strong()
                                .size(13.5)
                                .color(Color32::WHITE),
                        );
                        ui.label(
                            RichText::new(format!(
                                "  |  {} ({})  ·  {}  ·  {}",
                                st.current_faction,
                                st.current_language,
                                st.current_front.display_name(),
                                st.current_role.display_name()
                            ))
                            .size(12.0)
                            .color(Color32::from_rgb(206, 194, 174)),
                        );
                        if st.used_fallback_pool {
                            ui.label(
                                RichText::new("  [filter empty → playing all]")
                                    .size(10.5)
                                    .color(Color32::from_rgb(240, 168, 92)),
                            );
                        }
                    });
                    ui.add_space(5.0);
                    let frac = if st.clip_duration_s > 0.0 {
                        (st.clip_elapsed_s / st.clip_duration_s).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_height(13.0)
                            .text(format!(
                                "{} / {}",
                                fmt_mmss(st.clip_elapsed_s),
                                fmt_mmss(st.clip_duration_s)
                            )),
                    );
                } else {
                    ui.label("No active speech session.");
                }
            });

        ui.add_space(8.0);

        // Live Subtitles Log
        Frame::new()
            .fill(Color32::from_rgb(18, 17, 15))
            .stroke(Stroke::new(1.0, Color32::from_rgb(56, 48, 40)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("LIVE SUBTITLES ({})", self.cached_history.len()))
                            .strong()
                            .size(12.0)
                            .color(Color32::from_rgb(224, 182, 102)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("Clear")
                            .on_hover_text("Clear all displayed lines from the live subtitle log.")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::ClearHistory);
                            }
                        }
                        ui.checkbox(&mut self.auto_scroll, "Auto-scroll")
                            .on_hover_text("Automatically keep the subtitle log scrolled to the newest line.");

                        let mut max_lines_f = self.config.log_max_lines as f64;
                        let mut auto_clear = self.config.log_auto_clear;
                        let mut changed = false;

                        if numeric_input_box(
                            ui,
                            "log_max_lines_input",
                            &mut max_lines_f,
                            10.0..=2000.0,
                            0,
                            " lines",
                            92.0,
                            auto_clear,
                            "Click to type the maximum subtitle lines kept before oldest lines auto-clear (10-2000).",
                        ) {
                            changed = true;
                        }
                        if ui
                            .checkbox(&mut auto_clear, "Auto-clear")
                            .on_hover_text("Automatically trim oldest subtitle lines so multi-hour sessions never lag or grow memory.")
                            .changed()
                        {
                            changed = true;
                        }
                        if changed {
                            self.config.log_auto_clear = auto_clear;
                            self.config.log_max_lines = (max_lines_f.round() as usize).clamp(10, 2000);
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::SetLogLimit {
                                    auto_clear: self.config.log_auto_clear,
                                    max_lines: self.config.log_max_lines,
                                });
                            }
                            self.save_config();
                        }
                    });
                });

                ui.separator();

                let scroll_height = ui.available_height().max(160.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(scroll_height)
                    .stick_to_bottom(self.auto_scroll)
                    .show(ui, |ui| {
                        for line in &self.cached_history {
                            if line.is_header {
                                let hdr_color = if line.is_narration {
                                    Color32::from_rgb(245, 206, 122)
                                } else {
                                    Color32::from_rgb(212, 168, 92)
                                };
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "[{}] {} {}",
                                            fmt_hhmmss(line.timestamp_s),
                                            line.faction,
                                            line.text
                                        ))
                                        .strong()
                                        .monospace()
                                        .size(12.0)
                                        .color(hdr_color),
                                    );
                                });
                            } else if let Some(orig) = line.original_text.as_deref() {
                                if !orig.trim().is_empty() && orig.trim() != line.text.trim() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("[{}]", fmt_hhmmss(line.timestamp_s)))
                                                .monospace()
                                                .size(11.5)
                                                .color(Color32::from_rgb(138, 130, 118)),
                                        );
                                        ui.label(
                                            RichText::new(orig)
                                                .size(13.0)
                                                .color(Color32::from_rgb(242, 238, 230)),
                                        );
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(74.0);
                                        ui.label(
                                            RichText::new(format!("↳ {}", line.text))
                                                .italics()
                                                .size(12.2)
                                                .color(Color32::from_rgb(228, 196, 130)),
                                        );
                                    });
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("[{}]", fmt_hhmmss(line.timestamp_s)))
                                                .monospace()
                                                .size(11.5)
                                                .color(Color32::from_rgb(138, 130, 118)),
                                        );
                                        ui.label(
                                            RichText::new(&line.text)
                                                .size(13.0)
                                                .color(Color32::from_rgb(236, 230, 220)),
                                        );
                                    });
                                }
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("[{}]", fmt_hhmmss(line.timestamp_s)))
                                            .monospace()
                                            .size(11.5)
                                            .color(Color32::from_rgb(138, 130, 118)),
                                    );
                                    ui.label(
                                        RichText::new(&line.text)
                                            .size(13.0)
                                            .color(if line.is_narration {
                                                Color32::from_rgb(242, 226, 186)
                                            } else {
                                                Color32::from_rgb(236, 230, 220)
                                            }),
                                    );
                                });
                            }
                        }
                    });
            });
    }

    fn draw_export_tab(&mut self, ui: &mut egui::Ui) {
        let factions: Vec<String> = self
            .manifest
            .as_ref()
            .map(|m| m.factions.clone())
            .unwrap_or_default();

        Frame::new()
            .fill(Color32::from_rgb(24, 21, 18))
            .stroke(Stroke::new(1.0, Color32::from_rgb(56, 48, 40)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("OFFLINE SESSION EXPORTER (FASTER-THAN-REALTIME)")
                        .strong()
                        .size(14.0)
                        .color(Color32::from_rgb(232, 186, 98)),
                );
                ui.label(
                    RichText::new(
                        "Renders a unique, deterministic speech session with synced subtitles using the exact live DSP and -1.5 dBFS limiter.",
                    )
                    .color(Color32::from_rgb(184, 174, 160)),
                );
                ui.add_space(12.0);

                egui::Grid::new("export_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Duration (minutes):");
                        numeric_input_box(
                            ui,
                            "export_duration_input",
                            &mut self.export_minutes,
                            0.5..=240.0,
                            1,
                            " min",
                            92.0,
                            true,
                            "Click to type the export duration in minutes (0.5-240) and press Enter.",
                        );
                        ui.end_row();

                        ui.label("PRNG Seed:");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.export_seed_text)
                                    .desired_width(180.0),
                            );
                            if ui
                                .button("Randomize")
                                .on_hover_text("Generate a fresh random 64-bit seed.")
                                .clicked()
                            {
                                let mut rng = rand::rng();
                                self.export_seed_text = rng.random::<u64>().to_string();
                            }
                        });
                        ui.end_row();

                        ui.label("Front Filter:");
                        let fl = if self.export_front.eq_ignore_ascii_case("all") {
                            "All Fronts".to_string()
                        } else {
                            Front::from_id(&self.export_front)
                                .map(|f| f.display_name().to_string())
                                .unwrap_or_else(|| "All Fronts".to_string())
                        };
                        egui::ComboBox::from_id_salt("export_front_combo")
                            .selected_text(fl)
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.export_front, "all".to_string(), "All Fronts");
                                for f in Front::ALL {
                                    ui.selectable_value(
                                        &mut self.export_front,
                                        f.id().to_string(),
                                        f.display_name(),
                                    );
                                }
                            })
                            .response
                            .on_hover_text("Optionally restrict the exported session to a single front.");
                        ui.end_row();

                        ui.label("Faction Filter:");
                        let facl = if self.export_faction.eq_ignore_ascii_case("all") {
                            "All Factions".to_string()
                        } else {
                            self.export_faction.clone()
                        };
                        egui::ComboBox::from_id_salt("export_faction_combo")
                            .selected_text(facl)
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.export_faction, "all".to_string(), "All Factions");
                                for fac in &factions {
                                    ui.selectable_value(&mut self.export_faction, fac.clone(), fac);
                                }
                            })
                            .response
                            .on_hover_text("Optionally restrict the exported session to a single faction.");
                        ui.end_row();

                        ui.label("Output Format:");
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.export_format, ExportFormat::Flac, "FLAC (Pure Rust, lossless)")
                                .on_hover_text("Export lossless 48 kHz 16-bit stereo FLAC natively in pure Rust.");
                            ui.radio_value(&mut self.export_format, ExportFormat::Opus, "Opus 128k (mobile, via ffmpeg)")
                                .on_hover_text("Export compact 128 kbps VBR Opus for mobile listening (requires ffmpeg).");
                        });
                        ui.end_row();

                        ui.label("Options:");
                        let bed_lbl = self.current_bed_label();
                        ui.horizontal(|ui| {
                            ui.add_enabled(
                                self.config.selected_bed.is_some(),
                                egui::Checkbox::new(
                                    &mut self.export_include_bed,
                                    format!("Include Ambience Bed ({})", bed_lbl),
                                ),
                            )
                            .on_hover_text("Mix the selected seamless ambience loop underneath the exported speeches.");
                        });
                        ui.end_row();

                        ui.label("Languages:");
                        let avail_langs: Vec<String> = self
                            .manifest
                            .as_ref()
                            .map(|m| m.languages.clone())
                            .unwrap_or_default();
                        draw_language_chips(ui, &avail_langs, &mut self.export_languages);
                        ui.end_row();

                        ui.label("Save Path:");
                        ui.horizontal(|ui| {
                            let mut path_str = self.export_out_path.to_string_lossy().to_string();
                            if ui
                                .add(egui::TextEdit::singleline(&mut path_str).desired_width(380.0))
                                .changed()
                            {
                                self.export_out_path = PathBuf::from(path_str);
                            }
                            if ui
                                .button("Save As...")
                                .on_hover_text("Choose output audio file location (a matching .transcript.txt is also written).")
                                .clicked()
                            {
                                let (lbl, ext) = match self.export_format {
                                    ExportFormat::Flac => ("FLAC Audio", "flac"),
                                    ExportFormat::Opus => ("Opus Audio", "opus"),
                                };
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter(lbl, &[ext])
                                    .set_file_name(format!(
                                        "voices_of_war_{}m.{}",
                                        self.export_minutes.round() as u32,
                                        ext
                                    ))
                                    .save_file()
                                {
                                    self.export_out_path = p;
                                }
                            }
                        });
                        ui.end_row();
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let can_start = !self.export_job.running && self.manifest.is_some();
                    if ui
                        .add_enabled(
                            can_start,
                            egui::Button::new(RichText::new("Render Session").strong())
                                .fill(Color32::from_rgb(122, 88, 34))
                                .min_size(Vec2::new(150.0, 30.0)),
                        )
                        .on_hover_text("Render the configured speech session faster-than-realtime on a background thread.")
                        .clicked()
                    {
                        self.start_background_export();
                    }
                    if self.export_job.running {
                        if ui
                            .button("Cancel")
                            .on_hover_text("Abort the running offline export job.")
                            .clicked()
                        {
                            self.export_job.cancel_flag.store(true, Ordering::Relaxed);
                        }
                        let pm = self.export_job.progress_permille.load(Ordering::Relaxed);
                        ui.add(
                            egui::ProgressBar::new((pm as f32) / 1000.0)
                                .desired_width(280.0)
                                .show_percentage(),
                        );
                    }
                });

                if let Some(err) = &self.export_job.last_error {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("Export failed: {}", err))
                            .color(Color32::from_rgb(245, 110, 100)),
                    );
                }
                if let Some(rep) = &self.export_job.last_report {
                    ui.add_space(10.0);
                    Frame::new()
                        .fill(Color32::from_rgb(38, 32, 22))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(198, 152, 72)))
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("EXPORT COMPLETE")
                                    .strong()
                                    .color(Color32::from_rgb(236, 198, 114)),
                            );
                            ui.label(format!("Audio file : {}", rep.out_path.display()));
                            ui.label(format!("Transcript : {}", rep.transcript_path.display()));
                            ui.label(format!(
                                "Metrics    : {:.1}s | {} speeches | RMS {:.2} dBFS | Peak {:.2} dBFS",
                                rep.duration_s, rep.speeches_played, rep.rms_dbfs, rep.peak_dbfs
                            ));
                        });
                }
            });
    }
}

impl eframe::App for VoicesApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_hotkeys(ctx);
        self.poll_bed_analysis();
        self.poll_export_job();
        ctx.request_repaint_after(Duration::from_millis(40));

        let snap = self.session.as_ref().and_then(|s| {
            s.hud_state.lock().ok().map(|g| {
                if g.history_version != self.cached_history_ver {
                    self.cached_history_ver = g.history_version;
                    self.cached_history = g.history.iter().cloned().collect();
                }
                g.clone_without_history()
            })
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            self.draw_header(ui, snap.as_ref());
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, ActiveTab::LivePlayer, "🎙 LIVE SPEECHES")
                    .on_hover_text("Switch to the live infinite pre-battle speech player, filters, mixer, and subtitles.");
                ui.selectable_value(&mut self.tab, ActiveTab::OfflineExport, "💾 OFFLINE EXPORT")
                    .on_hover_text("Switch to the faster-than-realtime offline session renderer (FLAC / Opus).");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("Config: {}", CONFIG_FILENAME))
                            .size(10.5)
                            .color(Color32::from_rgb(132, 122, 108)),
                    );
                });
            });
            ui.add_space(4.0);

            match self.tab {
                ActiveTab::LivePlayer => self.draw_live_tab(ui, snap.as_ref()),
                ActiveTab::OfflineExport => self.draw_export_tab(ui),
            }
        });

        self.draw_device_picker_window(ctx, snap.as_ref());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_config();
        if let Some(sess) = &mut self.session {
            sess.shutdown();
        }
    }
}

fn draw_language_chips(ui: &mut egui::Ui, available: &[String], selected: &mut Vec<String>) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        let all_active = selected.is_empty();
        let all_fill = if all_active {
            Color32::from_rgb(122, 88, 34)
        } else {
            Color32::from_rgb(40, 36, 32)
        };
        if ui
            .add(
                egui::Button::new(RichText::new("All").size(11.0).color(Color32::WHITE))
                    .fill(all_fill),
            )
            .on_hover_text("Play speeches in all languages.")
            .clicked()
        {
            if !selected.is_empty() {
                selected.clear();
                changed = true;
            }
        }
        for lang in available {
            let active = selected.iter().any(|l| l.eq_ignore_ascii_case(lang));
            let fill = if active {
                Color32::from_rgb(122, 88, 34)
            } else {
                Color32::from_rgb(40, 36, 32)
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(lang).size(11.0).color(Color32::WHITE))
                        .fill(fill),
                )
                .on_hover_text(format!("Toggle {} speeches (multiple languages can be selected at once).", lang))
                .clicked()
            {
                if active {
                    selected.retain(|l| !l.eq_ignore_ascii_case(lang));
                } else {
                    selected.push(lang.clone());
                    selected.sort_by_key(|s| s.to_ascii_lowercase());
                }
                changed = true;
            }
        }
    });
    changed
}

fn make_filter(front_id: &str, faction: &str, languages: &[String]) -> DirectorFilter {
    DirectorFilter {
        front: if front_id.eq_ignore_ascii_case("all") {
            None
        } else {
            Front::from_id(front_id)
        },
        faction: if faction.eq_ignore_ascii_case("all") {
            None
        } else {
            Some(faction.to_string())
        },
        languages: languages.to_vec(),
    }
}

fn draw_vu_row(ui: &mut egui::Ui, label: &str, dbfs: f32) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .monospace()
                .size(10.5)
                .color(Color32::from_rgb(188, 178, 162)),
        );
        let norm = ((dbfs + 48.0) / 48.0).clamp(0.0, 1.0);
        let desired = Vec2::new(128.0, 8.0);
        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 2.0, Color32::from_rgb(12, 11, 10));
        let fill_w = rect.width() * norm;
        if fill_w > 0.5 {
            let color = if dbfs > -3.0 {
                Color32::from_rgb(235, 76, 62)
            } else if dbfs > -10.0 {
                Color32::from_rgb(236, 190, 62)
            } else {
                Color32::from_rgb(208, 168, 86)
            };
            let fill_rect = egui::Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
            painter.rect_filled(fill_rect, 2.0, color);
        }
        ui.label(
            RichText::new(format!("{:5.1}", dbfs.max(-60.0)))
                .monospace()
                .size(10.0)
                .color(Color32::from_rgb(176, 166, 150)),
        );
    });
}

fn fmt_hhmmss(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn fmt_mmss(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{:02}:{:02}", m, s)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else if max_chars <= 3 {
        ".".repeat(max_chars)
    } else {
        let cut: String = s.chars().take(max_chars - 3).collect();
        format!("{}...", cut)
    }
}

fn parse_numeric_input(raw: &str, range: &std::ops::RangeInclusive<f64>) -> Option<f64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-' || *c == '+' || *c == '.')
        .collect();
    let v = cleaned.parse::<f64>().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some(v.clamp(*range.start(), *range.end()))
}

#[allow(clippy::too_many_arguments)]
fn numeric_input_box(
    ui: &mut egui::Ui,
    id_salt: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    decimals: usize,
    suffix: &str,
    width: f32,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let id = ui.make_persistent_id(id_salt);
    let buf_id = id.with("edit_buf");

    let mut text = ui
        .memory(|m| m.data.get_temp::<String>(buf_id))
        .unwrap_or_else(|| format!("{:.*}{}", decimals, *value, suffix));

    let resp = ui
        .add_enabled_ui(enabled, |ui| {
            ui.add_sized(
                Vec2::new(width, 20.0),
                egui::TextEdit::singleline(&mut text)
                    .id(id)
                    .desired_width(width)
                    .horizontal_align(egui::Align::Center),
            )
        })
        .inner
        .on_hover_text(tooltip);

    if resp.gained_focus() {
        let bare = format!("{:.*}", decimals, *value);
        let char_len = bare.chars().count();
        ui.memory_mut(|m| m.data.insert_temp(buf_id, bare));
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(char_len),
            )));
            state.store(ui.ctx(), id);
        }
        return false;
    }

    let mut committed = false;
    if resp.has_focus() {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            ui.memory_mut(|m| m.data.remove::<String>(buf_id));
            resp.surrender_focus();
            return false;
        }
        ui.memory_mut(|m| m.data.insert_temp(buf_id, text.clone()));
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(parsed) = parse_numeric_input(&text, &range) {
                if (parsed - *value).abs() > 1e-6 {
                    *value = parsed;
                    committed = true;
                }
            }
            ui.memory_mut(|m| m.data.remove::<String>(buf_id));
            resp.surrender_focus();
            return committed;
        }
    } else if resp.lost_focus() {
        if let Some(parsed) = parse_numeric_input(&text, &range) {
            if (parsed - *value).abs() > 1e-6 {
                *value = parsed;
                committed = true;
            }
        }
        ui.memory_mut(|m| m.data.remove::<String>(buf_id));
    }

    committed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_numeric_input_handles_units_and_clamping() {
        assert_eq!(parse_numeric_input("75%", &(0.0..=150.0)), Some(75.0));
        assert_eq!(parse_numeric_input("200%", &(0.0..=150.0)), Some(150.0));
        assert_eq!(parse_numeric_input("3.5 s", &(0.0..=15.0)), Some(3.5));
        assert_eq!(parse_numeric_input("250 lines", &(10.0..=2000.0)), Some(250.0));
        assert_eq!(parse_numeric_input("bad", &(0.0..=100.0)), None);
    }
}
