use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ComboBox, FontFamily, FontId, Frame, Id, Layout, Margin, Pos2,
    Rect, RichText, Rounding, ScrollArea, Sense, Shape, Slider, Stroke, Ui, Vec2,
    ViewportCommand,
};

use crate::audio_router::AudioRouter;
use crate::core_audio::unmute_render_endpoints;
use crate::models::{AppSettings, AudioDeviceInfo, ChannelMix, EngineTelemetry, EqSettings};
use crate::settings_store::SettingsStore;
use crate::video_player::NativeVideoPlayer;

pub type FilePickerFn = Arc<dyn Fn() -> String + Send + Sync>;

// Matte Charcoal-Slate Studio Palette (disciplined 2-accent system)
const BG_APP: Color32 = Color32::from_rgb(15, 17, 21);        // #0F1115
const BG_CARD: Color32 = Color32::from_rgb(23, 27, 34);       // #171B22
const BG_WELL: Color32 = Color32::from_rgb(17, 20, 26);       // #11141A
const BG_CONTROL: Color32 = Color32::from_rgb(30, 36, 46);    // #1E242E
const BORDER_LINE: Color32 = Color32::from_rgb(37, 44, 56);   // #252C38
const TEXT_PRIMARY: Color32 = Color32::from_rgb(248, 250, 252); // #F8FAFC
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);   // #94A3B8
const TEXT_DIM: Color32 = Color32::from_rgb(78, 92, 112);
const ACCENT_CYAN: Color32 = Color32::from_rgb(34, 211, 238);   // #22D3EE
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);  // #F59E0B
const STATUS_RED: Color32 = Color32::from_rgb(244, 63, 94);     // alerts / clip / mute

const MATRIX_COLS: [&str; 8] = ["FL", "FR", "FC", "LFE", "SL", "SR", "BL", "BR"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Listen,
    SpeakersSync,
    TuningEq,
    RoutingMedia,
    TestSync,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VectorIcon {
    WaveLogo,
    Listen,
    Sliders,
    Speakers,
    Movie,
    Test,
    Play,
    Pause,
    Stop,
    Mute,
    Unmute,
    Refresh,
    Swap,
    Fullscreen,
    Warning,
    Info,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SelectedSpeaker {
    ExtLeft,
    ExtRight,
    Center,
    RearLeft,
    RearRight,
    Woofer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveMeterSpec {
    slot: SelectedSpeaker,
    label: String,
    peak_idx: usize,
    is_center_accent: bool,
}

/// Pure native Rust eframe/egui studio console for CenterStage Audio.
pub struct CenterStageApp {
    base_dir: std::path::PathBuf,
    store: Arc<SettingsStore>,
    router: Arc<AudioRouter>,
    open_media_fn: FilePickerFn,
    open_sub_fn: FilePickerFn,

    settings: AppSettings,
    devices: Vec<AudioDeviceInfo>,
    telemetry: EngineTelemetry,
    master_mute: bool,

    active_tab: NavTab,
    show_advanced: bool,
    show_matrix_editor: bool,
    show_disconnected_saved: bool,
    show_about: bool,
    selected_speaker: SelectedSpeaker,
    confirm_reset_until: Option<Instant>,

    active_test_channel: String,
    tester_pan: f64,
    tester_vol: f64,

    meter_peaks: [f64; 6],
    meter_peak_hold_ticks: [u8; 6],

    video_player: NativeVideoPlayer,
    fullscreen: bool,
    seek_drag_sec: Option<f64>,
    media_vol: f32,
    av_offset_ms: f32,

    save_status: String,
    save_dirty_at: Option<Instant>,
    toast_msg: Option<(String, bool, Instant)>,

    media_pick_rx: Option<Receiver<String>>,
    sub_pick_rx: Option<Receiver<String>>,
    last_dev_refresh: Instant,
}

impl CenterStageApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        base_dir: std::path::PathBuf,
        store: Arc<SettingsStore>,
        router: Arc<AudioRouter>,
        open_media_fn: FilePickerFn,
        open_sub_fn: FilePickerFn,
    ) -> Self {
        apply_studio_theme(&cc.egui_ctx);
        let settings = store.get();
        let telemetry = router.get_telemetry();
        let devices = router.refresh_devices();
        let master_mute = router.master_mute();

        let init_tab = match settings.preferred_mode.as_str() {
            "media" => NavTab::RoutingMedia,
            "test" => NavTab::TestSync,
            _ => NavTab::Listen,
        };
        let eng_mode = if settings.preferred_mode.is_empty() {
            "live"
        } else {
            settings.preferred_mode.as_str()
        };
        router.set_mode(eng_mode);

        Self {
            base_dir,
            store,
            router,
            open_media_fn,
            open_sub_fn,
            settings,
            devices,
            telemetry,
            master_mute,
            active_tab: init_tab,
            show_advanced: false,
            show_matrix_editor: false,
            show_disconnected_saved: false,
            show_about: false,
            selected_speaker: SelectedSpeaker::Center,
            confirm_reset_until: None,
            active_test_channel: "none".to_string(),
            tester_pan: 0.0,
            tester_vol: 0.55,
            meter_peaks: [0.0; 6],
            meter_peak_hold_ticks: [0; 6],
            video_player: NativeVideoPlayer::default(),
            fullscreen: false,
            seek_drag_sec: None,
            media_vol: 0.85,
            av_offset_ms: 0.0,
            save_status: "All changes saved".to_string(),
            save_dirty_at: None,
            toast_msg: None,
            media_pick_rx: None,
            sub_pick_rx: None,
            last_dev_refresh: Instant::now(),
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>, is_err: bool) {
        self.toast_msg = Some((msg.into(), is_err, Instant::now() + Duration::from_secs(4)));
    }

    fn commit_settings(&mut self, persist: bool) {
        self.settings = self.store.save(self.settings.clone(), persist);
        self.router.update_settings(self.settings.clone());
        if persist {
            self.save_dirty_at = None;
            self.save_status = "All changes saved".to_string();
        } else {
            self.save_dirty_at = Some(Instant::now() + Duration::from_millis(380));
            self.save_status = "Updating...".to_string();
        }
    }

    fn switch_tab(&mut self, tab: NavTab, ctx: &egui::Context) {
        self.active_tab = tab;
        match tab {
            NavTab::Listen => self.router.set_mode("live"),
            NavTab::RoutingMedia => self.router.set_mode("media"),
            NavTab::TestSync => self.router.set_mode("test"),
            // Technical config tabs keep the active audio playback mode running uninterrupted
            NavTab::SpeakersSync | NavTab::TuningEq => {}
        }
        if tab != NavTab::RoutingMedia && self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
    }

    fn poll_async(&mut self) {
        self.telemetry = self.router.get_telemetry();
        self.master_mute = self.router.master_mute();
        if self.telemetry.media.loaded {
            self.media_vol = self.telemetry.media.volume as f32;
            self.av_offset_ms = self.telemetry.media.av_offset_ms as f32;
        }

        // Peak-hold tracking for smoother studio meters
        let vals = [
            if self.master_mute || self.settings.mute_external { 0.0 } else { self.telemetry.ext_left },
            if self.master_mute || self.settings.mute_external { 0.0 } else { self.telemetry.ext_right },
            if self.master_mute || self.settings.mute_laptop { 0.0 } else { self.telemetry.lap_left.max(self.telemetry.lap_right) },
            if self.master_mute || self.settings.mute_rear || !self.settings.enable_rear { 0.0 } else { self.telemetry.rear_left },
            if self.master_mute || self.settings.mute_rear_right || !self.settings.enable_rear { 0.0 } else { self.telemetry.rear_right },
            if self.master_mute || self.settings.mute_woofer || !self.settings.enable_woofer { 0.0 } else { self.telemetry.woofer_level },
        ];
        for i in 0..6 {
            if vals[i] >= self.meter_peaks[i] {
                self.meter_peaks[i] = vals[i];
                self.meter_peak_hold_ticks[i] = 18;
            } else if self.meter_peak_hold_ticks[i] > 0 {
                self.meter_peak_hold_ticks[i] -= 1;
            } else {
                self.meter_peaks[i] *= 0.90;
            }
        }

        if let Some(deadline) = self.save_dirty_at {
            if Instant::now() >= deadline {
                self.commit_settings(true);
            }
        }

        if self.last_dev_refresh.elapsed() >= Duration::from_secs(4) {
            self.devices = self.router.refresh_devices();
            self.last_dev_refresh = Instant::now();
        }

        if let Some(ref rx) = self.media_pick_rx {
            if let Ok(path) = rx.try_recv() {
                self.media_pick_rx = None;
                if !path.is_empty() {
                    let ms = self.router.load_media(&path);
                    self.active_tab = NavTab::RoutingMedia;
                    self.router.set_mode("media");
                    if ms.loaded {
                        self.show_toast(
                            format!("Loaded {} ({})", ms.file_name, ms.channel_layout),
                            false,
                        );
                    } else if !ms.error.is_empty() {
                        self.show_toast(ms.error, true);
                    }
                }
            }
        }

        if let Some(ref rx) = self.sub_pick_rx {
            if let Ok(path) = rx.try_recv() {
                self.sub_pick_rx = None;
                if !path.is_empty() {
                    self.router.set_external_subtitle(&path);
                    let name = Path::new(&path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("subtitles");
                    self.show_toast(format!("Loaded subtitles: {name}"), false);
                }
            }
        }

        if let Some((_, _, exp)) = self.toast_msg {
            if Instant::now() >= exp {
                self.toast_msg = None;
            }
        }
        if let Some(exp) = self.confirm_reset_until {
            if Instant::now() >= exp {
                self.confirm_reset_until = None;
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        ctx.input(|inp| {
            if self.active_tab == NavTab::RoutingMedia && self.telemetry.media.loaded {
                if inp.key_pressed(egui::Key::Space) {
                    let act = if self.telemetry.media.playing { "pause" } else { "play" };
                    self.router.control_media(act, 0.0);
                    return;
                } else if inp.key_pressed(egui::Key::ArrowLeft) {
                    let tgt = (self.telemetry.media.position_sec - 10.0).max(0.0);
                    self.router.control_media("seek", tgt);
                } else if inp.key_pressed(egui::Key::ArrowRight) {
                    let dur = self.telemetry.media.duration_sec.max(0.0);
                    let tgt = (self.telemetry.media.position_sec + 10.0).min(dur);
                    self.router.control_media("seek", tgt);
                } else if inp.key_pressed(egui::Key::F) {
                    self.fullscreen = !self.fullscreen;
                    ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
                } else if inp.key_pressed(egui::Key::Escape) && self.fullscreen {
                    self.fullscreen = false;
                    ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
                }
            } else if inp.key_pressed(egui::Key::Space) && ctx.memory(|m| m.focused().is_none()) {
                if self.telemetry.running {
                    self.router.stop();
                } else {
                    self.router.start();
                }
            }
            if inp.key_pressed(egui::Key::M) && ctx.memory(|m| m.focused().is_none()) {
                self.router.set_master_mute(!self.master_mute);
            }
        });
    }

    fn render_top_bar(&mut self, ui: &mut Ui) {
        Frame::none()
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(16.0, 9.0))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Left: Brand Logo + Title
                    paint_icon(ui, VectorIcon::WaveLogo, Vec2::new(20.0, 20.0), ACCENT_CYAN);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("CenterStage Audio")
                            .size(16.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(16.0);

                    // Center: Focused Segmented Navigation Tabs (progressive disclosure)
                    let tabs: &[(NavTab, VectorIcon, &str)] = if self.show_advanced {
                        &[
                            (NavTab::Listen, VectorIcon::Listen, "Listen"),
                            (NavTab::SpeakersSync, VectorIcon::Speakers, "Speakers & Sync"),
                            (NavTab::TuningEq, VectorIcon::Sliders, "Tuning & EQ"),
                            (NavTab::RoutingMedia, VectorIcon::Movie, "Routing & 5.1"),
                            (NavTab::TestSync, VectorIcon::Test, "Test & Sync"),
                        ]
                    } else {
                        &[
                            (NavTab::Listen, VectorIcon::Listen, "Listen"),
                            (NavTab::RoutingMedia, VectorIcon::Movie, "5.1 / Media"),
                            (NavTab::TestSync, VectorIcon::Test, "Test & Sync"),
                        ]
                    };

                    Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(3.0))
                        .rounding(Rounding::same(9.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                for &(tab, icon, label) in tabs {
                                    let active = self.active_tab == tab;
                                    if nav_pill_button(ui, icon, label, active) {
                                        self.switch_tab(tab, ui.ctx());
                                    }
                                }
                            });
                        });

                    // Right: Advanced toggle, connection dot + latency, Mute All, Pause
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let pause_lbl = if self.telemetry.running { "Pause" } else { "Resume" };
                        let pause_icon = if self.telemetry.running {
                            VectorIcon::Pause
                        } else {
                            VectorIcon::Play
                        };
                        if action_button(
                            ui,
                            Some(pause_icon),
                            pause_lbl,
                            !self.telemetry.running,
                            ACCENT_CYAN,
                            "Space to toggle Pause / Resume engine",
                        ) {
                            if self.telemetry.running {
                                self.router.stop();
                            } else {
                                self.router.start();
                            }
                        }

                        let mute_icon = if self.master_mute {
                            VectorIcon::Mute
                        } else {
                            VectorIcon::Unmute
                        };
                        if danger_toggle_button(
                            ui,
                            mute_icon,
                            if self.master_mute { "Unmute All" } else { "Mute All" },
                            self.master_mute,
                            "Mute or unmute all connected speakers (shortcut: M)",
                        ) {
                            self.router.set_master_mute(!self.master_mute);
                        }

                        // Compact status dot + latency + honest connected count badge
                        let conn_count = connected_physical_count(&self.telemetry, &self.settings);
                        let dot_col = if !self.telemetry.running {
                            TEXT_DIM
                        } else if self.telemetry.feedback_blocked || !self.telemetry.error.is_empty()
                        {
                            STATUS_RED
                        } else if self.telemetry.signal_detected {
                            ACCENT_CYAN
                        } else {
                            ACCENT_AMBER
                        };
                        let status_tip = format!(
                            "Status: {}\nConnected Audio Devices: {}\nSample Rate: {} Hz\nActive Sync Latency: {:.1} ms",
                            self.telemetry.status,
                            conn_count,
                            self.telemetry.sample_rate,
                            self.telemetry.estimated_latency_ms
                        );
                        Frame::none()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                            .inner_margin(Margin::symmetric(10.0, 5.0))
                            .rounding(Rounding::same(8.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (dot_r, _) =
                                        ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                                    ui.painter().circle_filled(dot_r.center(), 4.0_f32, dot_col);
                                    ui.label(
                                        RichText::new(format!(
                                            "{:.1} ms | {} connected",
                                            self.telemetry.estimated_latency_ms,
                                            conn_count
                                        ))
                                        .size(12.0)
                                        .family(FontFamily::Monospace)
                                        .color(TEXT_PRIMARY),
                                    );
                                });
                            })
                            .response
                            .on_hover_text(status_tip);

                        // Subtle Advanced Controls toggle button
                        if action_button(
                            ui,
                            Some(VectorIcon::Sliders),
                            if self.show_advanced { "Simple View" } else { "Advanced Controls" },
                            self.show_advanced,
                            ACCENT_AMBER,
                            "Show or hide advanced Speakers, EQ, and Matrix tabs",
                        ) {
                            self.show_advanced = !self.show_advanced;
                            if !self.show_advanced
                                && matches!(
                                    self.active_tab,
                                    NavTab::SpeakersSync | NavTab::TuningEq
                                )
                            {
                                self.active_tab = NavTab::Listen;
                            }
                        }
                    });
                });
            });
    }

    fn render_warning_banner(&mut self, ui: &mut Ui) {
        let msg = if !self.telemetry.warning.is_empty() {
            self.telemetry.warning.clone()
        } else {
            self.telemetry.error.clone()
        };
        if !self.telemetry.feedback_blocked && msg.is_empty() {
            return;
        }
        Frame::none()
            .fill(Color32::from_rgb(46, 31, 14))
            .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
            .inner_margin(Margin::symmetric(14.0, 8.0))
            .rounding(Rounding::same(10.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    paint_icon(ui, VectorIcon::Warning, Vec2::new(16.0, 16.0), ACCENT_AMBER);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(msg)
                            .size(12.5)
                            .color(Color32::from_rgb(254, 240, 199)),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if action_button(
                            ui,
                            None,
                            "Auto-Fix",
                            false,
                            ACCENT_AMBER,
                            "Reset speaker selections back to automatic detection",
                        ) {
                            self.settings.capture_device_id.clear();
                            self.settings.external_device_id.clear();
                            self.settings.center_device_id.clear();
                            self.settings.rear_device_id.clear();
                            self.settings.rear_right_device_id.clear();
                            self.settings.woofer_device_id.clear();
                            self.commit_settings(true);
                            self.show_toast("Reset device routing to Auto", false);
                        }
                        if action_button(
                            ui,
                            Some(VectorIcon::Unmute),
                            "Unmute Windows",
                            false,
                            ACCENT_AMBER,
                            "Unmute Windows mixer and raise quiet output speakers to 80%",
                        ) {
                            let ids: Vec<String> = self
                                .devices
                                .iter()
                                .filter(|d| d.flow == "render")
                                .map(|d| d.id.clone())
                                .collect();
                            let cnt = unmute_render_endpoints(&ids, 80);
                            self.devices = self.router.refresh_devices();
                            self.show_toast(
                                format!("Updated Windows volume on {cnt} speaker(s)"),
                                false,
                            );
                        }
                    });
                });
            });
        ui.add_space(10.0);
    }

    // -------------------------------------------------------------------------
    // TAB 1: LISTEN (Default Zero-Scroll Dynamic Home View)
    // -------------------------------------------------------------------------
    fn render_listen_tab(&mut self, ui: &mut Ui) {
        let slots = collect_connected_speaker_slots(&self.telemetry, &self.settings);
        let meters = collect_active_meter_rows(&self.telemetry, &self.settings);
        let any_bt = any_bt_connected(&self.telemetry, &self.settings, &self.devices);
        let two_rows = slots.len() >= 4;

        // Top Hero Row: Left = Dynamic Spatial Speaker Stage (65%), Right = Dynamic Live Levels (35%)
        let avail_w = ui.available_width();
        let avail_h = ui.available_height();
        let gap = 12.0_f32;
        let stage_w = ((avail_w - gap) * 0.65).max(440.0);
        let meter_w = (avail_w - gap - stage_w).max(240.0);
        let hero_h = if two_rows {
            (avail_h - 154.0).clamp(260.0, 330.0)
        } else {
            (avail_h - 154.0).clamp(235.0, 300.0)
        };

        ui.add_space(2.0);
        ui.horizontal_top(|ui| {
            // Dynamic Interactive Speaker Stage Card
            ui.allocate_ui_with_layout(Vec2::new(stage_w, hero_h), Layout::top_down(Align::LEFT), |ui| {
                studio_card(ui, |ui| {
                    ui.set_min_height((hero_h - 24.0).max(210.0));
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Speaker Stage")
                                .size(14.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new("Active connected speakers only")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let live_badge = match self.telemetry.mode.as_str() {
                                "media" => "5.1 Split Active",
                                "test" => "Tester Active",
                                _ => "Live Center-Fill",
                            };
                            Frame::none()
                                .fill(BG_WELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                .inner_margin(Margin::symmetric(8.0, 3.0))
                                .rounding(Rounding::same(6.0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(live_badge).size(11.0).color(ACCENT_CYAN));
                                });

                            // Single subtle Refresh icon button in Speaker Stage header
                            if icon_only_button(
                                ui,
                                VectorIcon::Refresh,
                                "Scan for newly connected speakers",
                                ACCENT_CYAN,
                            ) {
                                self.devices = self.router.refresh_devices();
                                self.show_toast(
                                    format!("Scanned audio devices ({} found)", self.devices.len()),
                                    false,
                                );
                            }
                        });
                    });
                    ui.add_space(if two_rows { 4.0 } else { 12.0 });

                    self.render_interactive_speaker_stage(ui, &slots);
                });
            });

            ui.add_space(gap);

            // Dynamic Live Levels Card
            ui.allocate_ui_with_layout(Vec2::new(meter_w, hero_h), Layout::top_down(Align::LEFT), |ui| {
                studio_card(ui, |ui| {
                    ui.set_min_height((hero_h - 24.0).max(210.0));
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Live Levels")
                                .size(14.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if !self.telemetry.signal_detected {
                                ui.label(
                                    RichText::new("No audio playing")
                                        .size(11.5)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!(
                                        "Center {:.0}%",
                                        self.telemetry.center_activity * 100.0
                                    ))
                                    .size(11.5)
                                    .color(ACCENT_AMBER),
                                );
                            }
                        });
                    });
                    ui.add_space(6.0);

                    meter_scale_ticks(ui);
                    ui.add_space(4.0);

                    let row_gap = match meters.len() {
                        0..=3 => 12.0,
                        4 => 7.0,
                        _ => 2.5,
                    };
                    if meters.is_empty() {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("No active speakers connected")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    } else {
                        for (idx, m) in meters.iter().enumerate() {
                            let (lin, clipping, muted) = meter_telemetry_values(&self.telemetry, &self.settings, self.master_mute, m.slot);
                            meter_row(
                                ui,
                                &m.label,
                                lin,
                                self.meter_peaks[m.peak_idx],
                                if m.is_center_accent { ACCENT_AMBER } else { ACCENT_CYAN },
                                clipping,
                                muted,
                            );
                            if idx + 1 < meters.len() {
                                ui.add_space(row_gap);
                            }
                        }
                    }

                    ui.add_space(10.0);
                    // Clean Input activity strip: active channels bright, unused subtly dimmed
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Input").size(10.5).color(TEXT_MUTED));
                        let src_names = ["FL", "FR", "FC", "LFE", "SL", "SR"];
                        let src_used = [
                            !self.telemetry.active_external_id.is_empty(),
                            !self.telemetry.active_external_id.is_empty(),
                            !self.telemetry.active_center_id.is_empty(),
                            self.settings.enable_woofer && !self.telemetry.active_woofer_id.is_empty(),
                            self.settings.enable_rear && !self.telemetry.active_rear_id.is_empty(),
                            self.settings.enable_rear && !self.telemetry.active_rear_right_id.is_empty(),
                        ];
                        for i in 0..6 {
                            let v = self.telemetry.source_levels.get(i).copied().unwrap_or(0.0);
                            let active_ch = src_used[i] || v > 0.005;
                            let pct = (v.max(0.0).sqrt() * 1.15).clamp(0.0, 1.0) as f32;
                            let col = if i == 2 { ACCENT_AMBER } else { ACCENT_CYAN };
                            ui.label(
                                RichText::new(src_names[i])
                                    .size(10.0)
                                    .color(if active_ch { TEXT_MUTED } else { TEXT_DIM }),
                            );
                            let (r, _) =
                                ui.allocate_exact_size(Vec2::new(20.0, 5.0), Sense::hover());
                            ui.painter().rect_filled(r, Rounding::same(2.5), BG_WELL);
                            if pct > 0.005 {
                                let f = Rect::from_min_size(
                                    r.min,
                                    Vec2::new(r.width() * pct, r.height()),
                                );
                                ui.painter().rect_filled(f, Rounding::same(2.5), col);
                            }
                        }
                    });

                    if self.show_advanced {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "Buffer {:.1} ms  |  BT Drift {:+.0} ppm",
                                self.telemetry.buffer_fill_ms, self.telemetry.drift_ppm
                            ))
                            .size(11.0)
                            .color(TEXT_MUTED),
                        );
                    }
                });
            });
        });

        ui.add_space(6.0);

        // Essential Quick Controls Row (all 4 cards strictly equal height & aligned baseline!)
        let mut live_dirty = false;
        let mut persist_dirty = false;
        let card_h = 98.0_f32;

        ui.columns(4, |cols| {
            // Card 1: Center Focus (Hero Slider)
            studio_card(&mut cols[0], |ui| {
                ui.set_min_height(card_h);
                ui.set_max_height(card_h);
                ui.label(
                    RichText::new("Center Dialogue")
                        .size(13.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("Isolate speech to your IdeaPad")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);

                let mut focus_pct = (self.settings.center_focus * 100.0) as f32;
                let (c, s) = studio_slider(
                    ui,
                    "quick_center_focus",
                    "Center Focus",
                    &mut focus_pct,
                    0.0..=100.0,
                    65.0,
                    ACCENT_AMBER,
                    "Higher focus keeps side music on HP speakers and pushes dialogue cleanly to your laptop.",
                    |v| format!("{:.0}%", v),
                );
                if c {
                    self.settings.center_focus = (focus_pct / 100.0) as f64;
                    live_dirty = true;
                }
                if s {
                    persist_dirty = true;
                }
            });

            // Card 2: Vocal Clarity EQ (Toggle + Natural / Clear / Strong)
            studio_card(&mut cols[1], |ui| {
                ui.set_min_height(card_h);
                ui.set_max_height(card_h);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Vocal Clarity EQ")
                            .size(13.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(
                            ui,
                            "quick_eq_sw",
                            &mut self.settings.laptop_eq.enabled,
                            ACCENT_CYAN,
                            "Filter muddy bass away from your laptop speakers and boost clear speech",
                        ) {
                            persist_dirty = true;
                        }
                    });
                });
                ui.label(
                    RichText::new("Speech crispness on IdeaPad")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                let clarity_level = if self.settings.laptop_eq.presence_gain_db <= 1.25 {
                    0
                } else if self.settings.laptop_eq.presence_gain_db <= 3.25 {
                    1
                } else {
                    2
                };
                ui.add_enabled_ui(self.settings.laptop_eq.enabled, |ui| {
                    segmented_3(
                        ui,
                        ["Natural", "Clear", "Strong"],
                        clarity_level,
                        ACCENT_AMBER,
                        |idx| {
                            self.settings.laptop_eq.enabled = true;
                            match idx {
                                0 => {
                                    self.settings.laptop_eq.high_pass_hz = 135.0;
                                    self.settings.laptop_eq.presence_gain_db = 0.8;
                                    self.settings.laptop_eq.presence_freq_hz = 2300.0;
                                }
                                1 => {
                                    self.settings.laptop_eq.high_pass_hz = 165.0;
                                    self.settings.laptop_eq.presence_gain_db = 2.0;
                                    self.settings.laptop_eq.presence_freq_hz = 2500.0;
                                }
                                _ => {
                                    self.settings.laptop_eq.high_pass_hz = 195.0;
                                    self.settings.laptop_eq.presence_gain_db = 4.2;
                                    self.settings.laptop_eq.presence_freq_hz = 2700.0;
                                }
                            }
                            persist_dirty = true;
                        },
                    );
                });
            });

            // Card 3: Sync Preset (Adapts subtitle cleanly for Wired vs Bluetooth!)
            studio_card(&mut cols[2], |ui| {
                ui.set_min_height(card_h);
                ui.set_max_height(card_h);
                ui.label(
                    RichText::new("Sync Preset")
                        .size(13.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(if any_bt {
                        "Lip-sync vs Bluetooth stability"
                    } else {
                        "Low-latency wired sync"
                    })
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                let cur_lat = match self.settings.latency_mode.as_str() {
                    "low" | "ultra" => 0,
                    "smooth" | "safe" => 2,
                    _ => 1,
                };
                segmented_3(
                    ui,
                    ["Low", "Balanced", "Smooth"],
                    cur_lat,
                    ACCENT_CYAN,
                    |idx| {
                        self.settings.latency_mode = match idx {
                            0 => "low".to_string(),
                            2 => "smooth".to_string(),
                            _ => "balanced".to_string(),
                        };
                        persist_dirty = true;
                    },
                );
            });

            // Card 4: Quick Listening Presets
            studio_card(&mut cols[3], |ui| {
                ui.set_min_height(card_h);
                ui.set_max_height(card_h);
                ui.label(
                    RichText::new("Listening Mode")
                        .size(13.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("One-click balanced tuning")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                let quick_mode = if self.settings.external_gain_db <= -3.0 {
                    2 // Late Night
                } else if self.settings.center_bleed_ext >= 0.15 || self.settings.center_focus <= 0.50 {
                    1 // Music
                } else {
                    0 // Movies
                };
                segmented_3(
                    ui,
                    ["Movies", "Music", "Late Night"],
                    quick_mode,
                    ACCENT_CYAN,
                    |idx| {
                        match idx {
                            0 => {
                                self.settings.center_algorithm = "stft_center".to_string();
                                self.settings.center_focus = 0.65;
                                self.settings.center_gain_db = 1.5;
                                self.settings.external_gain_db = 0.0;
                                self.settings.center_bleed_ext = 0.0;
                                self.settings.matrix.ext_left.fc = 0.0;
                                self.settings.matrix.ext_right.fc = 0.0;
                                self.settings.laptop_eq.enabled = true;
                                self.settings.laptop_eq.high_pass_hz = 165.0;
                                self.settings.laptop_eq.presence_gain_db = 2.0;
                                self.show_toast("Applied Movies / Dialogue tuning", false);
                            }
                            1 => {
                                self.settings.center_algorithm = "stft_center".to_string();
                                self.settings.center_focus = 0.42;
                                self.settings.center_gain_db = 0.0;
                                self.settings.external_gain_db = 0.0;
                                self.settings.center_bleed_ext = 0.25;
                                self.settings.matrix.ext_left.fc = 0.25;
                                self.settings.matrix.ext_right.fc = 0.25;
                                self.settings.laptop_eq.enabled = true;
                                self.settings.laptop_eq.high_pass_hz = 135.0;
                                self.settings.laptop_eq.presence_gain_db = 0.8;
                                self.show_toast("Applied Music blend tuning", false);
                            }
                            _ => {
                                self.settings.center_algorithm = "stft_center".to_string();
                                self.settings.center_focus = 0.78;
                                self.settings.center_gain_db = 2.5;
                                self.settings.external_gain_db = -4.5;
                                self.settings.center_bleed_ext = 0.0;
                                self.settings.matrix.ext_left.fc = 0.0;
                                self.settings.matrix.ext_right.fc = 0.0;
                                self.settings.soft_limiter = true;
                                self.settings.laptop_eq.enabled = true;
                                self.settings.laptop_eq.high_pass_hz = 185.0;
                                self.settings.laptop_eq.presence_gain_db = 3.5;
                                self.show_toast("Applied Late Night quiet clarity tuning", false);
                            }
                        }
                        persist_dirty = true;
                    },
                );
            });
        });

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
    }

    fn render_interactive_speaker_stage(&mut self, ui: &mut Ui, slots: &[SelectedSpeaker]) {
        let mut live_dirty = false;
        let mut persist_dirty = false;

        match slots.len() {
            0 => {
                Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::same(18.0))
                    .rounding(Rounding::same(10.0))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("No active speakers connected")
                                    .size(14.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("Plug in HP speakers or power on a Bluetooth speaker, then click Refresh.")
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(16.0);
                        });
                    });
            }
            1..=3 => {
                // Single balanced horizontal row with zero dead upper space
                let n = slots.len();
                ui.columns(n, |cols| {
                    for (i, &slot) in slots.iter().enumerate() {
                        let (l, p) = self.render_speaker_slot_card(&mut cols[i], slot, false);
                        live_dirty |= l;
                        persist_dirty |= p;
                    }
                });
                ui.add_space(10.0);
                paint_pan_and_spectrum_strip(
                    ui,
                    &self.telemetry,
                    self.master_mute || self.settings.mute_laptop,
                );
            }
            _ => {
                // 4-6 connected: Spatial two-row layout - active surround/sub on top, front L/C/R aligned on bottom
                let top_slots: Vec<SelectedSpeaker> = slots
                    .iter()
                    .copied()
                    .filter(|s| matches!(s, SelectedSpeaker::RearLeft | SelectedSpeaker::Woofer | SelectedSpeaker::RearRight))
                    .collect();
                let front_slots: Vec<SelectedSpeaker> = slots
                    .iter()
                    .copied()
                    .filter(|s| matches!(s, SelectedSpeaker::ExtLeft | SelectedSpeaker::Center | SelectedSpeaker::ExtRight))
                    .collect();

                if !top_slots.is_empty() {
                    ui.columns(top_slots.len(), |cols| {
                        for (i, &slot) in top_slots.iter().enumerate() {
                            let (l, p) = self.render_speaker_slot_card(&mut cols[i], slot, true);
                            live_dirty |= l;
                            persist_dirty |= p;
                        }
                    });
                    ui.add_space(5.0);
                }

                paint_pan_and_spectrum_strip(
                    ui,
                    &self.telemetry,
                    self.master_mute || self.settings.mute_laptop,
                );

                if !front_slots.is_empty() {
                    ui.add_space(5.0);
                    ui.columns(front_slots.len(), |cols| {
                        for (i, &slot) in front_slots.iter().enumerate() {
                            let (l, p) = self.render_speaker_slot_card(&mut cols[i], slot, true);
                            live_dirty |= l;
                            persist_dirty |= p;
                        }
                    });
                }
            }
        }

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
    }

    fn render_speaker_slot_card(
        &mut self,
        ui: &mut Ui,
        slot: SelectedSpeaker,
        compact: bool,
    ) -> (bool, bool) {
        let selected = self.selected_speaker == slot;
        let master_mute = self.master_mute;
        let clicked_card;

        let (live, persist) = match slot {
            SelectedSpeaker::ExtLeft => {
                let title = short_device_label(&self.telemetry.external_device_name, "HP External");
                let full_name = self.telemetry.external_device_name.clone();
                let level = self.telemetry.ext_left;
                let (l, p, ck) = connected_speaker_card(
                    ui,
                    "spk_ext_l",
                    &title,
                    "Front Left",
                    &full_name,
                    master_mute || self.settings.mute_external,
                    level,
                    &mut self.settings.external_gain_db,
                    -24.0..=12.0,
                    0.0,
                    ACCENT_CYAN,
                    selected,
                    compact,
                    &mut self.settings.mute_external,
                );
                clicked_card = ck;
                (l, p)
            }
            SelectedSpeaker::ExtRight => {
                let title = short_device_label(&self.telemetry.external_device_name, "HP External");
                let full_name = self.telemetry.external_device_name.clone();
                let level = self.telemetry.ext_right;
                let (l, p, ck) = connected_speaker_card(
                    ui,
                    "spk_ext_r",
                    &title,
                    "Front Right",
                    &full_name,
                    master_mute || self.settings.mute_external,
                    level,
                    &mut self.settings.external_gain_db,
                    -24.0..=12.0,
                    0.0,
                    ACCENT_CYAN,
                    selected,
                    compact,
                    &mut self.settings.mute_external,
                );
                clicked_card = ck;
                (l, p)
            }
            SelectedSpeaker::Center => {
                let title = short_device_label(&self.telemetry.center_device_name, "IdeaPad Speakers");
                let full_name = self.telemetry.center_device_name.clone();
                let level = self.telemetry.lap_left.max(self.telemetry.lap_right);
                let (l, p, ck) = connected_speaker_card(
                    ui,
                    "spk_center",
                    &title,
                    "Center",
                    &full_name,
                    master_mute || self.settings.mute_laptop,
                    level,
                    &mut self.settings.center_gain_db,
                    -24.0..=12.0,
                    1.5,
                    ACCENT_AMBER,
                    selected,
                    compact,
                    &mut self.settings.mute_laptop,
                );
                clicked_card = ck;
                (l, p)
            }
            SelectedSpeaker::RearLeft => {
                let title = short_device_label(&self.telemetry.rear_device_name, "Bluetooth Rear L");
                let full_name = self.telemetry.rear_device_name.clone();
                let level = self.telemetry.rear_left;
                let (l, p, ck) = connected_speaker_card(
                    ui,
                    "spk_rear_l",
                    &title,
                    "Rear Left",
                    &full_name,
                    master_mute || self.settings.mute_rear,
                    level,
                    &mut self.settings.rear_gain_db,
                    -24.0..=15.0,
                    4.0,
                    ACCENT_CYAN,
                    selected,
                    compact,
                    &mut self.settings.mute_rear,
                );
                clicked_card = ck;
                (l, p)
            }
            SelectedSpeaker::RearRight => {
                let title = short_device_label(&self.telemetry.rear_right_device_name, "Bluetooth Rear R");
                let full_name = self.telemetry.rear_right_device_name.clone();
                let level = self.telemetry.rear_right;
                let (l, p, ck) = connected_speaker_card(
                    ui,
                    "spk_rear_r",
                    &title,
                    "Rear Right",
                    &full_name,
                    master_mute || self.settings.mute_rear_right,
                    level,
                    &mut self.settings.rear_right_gain_db,
                    -24.0..=15.0,
                    4.5,
                    ACCENT_CYAN,
                    selected,
                    compact,
                    &mut self.settings.mute_rear_right,
                );
                clicked_card = ck;
                (l, p)
            }
            SelectedSpeaker::Woofer => {
                let title = short_device_label(&self.telemetry.woofer_device_name, "Subwoofer");
                let full_name = self.telemetry.woofer_device_name.clone();
                let level = self.telemetry.woofer_level;
                let (l, p, ck) = connected_speaker_card(
                    ui,
                    "spk_woofer",
                    &title,
                    "Sub / Woofer",
                    &full_name,
                    master_mute || self.settings.mute_woofer,
                    level,
                    &mut self.settings.woofer_gain_db,
                    -24.0..=15.0,
                    5.5,
                    ACCENT_CYAN,
                    selected,
                    compact,
                    &mut self.settings.mute_woofer,
                );
                clicked_card = ck;
                (l, p)
            }
        };

        if clicked_card {
            self.selected_speaker = slot;
        }
        (live, persist)
    }

    // -------------------------------------------------------------------------
    // TAB 2: SPEAKERS & SYNC
    // -------------------------------------------------------------------------
    fn render_speakers_sync_tab(&mut self, ui: &mut Ui) {
        let mut live_dirty = false;
        let mut persist_dirty = false;

        ui.columns(2, |cols| {
            // Column 1: Device Routing
            studio_card(&mut cols[0], |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Speaker Assignments")
                            .size(15.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if action_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Refresh",
                            false,
                            ACCENT_CYAN,
                            "Rescan Windows audio endpoints",
                        ) {
                            self.devices = self.router.refresh_devices();
                            self.show_toast(
                                format!("Refreshed devices ({} found)", self.devices.len()),
                                false,
                            );
                        }
                        if action_button(
                            ui,
                            Some(VectorIcon::Swap),
                            "Swap HP <-> Lap",
                            false,
                            ACCENT_CYAN,
                            "Swap External Left/Right and Laptop Center outputs",
                        ) {
                            std::mem::swap(
                                &mut self.settings.external_device_id,
                                &mut self.settings.center_device_id,
                            );
                            persist_dirty = true;
                        }
                    });
                });
                ui.label(
                    RichText::new("Choose which physical device handles each speaker role")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(12.0);

                persist_dirty |= device_combo(
                    ui,
                    "dev_ext",
                    "HP External (L/R)",
                    &mut self.settings.external_device_id,
                    &self.devices,
                    "render",
                    "Auto (Realtek Headphones / HP)",
                );
                persist_dirty |= device_combo(
                    ui,
                    "dev_lap",
                    "IdeaPad Front (Center)",
                    &mut self.settings.center_device_id,
                    &self.devices,
                    "render",
                    "Auto (Realtek Laptop Speakers)",
                );
                persist_dirty |= device_combo(
                    ui,
                    "dev_cap",
                    "Live Audio Capture",
                    &mut self.settings.capture_device_id,
                    &self.devices,
                    "capture",
                    "Auto (Loopback from HP External)",
                );

                // Collapsible Saved / Optional Surround & Disconnected Devices section (collapsed by default)
                ui.add_space(4.0);
                let rear_l_live = !self.telemetry.active_rear_id.is_empty();
                let rear_r_live = !self.telemetry.active_rear_right_id.is_empty();
                let w_live = !self.telemetry.active_woofer_id.is_empty();
                let dis_count = (!rear_l_live as usize) + (!rear_r_live as usize) + (!w_live as usize);
                let dis_lbl = if self.show_disconnected_saved {
                    format!("Hide Surround & Saved Roles ({dis_count} standby)")
                } else {
                    format!("Disconnected / Saved Devices ({dis_count} standby)")
                };
                if action_button(
                    ui,
                    Some(VectorIcon::Speakers),
                    &dis_lbl,
                    self.show_disconnected_saved,
                    ACCENT_CYAN,
                    "Configure Bluetooth Rear Left/Right or Subwoofer device assignments",
                ) {
                    self.show_disconnected_saved = !self.show_disconnected_saved;
                }

                if self.show_disconnected_saved {
                    ui.add_space(8.0);
                    persist_dirty |= device_combo(
                        ui,
                        "dev_rear_l",
                        "Rear Left (BT)",
                        &mut self.settings.rear_device_id,
                        &self.devices,
                        "render",
                        "Auto (BT SPEAKER)",
                    );
                    persist_dirty |= device_combo(
                        ui,
                        "dev_rear_r",
                        "Rear Right (TR)",
                        &mut self.settings.rear_right_device_id,
                        &self.devices,
                        "render",
                        "Auto (TR-SP912)",
                    );
                    persist_dirty |= device_combo(
                        ui,
                        "dev_woofer",
                        "Woofer (X1 Sub)",
                        &mut self.settings.woofer_device_id,
                        &self.devices,
                        "render",
                        "Auto (2- X1 Cube)",
                    );
                }
            });

            // Column 2: Sync Timing + Surround & Sub
            cols[1].vertical(|ui| {
                studio_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Delay & Sync Timing")
                                .size(15.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Buffer {:.1} ms  |  BT Drift {:+.0} ppm",
                                    self.telemetry.buffer_fill_ms, self.telemetry.drift_ppm
                                ))
                                .size(11.5)
                                .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.add_space(10.0);

                    let (dl1, dp1) = studio_delay_row(
                        ui,
                        "delay_ext",
                        "HP External Delay",
                        &mut self.settings.external_delay_ms,
                        110.0,
                        ACCENT_CYAN,
                        "Delay wired HP speakers to align with Bluetooth rear speakers",
                    );
                    ui.add_space(8.0);
                    let (dl2, dp2) = studio_delay_row(
                        ui,
                        "delay_lap",
                        "IdeaPad Center Delay",
                        &mut self.settings.laptop_delay_ms,
                        110.0,
                        ACCENT_AMBER,
                        "Delay IdeaPad center speakers so voices match HP speakers cleanly",
                    );
                    live_dirty |= dl1 | dl2;
                    persist_dirty |= dp1 | dp2;

                    ui.add_space(12.0);
                    ui.label(RichText::new("Latency Profile").size(12.0).color(TEXT_MUTED));
                    ui.add_space(4.0);
                    let cur_lat = match self.settings.latency_mode.as_str() {
                        "low" | "ultra" => 0,
                        "smooth" | "safe" => 2,
                        _ => 1,
                    };
                    segmented_3(
                        ui,
                        ["Low Latency", "Balanced", "Smooth BT"],
                        cur_lat,
                        ACCENT_CYAN,
                        |idx| {
                            self.settings.latency_mode = match idx {
                                0 => "low".to_string(),
                                2 => "smooth".to_string(),
                                _ => "balanced".to_string(),
                            };
                            persist_dirty = true;
                        },
                    );
                });

                ui.add_space(16.0);

                // Rear Surround & X1 Sub Card (collapses/dims cleanly when disabled or standby)
                studio_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Rear Surround & X1 Subwoofer")
                                .size(14.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                    });
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        if toggle_switch(
                            ui,
                            "sw_en_rear",
                            &mut self.settings.enable_rear,
                            ACCENT_CYAN,
                            "Enable Bluetooth rear Left/Right surround channels",
                        ) {
                            persist_dirty = true;
                        }
                        ui.label(RichText::new("Enable Rear Surround").color(TEXT_PRIMARY));
                        ui.add_space(20.0);
                        if toggle_switch(
                            ui,
                            "sw_en_woof",
                            &mut self.settings.enable_woofer,
                            ACCENT_CYAN,
                            "Enable X1 dedicated low-frequency subwoofer output",
                        ) {
                            persist_dirty = true;
                        }
                        ui.label(RichText::new("Enable X1 Sub").color(TEXT_PRIMARY));
                    });

                    if self.settings.enable_rear {
                        ui.add_space(10.0);
                        let rear_ready = !self.telemetry.active_rear_id.is_empty()
                            || !self.telemetry.active_rear_right_id.is_empty();
                        if !rear_ready {
                            ui.label(
                                RichText::new("Rear Bluetooth speakers are on standby - missing surround sound is cleanly folded into HP L/R.")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            let mut rl = self.settings.rear_gain_db as f32;
                            let (c1, s1) = studio_slider(
                                ui,
                                "sl_rear_l",
                                "BT Rear Left Gain",
                                &mut rl,
                                -24.0..=15.0,
                                4.0,
                                ACCENT_CYAN,
                                "Output boost or trim for left rear surround speaker",
                                format_db,
                            );
                            if c1 { self.settings.rear_gain_db = rl as f64; live_dirty = true; }
                            if s1 { persist_dirty = true; }

                            ui.add_space(6.0);
                            let mut rr = self.settings.rear_right_gain_db as f32;
                            let (c2, s2) = studio_slider(
                                ui,
                                "sl_rear_r",
                                "TR Rear Right Gain",
                                &mut rr,
                                -24.0..=15.0,
                                4.5,
                                ACCENT_CYAN,
                                "Output boost or trim for right rear surround speaker",
                                format_db,
                            );
                            if c2 { self.settings.rear_right_gain_db = rr as f64; live_dirty = true; }
                            if s2 { persist_dirty = true; }
                        }
                    }

                    if self.settings.enable_woofer {
                        ui.add_space(10.0);
                        if self.telemetry.active_woofer_id.is_empty() {
                            ui.label(
                                RichText::new("X1 Sub is on standby - deep bass is cleanly blended into HP speakers.")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            let mut wg = self.settings.woofer_gain_db as f32;
                            let (c1, s1) = studio_slider(
                                ui,
                                "sl_woof_g",
                                "X1 Sub Gain",
                                &mut wg,
                                -24.0..=15.0,
                                5.5,
                                ACCENT_CYAN,
                                "Bass loudness level sent to X1 woofer",
                                format_db,
                            );
                            if c1 { self.settings.woofer_gain_db = wg as f64; live_dirty = true; }
                            if s1 { persist_dirty = true; }

                            ui.add_space(6.0);
                            let mut xo = self.settings.woofer_crossover_hz as f32;
                            let (c2, s2) = studio_slider(
                                ui,
                                "sl_woof_xo",
                                "X1 Crossover Frequency",
                                &mut xo,
                                60.0..=220.0,
                                175.0,
                                ACCENT_CYAN,
                                "Frequencies below this cutoff go to X1 subwoofer (higher adds warmer bass punch)",
                                |v| format!("{:.0} Hz", v),
                            );
                            if c2 { self.settings.woofer_crossover_hz = xo as f64; live_dirty = true; }
                            if s2 { persist_dirty = true; }
                        }
                    }
                });
            });
        });

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
    }

    // -------------------------------------------------------------------------
    // TAB 3: TUNING & EQ
    // -------------------------------------------------------------------------
    fn render_tuning_eq_tab(&mut self, ui: &mut Ui) {
        let mut live_dirty = false;
        let mut persist_dirty = false;

        ui.columns(2, |cols| {
            // Left: Center Channel Extractor
            studio_card(&mut cols[0], |ui| {
                ui.label(
                    RichText::new("Center Channel Extractor")
                        .size(15.0)
                        .strong()
                        .color(ACCENT_AMBER),
                );
                ui.label(
                    RichText::new("Fine-tune how speech is separated from stereo audio")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(12.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Extraction Method").size(12.5).color(TEXT_MUTED));
                    ui.add_space(8.0);
                    let alg_lbl = match self.settings.center_algorithm.as_str() {
                        "mid_side" | "classic_mid" => "Mid-Side Cancellation",
                        "gate_center" => "Adaptive Coherence Gate",
                        "mirror" => "Full Stereo Mirror",
                        _ => "Smart STFT Focus (Recommended)",
                    };
                    ComboBox::from_id_salt("alg_combo_adv")
                        .selected_text(alg_lbl)
                        .width(240.0)
                        .show_ui(ui, |ui| {
                            for (k, lbl) in [
                                ("stft_center", "Smart STFT Focus (Recommended)"),
                                ("classic_mid", "Mid-Side Cancellation"),
                                ("gate_center", "Adaptive Coherence Gate"),
                                ("mirror", "Full Stereo Mirror"),
                            ] {
                                if ui
                                    .selectable_label(self.settings.center_algorithm == k, lbl)
                                    .clicked()
                                {
                                    self.settings.center_algorithm = k.to_string();
                                    persist_dirty = true;
                                }
                            }
                        })
                        .response
                        .on_hover_text("STFT Focus isolates centered vocals cleanly by frequency bin");
                });
                ui.add_space(12.0);

                let mut focus_pct = (self.settings.center_focus * 100.0) as f32;
                let (c1, s1) = studio_slider(
                    ui,
                    "adv_focus",
                    "Center Isolation Focus",
                    &mut focus_pct,
                    0.0..=100.0,
                    65.0,
                    ACCENT_AMBER,
                    "STFT Focus: higher percentages keep side instruments off your laptop speaker",
                    |v| format!("{:.0}%", v),
                );
                if c1 { self.settings.center_focus = (focus_pct / 100.0) as f64; live_dirty = true; }
                if s1 { persist_dirty = true; }

                ui.add_space(8.0);
                let mut cg = self.settings.center_gain_db as f32;
                let (c2, s2) = studio_slider(
                    ui,
                    "adv_cgain",
                    "IdeaPad Center Gain",
                    &mut cg,
                    -24.0..=12.0,
                    1.5,
                    ACCENT_AMBER,
                    "Loudness adjustment for front IdeaPad center dialogue",
                    format_db,
                );
                if c2 { self.settings.center_gain_db = cg as f64; live_dirty = true; }
                if s2 { persist_dirty = true; }

                ui.add_space(8.0);
                let mut eg = self.settings.external_gain_db as f32;
                let (c3, s3) = studio_slider(
                    ui,
                    "adv_egain",
                    "HP External Gain",
                    &mut eg,
                    -24.0..=12.0,
                    0.0,
                    ACCENT_CYAN,
                    "Loudness trim for HP DHS-2111 left/right speakers",
                    format_db,
                );
                if c3 { self.settings.external_gain_db = eg as f64; live_dirty = true; }
                if s3 { persist_dirty = true; }

                ui.add_space(8.0);
                let mut bleed = (self.settings.center_bleed_ext * 100.0) as f32;
                let (c4, s4) = studio_slider(
                    ui,
                    "adv_bleed",
                    "Center -> HP Bleed",
                    &mut bleed,
                    0.0..=100.0,
                    0.0,
                    ACCENT_CYAN,
                    "Center -> HP Bleed: blends a portion of center dialogue into HP left/right for wider sound",
                    |v| format!("{:.0}%", v),
                );
                if c4 {
                    let b = (bleed / 100.0) as f64;
                    self.settings.center_bleed_ext = b;
                    self.settings.matrix.ext_left.fc = b;
                    self.settings.matrix.ext_right.fc = b;
                    live_dirty = true;
                }
                if s4 { persist_dirty = true; }

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if toggle_switch(
                        ui,
                        "sw_limiter",
                        &mut self.settings.soft_limiter,
                        ACCENT_CYAN,
                        "Protects speakers from sudden volume peaks and clipping distortion",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Clean Peak + Soft Limiter");
                    ui.add_space(16.0);
                    if toggle_switch(
                        ui,
                        "sw_phase",
                        &mut self.settings.invert_center_phase,
                        ACCENT_AMBER,
                        "Phase 180 deg: flips center polarity in case dialogue cancels out with external speakers",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Invert Center Phase (180 deg)");
                });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if toggle_switch(
                        ui,
                        "sw_swap_ext",
                        &mut self.settings.swap_external_lr,
                        ACCENT_CYAN,
                        "Flip HP Left and Right speaker cables digitally",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Swap HP L <-> R");
                    ui.add_space(16.0);
                    if toggle_switch(
                        ui,
                        "sw_swap_lap",
                        &mut self.settings.swap_laptop_lr,
                        ACCENT_AMBER,
                        "Flip IdeaPad internal Left and Right speaker polarity",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Swap IdeaPad L <-> R");
                });
            });

            // Right: Interactive Dialogue Clarity EQ
            studio_card(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Dialogue Clarity EQ")
                            .size(15.0)
                            .strong()
                            .color(ACCENT_AMBER),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(
                            ui,
                            "adv_eq_en",
                            &mut self.settings.laptop_eq.enabled,
                            ACCENT_CYAN,
                            "Enable tonal shaping on IdeaPad front center speakers",
                        ) {
                            persist_dirty = true;
                        }
                        ui.label(RichText::new("Enabled").size(12.0).color(TEXT_MUTED));
                    });
                });
                ui.label(
                    RichText::new("Drag nodes directly on the graph or fine-tune sliders below")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                let (eq_gl, eq_gp) = interactive_eq_graph(ui, &mut self.settings.laptop_eq);
                live_dirty |= eq_gl;
                persist_dirty |= eq_gp;

                ui.add_space(10.0);
                ui.add_enabled_ui(self.settings.laptop_eq.enabled, |ui| {
                    let mut hp = self.settings.laptop_eq.high_pass_hz as f32;
                    let (e1, p1) = studio_slider(
                        ui,
                        "eq_hp",
                        "High-Pass (Bass Cut)",
                        &mut hp,
                        40.0..=400.0,
                        165.0,
                        ACCENT_AMBER,
                        "Removes deep bass rumble from small laptop speakers so voices stay clean",
                        |v| format!("{:.0} Hz", v),
                    );
                    if e1 { self.settings.laptop_eq.high_pass_hz = hp as f64; live_dirty = true; }
                    if p1 { persist_dirty = true; }

                    ui.add_space(6.0);
                    let mut pg = self.settings.laptop_eq.presence_gain_db as f32;
                    let (e2, p2) = studio_slider(
                        ui,
                        "eq_pg",
                        "Vocal Presence Gain",
                        &mut pg,
                        -6.0..=9.0,
                        2.0,
                        ACCENT_AMBER,
                        "Boosts or cuts mid-range vocal clarity",
                        format_db,
                    );
                    if e2 { self.settings.laptop_eq.presence_gain_db = pg as f64; live_dirty = true; }
                    if p2 { persist_dirty = true; }

                    ui.add_space(6.0);
                    let mut pf = self.settings.laptop_eq.presence_freq_hz as f32;
                    let (e3, p3) = studio_slider(
                        ui,
                        "eq_pf",
                        "Presence Frequency",
                        &mut pf,
                        600.0..=6000.0,
                        2500.0,
                        ACCENT_AMBER,
                        "Center frequency where vocal clarity boost is focused",
                        |v| format!("{:.0} Hz", v),
                    );
                    if e3 { self.settings.laptop_eq.presence_freq_hz = pf as f64; live_dirty = true; }
                    if p3 { persist_dirty = true; }

                    ui.add_space(6.0);
                    let mut lp = self.settings.laptop_eq.low_pass_hz as f32;
                    let (e4, p4) = studio_slider(
                        ui,
                        "eq_lp",
                        "Low-Pass Ceiling",
                        &mut lp,
                        4000.0..=18000.0,
                        13500.0,
                        ACCENT_AMBER,
                        "Smooths sharp ultra-high hiss without dulling dialogue",
                        |v| format!("{:.0} Hz", v),
                    );
                    if e4 { self.settings.laptop_eq.low_pass_hz = lp as f64; live_dirty = true; }
                    if p4 { persist_dirty = true; }
                });
            });
        });

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
    }

    // -------------------------------------------------------------------------
    // TAB 4: ROUTING & 5.1 MEDIA PLAYER
    // -------------------------------------------------------------------------
    fn render_routing_media_tab(&mut self, ui: &mut Ui) {
        self.render_media_panel(ui);
        ui.add_space(16.0);
        self.render_matrix_card(ui);
    }

    fn render_media_panel(&mut self, ui: &mut Ui) {
        let ext_sub = self.router.get_external_subtitle_path();
        let ms = self.telemetry.media.clone();

        studio_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("5.1 / Media Cinema Player")
                        .size(15.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                if ms.channels >= 6 {
                    Frame::none()
                        .fill(Color32::from_rgb(48, 34, 12))
                        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
                        .inner_margin(Margin::symmetric(8.0, 2.0))
                        .rounding(Rounding::same(6.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(if ms.channels >= 8 { "7.1 DISCRETE" } else { "5.1 DISCRETE" })
                                    .size(11.0)
                                    .strong()
                                    .color(ACCENT_AMBER),
                            );
                        });
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button(
                        ui,
                        Some(VectorIcon::Movie),
                        "Open Movie / Audio",
                        ACCENT_CYAN,
                    ) && self.media_pick_rx.is_none()
                    {
                        let picker = Arc::clone(&self.open_media_fn);
                        let (tx, rx) = mpsc::channel();
                        self.media_pick_rx = Some(rx);
                        thread::spawn(move || {
                            let _ = tx.send(picker());
                        });
                    }
                    if action_button(
                        ui,
                        Some(VectorIcon::Play),
                        "Play 4.1 Test Video",
                        false,
                        ACCENT_AMBER,
                        "Play built-in discrete multi-speaker voice & subwoofer test movie",
                    ) {
                        self.load_builtin_test_video();
                    }
                });
            });

            ui.label(
                RichText::new(if ms.loaded {
                    format!(
                        "{}  |  {}  |  {} Hz  |  {}",
                        ms.file_name, ms.channel_layout, ms.sample_rate, ms.decoder_name
                    )
                } else {
                    "Play .mkv, .mp4, .mov, .avi, .ac3, .eac3, .dts, .flac, .wav, .mp3 with sample-locked discrete routing".to_string()
                })
                .size(12.0)
                .color(TEXT_MUTED),
            );
            if !ms.error.is_empty() {
                ui.label(RichText::new(format!("Error: {}", ms.error)).color(STATUS_RED));
            }

            if ms.loaded && ms.has_video {
                ui.add_space(8.0);
                let avail_w = ui.available_width();
                let max_h = if self.fullscreen {
                    (ui.available_height() - 96.0).max(240.0)
                } else {
                    340.0_f32.min(avail_w * 0.52)
                };
                let aspect = if ms.width > 0 && ms.height > 0 {
                    (ms.width as f32) / (ms.height as f32)
                } else {
                    16.0 / 9.0
                };
                let disp_w = (max_h * aspect).min(avail_w);
                let tex_size = Vec2::new(disp_w, max_h);

                let tex_id = self
                    .video_player
                    .sync(ui.ctx(), &ms, &ext_sub)
                    .map(|t| t.id());
                ui.vertical_centered(|ui| {
                    let (rect, resp) = ui.allocate_exact_size(tex_size, Sense::click());
                    ui.painter().rect_filled(rect, Rounding::same(8.0), Color32::BLACK);
                    if let Some(tid) = tex_id {
                        ui.painter().image(
                            tid,
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "Loading video stream...",
                            FontId::proportional(14.0),
                            TEXT_MUTED,
                        );
                    }

                    let sub_t = (ms.position_sec + ms.av_offset_ms / 1000.0).max(0.0);
                    if let Some(cue) = self.video_player.current_subtitle(sub_t) {
                        let center = Pos2::new(rect.center().x, rect.bottom() - 28.0);
                        let galley = ui.painter().layout(
                            cue.to_string(),
                            FontId::proportional(16.0),
                            Color32::WHITE,
                            rect.width() * 0.85,
                        );
                        let bg_rect = Rect::from_center_size(
                            center,
                            galley.size() + Vec2::new(22.0, 10.0),
                        );
                        ui.painter().rect_filled(
                            bg_rect,
                            Rounding::same(6.0),
                            Color32::from_black_alpha(195),
                        );
                        ui.painter().galley(
                            bg_rect.min + Vec2::new(11.0, 5.0),
                            galley,
                            Color32::WHITE,
                        );
                    }

                    if resp.double_clicked() {
                        self.fullscreen = !self.fullscreen;
                        ui.ctx()
                            .send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
                    } else if resp.clicked() {
                        let act = if ms.playing { "pause" } else { "play" };
                        self.router.control_media(act, 0.0);
                    }
                });
            }

            if ms.loaded {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let play_icon = if ms.playing { VectorIcon::Pause } else { VectorIcon::Play };
                    let play_lbl = if ms.playing { "Pause" } else { "Play" };
                    if action_button(ui, Some(play_icon), play_lbl, ms.playing, ACCENT_CYAN, "Space to Play/Pause") {
                        let act = if ms.playing { "pause" } else { "play" };
                        self.router.control_media(act, 0.0);
                    }
                    if action_button(ui, Some(VectorIcon::Stop), "Stop", false, TEXT_MUTED, "Stop playback") {
                        self.router.control_media("stop", 0.0);
                    }
                    if action_button(ui, None, "-10s", false, TEXT_MUTED, "Jump back 10 seconds") {
                        self.router.control_media("seek", (ms.position_sec - 10.0).max(0.0));
                    }
                    if action_button(ui, None, "+10s", false, TEXT_MUTED, "Skip forward 10 seconds") {
                        self.router.control_media("seek", (ms.position_sec + 10.0).min(ms.duration_sec));
                    }
                    if ms.has_video {
                        let fs_lbl = if self.fullscreen { "Exit Fullscreen" } else { "Fullscreen" };
                        if action_button(ui, Some(VectorIcon::Fullscreen), fs_lbl, self.fullscreen, ACCENT_CYAN, "Shortcut: F") {
                            self.fullscreen = !self.fullscreen;
                            ui.ctx().send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
                        }
                    }

                    ui.label(
                        RichText::new(format!(
                            "{} / {}",
                            fmt_time(ms.position_sec),
                            fmt_time(ms.duration_sec)
                        ))
                        .size(12.0)
                        .family(FontFamily::Monospace)
                        .color(ACCENT_CYAN),
                    );

                    let dur = ms.duration_sec.max(0.1);
                    let mut pos_val = self.seek_drag_sec.unwrap_or(ms.position_sec);
                    let seek_resp = ui.add_enabled(
                        ms.duration_sec > 0.0,
                        Slider::new(&mut pos_val, 0.0..=dur).show_value(false),
                    );
                    if seek_resp.dragged() {
                        self.seek_drag_sec = Some(pos_val);
                    }
                    if seek_resp.drag_stopped() || (seek_resp.changed() && !seek_resp.dragged()) {
                        self.seek_drag_sec = None;
                        self.router.control_media("seek", pos_val);
                    }
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Master Vol").size(11.5).color(TEXT_MUTED));
                    if ui
                        .add(Slider::new(&mut self.media_vol, 0.0..=1.2).show_value(false))
                        .changed()
                    {
                        self.router.control_media("volume", self.media_vol as f64);
                    }
                    ui.label(
                        RichText::new(format!("{:.0}%", self.media_vol * 100.0))
                            .size(11.5)
                            .family(FontFamily::Monospace)
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(12.0);
                    ui.label(RichText::new("A/V Sync").size(11.5).color(TEXT_MUTED));
                    if ui
                        .add(Slider::new(&mut self.av_offset_ms, -300.0..=300.0).suffix(" ms"))
                        .changed()
                    {
                        self.router.control_media("avoffset", self.av_offset_ms as f64);
                    }

                    if !ms.audio_tracks.is_empty() {
                        let cur_idx = ms.audio_track_index;
                        let cur_lbl = ms
                            .audio_tracks
                            .iter()
                            .find(|t| t.index == cur_idx)
                            .map(|t| format!("#{} {} ({})", t.index + 1, t.language.to_uppercase(), t.channel_layout))
                            .unwrap_or_else(|| "Audio Track".to_string());
                        ComboBox::from_id_salt("media_audio_tr")
                            .selected_text(cur_lbl)
                            .show_ui(ui, |ui| {
                                for tr in &ms.audio_tracks {
                                    let lbl = format!(
                                        "#{} {} | {} {}",
                                        tr.index + 1,
                                        tr.language.to_uppercase(),
                                        tr.codec,
                                        tr.channel_layout
                                    );
                                    if ui.selectable_label(tr.index == cur_idx, lbl).clicked() {
                                        self.router.select_audio_track(tr.index);
                                    }
                                }
                            });
                    }

                    let cur_sub = ms.selected_subtitle_index;
                    let sub_lbl = if cur_sub == -2 {
                        "Subtitles: Off".to_string()
                    } else if cur_sub == -1 {
                        format!("Sub: {}", ms.external_subtitle_name)
                    } else {
                        ms.subtitle_tracks
                            .iter()
                            .find(|s| s.index == cur_sub)
                            .map(|s| format!("Sub #{} {}", s.index + 1, s.language.to_uppercase()))
                            .unwrap_or_else(|| "Subtitles: Off".to_string())
                    };
                    ComboBox::from_id_salt("media_sub_tr")
                        .selected_text(sub_lbl)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(cur_sub == -2, "Off").clicked() {
                                self.router.select_subtitle_track(-2);
                            }
                            if !ms.external_subtitle_name.is_empty()
                                && ui
                                    .selectable_label(
                                        cur_sub == -1,
                                        format!("External: {}", ms.external_subtitle_name),
                                    )
                                    .clicked()
                            {
                                self.router.select_subtitle_track(-1);
                            }
                            for st in &ms.subtitle_tracks {
                                if !st.is_text_subtitle {
                                    continue;
                                }
                                let lbl = format!(
                                    "#{} {} ({})",
                                    st.index + 1,
                                    st.language.to_uppercase(),
                                    st.codec
                                );
                                if ui.selectable_label(st.index == cur_sub, lbl).clicked() {
                                    self.router.select_subtitle_track(st.index);
                                }
                            }
                        });

                    if action_button(
                        ui,
                        None,
                        "+ Load .SRT/.VTT",
                        false,
                        ACCENT_CYAN,
                        "Attach an external subtitle file",
                    ) && self.sub_pick_rx.is_none()
                    {
                        let picker = Arc::clone(&self.open_sub_fn);
                        let (tx, rx) = mpsc::channel();
                        self.sub_pick_rx = Some(rx);
                        thread::spawn(move || {
                            let _ = tx.send(picker());
                        });
                    }
                });
            }
        });
    }

    fn render_matrix_card(&mut self, ui: &mut Ui) {
        let mut live_dirty = false;
        let mut persist_dirty = false;

        studio_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("5.1 / 7.1 Channel Routing")
                        .size(15.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("Pick a quick layout or toggle Edit Matrix for exact % weights")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if toggle_switch(
                        ui,
                        "sw_edit_matrix",
                        &mut self.show_matrix_editor,
                        ACCENT_CYAN,
                        "Expand raw 7x8 channel routing grid",
                    ) {}
                    ui.label(RichText::new("Edit Matrix").size(12.5).color(TEXT_PRIMARY));
                });
            });
            ui.add_space(10.0);

            // 4 Clear Routing Preset Cards
            let m = &self.settings.matrix;
            let is_strict = m.ext_left.fc == 0.0 && m.ext_left.fl == 1.0 && m.lap_left.fl == 0.0 && m.lap_left.fc == 1.0;
            let is_mirror = m.ext_left.fl == 1.0 && m.lap_left.fl == 1.0;
            let is_hp_only = m.ext_left.fl == 1.0 && m.lap_left.fc == 0.0 && m.lap_left.fl == 0.0;
            let is_swapped = m.ext_left.fr == 1.0 && m.ext_right.fl == 1.0;

            ui.columns(4, |cols| {
                if routing_preset_card(
                    &mut cols[0],
                    "Strict 5.1 Split",
                    "Dialogue isolated on IdeaPad, effects on HP & Rear",
                    is_strict,
                    ACCENT_AMBER,
                ) {
                    self.settings.matrix = crate::models::RoutingMatrix::strict_theater_51();
                    self.settings.center_bleed_ext = 0.0;
                    persist_dirty = true;
                    self.show_toast("Applied Strict 5.1 Split routing", false);
                }

                if routing_preset_card(
                    &mut cols[1],
                    "Mirror All",
                    "Plays full mix across both HP and IdeaPad front speakers",
                    is_mirror,
                    ACCENT_CYAN,
                ) {
                    let mat = &mut self.settings.matrix;
                    mat.ext_left = ChannelMix { fl: 1.0, fc: 0.7, lfe: 0.45, sl: 0.7, bl: 0.6, ..Default::default() };
                    mat.ext_right = ChannelMix { fr: 1.0, fc: 0.7, lfe: 0.45, sr: 0.7, br: 0.6, ..Default::default() };
                    mat.lap_left = ChannelMix { fl: 1.0, fc: 0.7, lfe: 0.25, sl: 0.7, bl: 0.6, ..Default::default() };
                    mat.lap_right = ChannelMix { fr: 1.0, fc: 0.7, lfe: 0.25, sr: 0.7, br: 0.6, ..Default::default() };
                    persist_dirty = true;
                    self.show_toast("Applied Mirror All routing", false);
                }

                if routing_preset_card(
                    &mut cols[2],
                    "HP Only",
                    "Downmixes center dialogue to HP speakers, mutes IdeaPad",
                    is_hp_only,
                    ACCENT_CYAN,
                ) {
                    let mat = &mut self.settings.matrix;
                    mat.ext_left = ChannelMix { fl: 1.0, fc: 0.7, lfe: 0.5, sl: 0.7, bl: 0.6, ..Default::default() };
                    mat.ext_right = ChannelMix { fr: 1.0, fc: 0.7, lfe: 0.5, sr: 0.7, br: 0.6, ..Default::default() };
                    mat.lap_left = ChannelMix::default();
                    mat.lap_right = ChannelMix::default();
                    persist_dirty = true;
                    self.show_toast("Applied HP Only routing", false);
                }

                if routing_preset_card(
                    &mut cols[3],
                    "Swap L <-> R",
                    "Flips Left and Right channels on HP speakers",
                    is_swapped,
                    ACCENT_CYAN,
                ) {
                    let tmp = self.settings.matrix.ext_left.clone();
                    self.settings.matrix.ext_left = self.settings.matrix.ext_right.clone();
                    self.settings.matrix.ext_right = tmp;
                    persist_dirty = true;
                    self.show_toast("Swapped HP Left <-> Right routing", false);
                }
            });

            // Collapsible Raw Routing Percentage Grid (active cells highlighted, 0% dimmed)
            if self.show_matrix_editor {
                ui.add_space(12.0);
                egui::Grid::new("routing_matrix_grid_v2")
                    .striped(true)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Output Speaker").strong().color(TEXT_MUTED));
                        for c in MATRIX_COLS {
                            let col = if c == "FC" { ACCENT_AMBER } else { TEXT_MUTED };
                            ui.label(RichText::new(c).strong().color(col));
                        }
                        ui.end_row();

                        let mut edit_row = |ui: &mut Ui, label: &str, col: Color32, mix: &mut ChannelMix| {
                            ui.label(RichText::new(label).size(12.0).color(col));
                            let vals: [&mut f64; 8] = [
                                &mut mix.fl,
                                &mut mix.fr,
                                &mut mix.fc,
                                &mut mix.lfe,
                                &mut mix.sl,
                                &mut mix.sr,
                                &mut mix.bl,
                                &mut mix.br,
                            ];
                            for v in vals {
                                let mut pct = (*v * 100.0) as f32;
                                let is_active = pct > 0.5;
                                let cell_bg = if is_active {
                                    Color32::from_rgb(20, 48, 56)
                                } else {
                                    BG_WELL
                                };
                                let txt_col = if is_active { ACCENT_CYAN } else { TEXT_DIM };
                                ui.scope(|ui| {
                                    ui.visuals_mut().widgets.inactive.bg_fill = cell_bg;
                                    ui.visuals_mut().widgets.inactive.fg_stroke =
                                        Stroke::new(1.0_f32, txt_col);
                                    let dv = ui.add(
                                        egui::DragValue::new(&mut pct)
                                            .range(0.0..=100.0)
                                            .speed(1.0)
                                            .suffix("%"),
                                    );
                                    if dv.changed() {
                                        *v = (pct / 100.0) as f64;
                                        live_dirty = true;
                                    }
                                    if dv.drag_stopped() {
                                        persist_dirty = true;
                                    }
                                });
                            }
                            ui.end_row();
                        };

                        edit_row(ui, "HP External L (FL)", ACCENT_CYAN, &mut self.settings.matrix.ext_left);
                        edit_row(ui, "HP External R (FR)", ACCENT_CYAN, &mut self.settings.matrix.ext_right);
                        edit_row(ui, "IdeaPad Front L", ACCENT_AMBER, &mut self.settings.matrix.lap_left);
                        edit_row(ui, "IdeaPad Front R", ACCENT_AMBER, &mut self.settings.matrix.lap_right);
                        edit_row(ui, "BT Rear Left (SL)", ACCENT_CYAN, &mut self.settings.matrix.rear_left);
                        edit_row(ui, "TR Rear Right (SR)", ACCENT_CYAN, &mut self.settings.matrix.rear_right);
                        edit_row(ui, "X1 Woofer (LFE)", ACCENT_CYAN, &mut self.settings.matrix.woofer);
                    });
            }
        });

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
    }

    // -------------------------------------------------------------------------
    // TAB 5: TEST & SYNC
    // -------------------------------------------------------------------------
    fn render_tester_tab(&mut self, ui: &mut Ui) {
        studio_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Speaker Check & Sync Alignment")
                        .size(15.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if action_button(
                        ui,
                        Some(VectorIcon::Movie),
                        "Play 4.1 Test Video",
                        false,
                        ACCENT_AMBER,
                        "Play full 5.1/4.1 discrete speaker test video",
                    ) {
                        self.load_builtin_test_video();
                    }
                    if action_button(
                        ui,
                        Some(VectorIcon::Stop),
                        "Stop Tone",
                        false,
                        TEXT_MUTED,
                        "Stop active test tone",
                    ) {
                        self.active_test_channel = "none".to_string();
                        self.router.set_tester(false, "none", 0.0, self.tester_vol);
                    }
                });
            });
            ui.label(
                RichText::new("Click any speaker pad to play an isolated tone, or use SYNC CLAP to align delays by ear")
                    .size(12.0)
                    .color(TEXT_MUTED),
            );
            ui.add_space(12.0);

            ui.columns(4, |cols| {
                let pads = [
                    ("fl", "FL (HP Left)", ACCENT_CYAN),
                    ("fc", "FC (IdeaPad Center)", ACCENT_AMBER),
                    ("fr", "FR (HP Right)", ACCENT_CYAN),
                    ("sync", "SYNC CLAP", ACCENT_AMBER),
                    ("sl", "SL (BT Rear L)", ACCENT_CYAN),
                    ("sr", "SR (TR Rear R)", ACCENT_CYAN),
                    ("lfe", "LFE (X1 Woofer)", ACCENT_CYAN),
                    ("orbit", "ORBIT SWEEP", ACCENT_CYAN),
                ];
                for (idx, &(ch, lbl, col)) in pads.iter().enumerate() {
                    let active = self.active_test_channel == ch;
                    cols[idx % 4].vertical(|ui| {
                        let fill = if active { col } else { BG_CONTROL };
                        let txt = if active { BG_APP } else { TEXT_PRIMARY };
                        let border = if active { col } else { BORDER_LINE };
                        let btn = egui::Button::new(RichText::new(lbl).size(12.5).strong().color(txt))
                            .fill(fill)
                            .stroke(Stroke::new(1.0_f32, border))
                            .min_size(Vec2::new(ui.available_width(), 36.0))
                            .rounding(Rounding::same(8.0));
                        if ui.add(btn).clicked() {
                            if active {
                                self.active_test_channel = "none".to_string();
                                self.router.set_tester(false, "none", 0.0, self.tester_vol);
                            } else {
                                self.active_test_channel = ch.to_string();
                                self.router
                                    .set_tester(true, ch, self.tester_pan, self.tester_vol);
                            }
                        }
                        ui.add_space(8.0);
                    });
                }
            });

            ui.add_space(10.0);
            ui.columns(2, |cols| {
                let mut pan = self.tester_pan as f32;
                let (c1, _) = studio_slider(
                    &mut cols[0],
                    "tst_pan",
                    "Front Pan Sweep (Left <-> Center <-> Right)",
                    &mut pan,
                    -1.0..=1.0,
                    0.0,
                    ACCENT_AMBER,
                    "Drag smoothly across HP Left, IdeaPad Center, and HP Right",
                    |v| {
                        if v.abs() < 0.05 {
                            "Center".to_string()
                        } else if v < 0.0 {
                            format!("L {:.0}%", -v * 100.0)
                        } else {
                            format!("R {:.0}%", v * 100.0)
                        }
                    },
                );
                if c1 {
                    self.tester_pan = pan as f64;
                    self.active_test_channel = "pan".to_string();
                    self.router
                        .set_tester(true, "pan", self.tester_pan, self.tester_vol);
                }

                let mut vol = (self.tester_vol * 100.0) as f32;
                let (c2, _) = studio_slider(
                    &mut cols[1],
                    "tst_vol",
                    "Test Tone Level",
                    &mut vol,
                    5.0..=100.0,
                    55.0,
                    ACCENT_CYAN,
                    "Loudness of the isolated test tones",
                    |v| format!("{:.0}%", v),
                );
                if c2 {
                    self.tester_vol = (vol / 100.0) as f64;
                    if self.active_test_channel != "none" {
                        self.router.set_tester(
                            true,
                            &self.active_test_channel,
                            self.tester_pan,
                            self.tester_vol,
                        );
                    }
                }
            });
        });
    }

    fn load_builtin_test_video(&mut self) {
        let test_path = self
            .base_dir
            .join("test-media")
            .join("CenterStage_41_Speaker_Test.mp4");
        if !test_path.is_file() {
            self.show_toast(
                format!("Built-in 4.1 test video not found: {}", test_path.display()),
                true,
            );
            return;
        }
        let ms = self.router.load_media(&test_path.to_string_lossy());
        self.active_tab = NavTab::RoutingMedia;
        self.router.set_mode("media");
        self.router.control_media("play", 0.0);
        if ms.loaded {
            self.show_toast("Playing 4.1 Voice & SFX Test Video", false);
        } else {
            self.show_toast(ms.error, true);
        }
    }

    fn render_footer(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            // Subtle save status + info popover toggle
            let saved_col = if self.save_status == "All changes saved" {
                ACCENT_CYAN
            } else {
                ACCENT_AMBER
            };
            ui.label(RichText::new(&self.save_status).size(11.5).color(saved_col));
            ui.add_space(8.0);

            if info_icon_button(ui, self.show_about, "About CenterStage Audio & settings file location") {
                self.show_about = !self.show_about;
            }
            if self.show_about {
                ui.label(
                    RichText::new(format!(
                        "Saved in {} | 100% Native Rust | Zero Windows driver or registry changes",
                        self.store.file_path_str()
                    ))
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
            }

            // Protected Reset Defaults with inline Confirm step
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.confirm_reset_until.is_some() {
                    if action_button(
                        ui,
                        None,
                        "Cancel",
                        false,
                        TEXT_MUTED,
                        "Keep your current speaker tuning",
                    ) {
                        self.confirm_reset_until = None;
                    }
                    if danger_toggle_button(
                        ui,
                        VectorIcon::Warning,
                        "Confirm Reset?",
                        true,
                        "Click again to restore all gains, EQ, delays, and matrix to defaults",
                    ) {
                        self.confirm_reset_until = None;
                        self.settings = self.store.reset_defaults();
                        self.router.update_settings(self.settings.clone());
                        self.save_dirty_at = None;
                        self.save_status = "All changes saved".to_string();
                        self.show_toast("Restored factory defaults", false);
                    }
                } else if action_button(
                    ui,
                    None,
                    "Reset Defaults",
                    false,
                    TEXT_MUTED,
                    "Restore all settings to factory defaults (asks confirmation first)",
                ) {
                    self.confirm_reset_until = Some(Instant::now() + Duration::from_secs(4));
                }
            });
        });
    }
}

impl eframe::App for CenterStageApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_async();
        self.handle_shortcuts(ctx);

        let repaint_ms = if self.active_tab == NavTab::RoutingMedia && self.telemetry.media.playing {
            16
        } else {
            45
        };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));

        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::same(12.0)))
            .show(ctx, |ui| {
                if self.fullscreen && self.active_tab == NavTab::RoutingMedia && self.telemetry.media.has_video {
                    self.render_media_panel(ui);
                    return;
                }

                self.render_top_bar(ui);
                ui.add_space(10.0);
                self.render_warning_banner(ui);

                let body_max_h = (ui.available_height() - 30.0).max(240.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), body_max_h),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                            match self.active_tab {
                                NavTab::Listen => self.render_listen_tab(ui),
                                NavTab::SpeakersSync => self.render_speakers_sync_tab(ui),
                                NavTab::TuningEq => self.render_tuning_eq_tab(ui),
                                NavTab::RoutingMedia => self.render_routing_media_tab(ui),
                                NavTab::TestSync => self.render_tester_tab(ui),
                            }
                        });
                    },
                );

                ui.add_space(6.0);
                self.render_footer(ui);
            });

        if let Some((ref msg, is_err, _)) = self.toast_msg {
            egui::Area::new(Id::new("toast_overlay_v2"))
                .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-20.0, -48.0))
                .show(ctx, |ui| {
                    Frame::none()
                        .fill(if is_err {
                            Color32::from_rgb(56, 20, 28)
                        } else {
                            Color32::from_rgb(20, 34, 42)
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if is_err { STATUS_RED } else { ACCENT_CYAN },
                        ))
                        .inner_margin(Margin::symmetric(14.0, 9.0))
                        .rounding(Rounding::same(10.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).size(12.5).color(TEXT_PRIMARY));
                        });
                });
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.video_player.clear();
        self.router.stop();
    }
}

// =============================================================================
// VISUAL DESIGN SYSTEM & CUSTOM WIDGETS
// =============================================================================

fn apply_studio_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_APP;
    visuals.panel_fill = BG_APP;
    visuals.extreme_bg_color = BG_WELL;
    visuals.faint_bg_color = BG_CONTROL;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_CONTROL;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 46, 58);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.widgets.active.bg_fill = Color32::from_rgb(44, 56, 72);
    visuals.selection.bg_fill = ACCENT_CYAN;
    visuals.selection.stroke = Stroke::new(1.0_f32, BG_APP);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.interact_size.y = 32.0;
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    ctx.set_style(style);
}

fn studio_card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::same(12.0))
        .rounding(Rounding::same(12.0))
        .show(ui, add_contents);
}

fn nav_pill_button(ui: &mut Ui, icon: VectorIcon, label: &str, active: bool) -> bool {
    let text_col = if active { BG_APP } else { TEXT_PRIMARY };
    let font = FontId::proportional(12.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, text_col);
    let w = 14.0 + 6.0 + galley.size().x + 20.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());

    let fill = if active {
        ACCENT_CYAN
    } else if resp.hovered() {
        BG_CONTROL
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, Rounding::same(7.0), fill);
    if resp.has_focus() {
        ui.painter()
            .rect_stroke(rect, Rounding::same(7.0), Stroke::new(1.5_f32, ACCENT_CYAN));
    }

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 17.0, rect.center().y),
        Vec2::new(13.0, 13.0),
    );
    draw_vector_icon(ui.painter(), icon, icon_rect, text_col);
    let text_pos = Pos2::new(icon_rect.right() + 6.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_col);
    resp.clicked()
}

fn action_button(
    ui: &mut Ui,
    icon: Option<VectorIcon>,
    label: &str,
    active: bool,
    accent: Color32,
    tooltip: &str,
) -> bool {
    let text_col = if active { BG_APP } else { TEXT_PRIMARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), text_col);
    let icon_space = if icon.is_some() { 18.0 } else { 0.0 };
    let w = icon_space + galley.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());

    let fill = if active {
        accent
    } else if resp.hovered() {
        Color32::from_rgb(38, 46, 58)
    } else {
        BG_CONTROL
    };
    let border = if active || resp.hovered() { accent } else { BORDER_LINE };
    ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, border));

    let mut x = rect.left() + 11.0;
    if let Some(ic) = icon {
        let ir = Rect::from_center_size(Pos2::new(x + 6.0, rect.center().y), Vec2::new(12.0, 12.0));
        draw_vector_icon(ui.painter(), ic, ir, text_col);
        x += 18.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
        galley,
        text_col,
    );
    resp.on_hover_text(tooltip).clicked()
}

fn primary_button(ui: &mut Ui, icon: Option<VectorIcon>, label: &str, accent: Color32) -> bool {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), BG_APP);
    let icon_space = if icon.is_some() { 18.0 } else { 0.0 };
    let w = icon_space + galley.size().x + 24.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::click());
    let fill = if resp.hovered() {
        accent.linear_multiply(1.08)
    } else {
        accent
    };
    ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
    let mut x = rect.left() + 12.0;
    if let Some(ic) = icon {
        let ir = Rect::from_center_size(Pos2::new(x + 6.0, rect.center().y), Vec2::new(12.0, 12.0));
        draw_vector_icon(ui.painter(), ic, ir, BG_APP);
        x += 18.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
        galley,
        BG_APP,
    );
    resp.clicked()
}

fn danger_toggle_button(
    ui: &mut Ui,
    icon: VectorIcon,
    label: &str,
    active: bool,
    tooltip: &str,
) -> bool {
    let text_col = if active { Color32::WHITE } else { TEXT_PRIMARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), text_col);
    let w = 18.0 + galley.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
    let fill = if active {
        STATUS_RED
    } else if resp.hovered() {
        Color32::from_rgb(48, 28, 36)
    } else {
        BG_CONTROL
    };
    let border = if active || resp.hovered() { STATUS_RED } else { BORDER_LINE };
    ui.painter().rect_filled(rect, Rounding::same(8.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, border));
    let ir = Rect::from_center_size(Pos2::new(rect.left() + 17.0, rect.center().y), Vec2::new(12.0, 12.0));
    draw_vector_icon(ui.painter(), icon, ir, text_col);
    ui.painter().galley(
        Pos2::new(rect.left() + 29.0, rect.center().y - galley.size().y * 0.5),
        galley,
        text_col,
    );
    resp.on_hover_text(tooltip).clicked()
}

fn icon_only_button(ui: &mut Ui, icon: VectorIcon, tooltip: &str, accent: Color32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 26.0), Sense::click());
    let fill = if resp.hovered() {
        BG_CONTROL
    } else {
        BG_WELL
    };
    let border = if resp.hovered() { accent } else { BORDER_LINE };
    ui.painter().rect_filled(rect, Rounding::same(6.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, border));
    draw_vector_icon(
        ui.painter(),
        icon,
        Rect::from_center_size(rect.center(), Vec2::new(12.0, 12.0)),
        if resp.hovered() { accent } else { TEXT_MUTED },
    );
    resp.on_hover_text(tooltip).clicked()
}

fn info_icon_button(ui: &mut Ui, active: bool, tooltip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::click());
    let col = if active || resp.hovered() { ACCENT_CYAN } else { TEXT_MUTED };
    ui.painter()
        .rect_filled(rect, Rounding::same(6.0), if active { BG_CONTROL } else { Color32::TRANSPARENT });
    let ir = Rect::from_center_size(rect.center(), Vec2::new(13.0, 13.0));
    draw_vector_icon(ui.painter(), VectorIcon::Info, ir, col);
    resp.on_hover_text(tooltip).clicked()
}

fn toggle_switch(ui: &mut Ui, id_salt: &str, val: &mut bool, accent: Color32, tooltip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(38.0, 22.0), Sense::click());
    let anim = ui.ctx().animate_bool(Id::new(id_salt), *val);
    let track_bg = if *val {
        accent.linear_multiply(0.85)
    } else {
        BG_CONTROL
    };
    let track_rect = Rect::from_center_size(rect.center(), Vec2::new(36.0, 20.0));
    ui.painter().rect_filled(track_rect, Rounding::same(10.0), track_bg);
    ui.painter().rect_stroke(
        track_rect,
        Rounding::same(10.0),
        Stroke::new(1.0_f32, if resp.hovered() { accent } else { BORDER_LINE }),
    );
    let knob_x = egui::lerp((track_rect.left() + 10.0)..=(track_rect.right() - 10.0), anim);
    ui.painter()
        .circle_filled(Pos2::new(knob_x, track_rect.center().y), 7.0_f32, TEXT_PRIMARY);

    let mut changed = false;
    if resp.on_hover_text(tooltip).clicked() {
        *val = !*val;
        changed = true;
    }
    changed
}

fn segmented_3(
    ui: &mut Ui,
    labels: [&str; 3],
    selected: usize,
    accent: Color32,
    mut on_pick: impl FnMut(usize),
) {
    Frame::none()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::same(3.0))
        .rounding(Rounding::same(8.0))
        .show(ui, |ui| {
            let total_w = ui.available_width().max(150.0);
            let btn_w = ((total_w - 8.0) / 3.0).max(46.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (i, lbl) in labels.iter().enumerate() {
                    let act = i == selected;
                    let fill = if act { accent } else { Color32::TRANSPARENT };
                    let tc = if act { BG_APP } else { TEXT_PRIMARY };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(btn_w, 28.0), Sense::click());
                    let bg = if !act && resp.hovered() { BG_CONTROL } else { fill };
                    ui.painter().rect_filled(rect, Rounding::same(6.0), bg);
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        *lbl,
                        FontId::proportional(11.5),
                        tc,
                    );
                    if resp.clicked() {
                        on_pick(i);
                    }
                }
            });
        });
}

/// Consistent Studio Slider:
/// Line 1: Label (left) + Formatted Tabular Value (right)
/// Line 2: Full-width smooth slider track (double-click resets to default_val)
fn studio_slider(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    val: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default_val: f32,
    accent: Color32,
    tooltip: &str,
    fmt: impl Fn(f32) -> String,
) -> (bool, bool) {
    let mut changed = false;
    let mut stopped = false;

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).size(12.5).color(TEXT_MUTED))
                .on_hover_text(tooltip);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(fmt(*val))
                        .size(12.5)
                        .strong()
                        .family(FontFamily::Monospace)
                        .color(TEXT_PRIMARY),
                );
            });
        });

        let w = ui.available_width().max(80.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::click_and_drag());
        let min = *range.start();
        let max = *range.end();
        let span = (max - min).max(1e-5);

        if resp.double_clicked() {
            *val = default_val.clamp(min, max);
            changed = true;
            stopped = true;
        } else if resp.dragged() || resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let pad = 8.0_f32;
                let t = ((pos.x - (rect.left() + pad)) / (rect.width() - pad * 2.0).max(1.0))
                    .clamp(0.0, 1.0);
                *val = min + t * span;
                changed = true;
            }
        }
        if resp.drag_stopped() {
            stopped = true;
        }
        let resp = resp.on_hover_text(format!("{tooltip}\nDouble-click to reset to default"));

        let p = ui.painter_at(rect);
        let pad = 8.0_f32;
        let track_rect = Rect::from_min_max(
            Pos2::new(rect.left() + pad, rect.center().y - 3.0),
            Pos2::new(rect.right() - pad, rect.center().y + 3.0),
        );
        p.rect_filled(track_rect, Rounding::same(3.0), BG_WELL);

        let norm = ((*val - min) / span).clamp(0.0, 1.0);
        let fill_right = egui::lerp(track_rect.left()..=track_rect.right(), norm);
        let fill_rect = Rect::from_min_max(
            track_rect.min,
            Pos2::new(fill_right, track_rect.max.y),
        );
        p.rect_filled(fill_rect, Rounding::same(3.0), accent.linear_multiply(0.9));

        let thumb = Pos2::new(fill_right, rect.center().y);
        if resp.hovered() || resp.dragged() {
            p.circle_filled(thumb, 10.0_f32, accent.linear_multiply(0.24));
        }
        p.circle_filled(thumb, 6.5_f32, TEXT_PRIMARY);
        p.circle_stroke(thumb, 6.5_f32, Stroke::new(2.0_f32, accent));

        let _ = id_salt;
    });

    (changed, stopped)
}

fn studio_delay_row(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    ms: &mut f64,
    default_ms: f32,
    accent: Color32,
    tooltip: &str,
) -> (bool, bool) {
    let mut live = false;
    let mut persist = false;
    ui.horizontal(|ui| {
        let sl_w = (ui.available_width() - 92.0).max(120.0);
        ui.allocate_ui_with_layout(Vec2::new(sl_w, 42.0), Layout::top_down(Align::LEFT), |ui| {
            let mut v = *ms as f32;
            let (c, s) = studio_slider(
                ui,
                id_salt,
                label,
                &mut v,
                0.0..=450.0,
                default_ms,
                accent,
                tooltip,
                |x| format!("{:.0} ms", x),
            );
            if c {
                *ms = v as f64;
                live = true;
            }
            if s {
                persist = true;
            }
        });
        ui.add_space(6.0);
        if action_button(ui, None, "-5", false, accent, "Subtract 5 ms delay") {
            *ms = (*ms - 5.0).max(0.0);
            persist = true;
        }
        if action_button(ui, None, "+5", false, accent, "Add 5 ms delay") {
            *ms = (*ms + 5.0).min(450.0);
            persist = true;
        }
    });
    (live, persist)
}

fn connected_physical_count(t: &EngineTelemetry, s: &AppSettings) -> usize {
    let mut n = 0usize;
    if !t.active_external_id.is_empty() { n += 1; }
    if !t.active_center_id.is_empty() { n += 1; }
    if s.enable_rear && !t.active_rear_id.is_empty() { n += 1; }
    if s.enable_rear && !t.active_rear_right_id.is_empty() { n += 1; }
    if s.enable_woofer && !t.active_woofer_id.is_empty() { n += 1; }
    n
}

fn any_bt_connected(t: &EngineTelemetry, s: &AppSettings, devs: &[AudioDeviceInfo]) -> bool {
    if (s.enable_rear && (!t.active_rear_id.is_empty() || !t.active_rear_right_id.is_empty()))
        || (s.enable_woofer && !t.active_woofer_id.is_empty())
    {
        return true;
    }
    devs.iter().any(|d| {
        d.is_bluetooth
            && (d.id.eq_ignore_ascii_case(&t.active_external_id)
                || d.id.eq_ignore_ascii_case(&t.active_center_id))
    })
}

fn collect_connected_speaker_slots(t: &EngineTelemetry, s: &AppSettings) -> Vec<SelectedSpeaker> {
    let mut slots = Vec::with_capacity(6);
    if s.enable_rear && !t.active_rear_id.is_empty() {
        slots.push(SelectedSpeaker::RearLeft);
    }
    if s.enable_woofer && !t.active_woofer_id.is_empty() {
        slots.push(SelectedSpeaker::Woofer);
    }
    if s.enable_rear && !t.active_rear_right_id.is_empty() {
        slots.push(SelectedSpeaker::RearRight);
    }
    if !t.active_external_id.is_empty() {
        slots.push(SelectedSpeaker::ExtLeft);
    }
    if !t.active_center_id.is_empty() {
        slots.push(SelectedSpeaker::Center);
    }
    if !t.active_external_id.is_empty() {
        slots.push(SelectedSpeaker::ExtRight);
    }
    slots
}

fn collect_active_meter_rows(t: &EngineTelemetry, s: &AppSettings) -> Vec<ActiveMeterSpec> {
    let mut rows = Vec::with_capacity(6);
    if !t.active_external_id.is_empty() {
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::ExtLeft,
            label: "HP Left".to_string(),
            peak_idx: 0,
            is_center_accent: false,
        });
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::ExtRight,
            label: "HP Right".to_string(),
            peak_idx: 1,
            is_center_accent: false,
        });
    }
    if !t.active_center_id.is_empty() {
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::Center,
            label: "IdeaPad Center".to_string(),
            peak_idx: 2,
            is_center_accent: true,
        });
    }
    if s.enable_rear && !t.active_rear_id.is_empty() {
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::RearLeft,
            label: short_device_label(&t.rear_device_name, "Rear Left"),
            peak_idx: 3,
            is_center_accent: false,
        });
    }
    if s.enable_rear && !t.active_rear_right_id.is_empty() {
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::RearRight,
            label: short_device_label(&t.rear_right_device_name, "Rear Right"),
            peak_idx: 4,
            is_center_accent: false,
        });
    }
    if s.enable_woofer && !t.active_woofer_id.is_empty() {
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::Woofer,
            label: short_device_label(&t.woofer_device_name, "Subwoofer"),
            peak_idx: 5,
            is_center_accent: false,
        });
    }
    rows
}

fn meter_telemetry_values(
    t: &EngineTelemetry,
    s: &AppSettings,
    master_mute: bool,
    slot: SelectedSpeaker,
) -> (f64, bool, bool) {
    match slot {
        SelectedSpeaker::ExtLeft => (
            t.ext_left,
            t.ext_clipping,
            master_mute || s.mute_external,
        ),
        SelectedSpeaker::ExtRight => (
            t.ext_right,
            t.ext_clipping,
            master_mute || s.mute_external,
        ),
        SelectedSpeaker::Center => (
            t.lap_left.max(t.lap_right),
            t.lap_clipping,
            master_mute || s.mute_laptop,
        ),
        SelectedSpeaker::RearLeft => (
            t.rear_left,
            t.rear_clipping,
            master_mute || s.mute_rear || !s.enable_rear,
        ),
        SelectedSpeaker::RearRight => (
            t.rear_right,
            t.rear_clipping,
            master_mute || s.mute_rear_right || !s.enable_rear,
        ),
        SelectedSpeaker::Woofer => (
            t.woofer_level,
            t.woofer_clipping,
            master_mute || s.mute_woofer || !s.enable_woofer,
        ),
    }
}

fn short_device_label(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "Not connected" {
        return fallback.to_string();
    }
    let clean = if let Some((prefix, rest)) = trimmed.split_once(" (") {
        let p_low = prefix.trim().to_ascii_lowercase();
        let inner = rest.trim_end_matches(')').trim();
        let inner_clean = inner
            .trim_end_matches(" Stereo")
            .trim_end_matches(" Hands-Free AG Audio")
            .replace("(R) Audio", "")
            .replace("  ", " ")
            .trim()
            .to_string();
        if matches!(p_low.as_str(), "headphones" | "speakers" | "headset" | "earphones") && !inner_clean.is_empty() {
            if inner_clean.eq_ignore_ascii_case("realtek") {
                format!("Realtek {}", prefix.trim())
            } else {
                inner_clean
            }
        } else {
            prefix.trim().to_string()
        }
    } else {
        trimmed.to_string()
    };

    let mut out: String = clean.chars().take(16).collect();
    if clean.chars().count() > 16 {
        out.push_str("..");
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn connected_speaker_card(
    ui: &mut Ui,
    salt: &str,
    dev_title: &str,
    role_badge: &str,
    full_dev_name: &str,
    muted: bool,
    level: f64,
    gain_db: &mut f64,
    range_db: std::ops::RangeInclusive<f64>,
    default_db: f32,
    accent: Color32,
    selected: bool,
    compact: bool,
    mute_flag: &mut bool,
) -> (bool, bool, bool) {
    let mut live_dirty = false;
    let mut persist_dirty = false;
    let mut clicked = false;

    let border_col = if selected { accent } else { BORDER_LINE };
    let resp = Frame::none()
        .fill(BG_WELL)
        .stroke(Stroke::new(if selected { 1.5_f32 } else { 1.0_f32 }, border_col))
        .inner_margin(Margin::same(if compact { 6.0 } else { 10.0 }))
        .rounding(Rounding::same(10.0))
        .show(ui, |ui| {
            ui.set_min_height(if compact { 58.0 } else { 98.0 });
            ui.horizontal(|ui| {
                let dot_col = if muted { STATUS_RED } else { accent };
                let (dr, _) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                let pulse = (level.max(0.0).sqrt() as f32).clamp(0.0, 1.0);
                if !muted && pulse > 0.04 {
                    ui.painter().circle_stroke(
                        dr.center(),
                        4.0 + pulse * 3.5,
                        Stroke::new(1.5_f32, accent.linear_multiply(0.5)),
                    );
                }
                ui.painter().circle_filled(dr.center(), 4.0_f32, dot_col);

                ui.label(
                    RichText::new(dev_title)
                        .size(12.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                )
                .on_hover_text(full_dev_name);

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let m_col = if *mute_flag { STATUS_RED } else { TEXT_MUTED };
                    let (mr, mresp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::click());
                    ui.painter().rect_filled(
                        mr,
                        Rounding::same(6.0),
                        if *mute_flag {
                            Color32::from_rgb(56, 20, 28)
                        } else if mresp.hovered() {
                            BG_CONTROL
                        } else {
                            Color32::TRANSPARENT
                        },
                    );
                    draw_vector_icon(
                        ui.painter(),
                        if *mute_flag { VectorIcon::Mute } else { VectorIcon::Unmute },
                        Rect::from_center_size(mr.center(), Vec2::new(12.0, 12.0)),
                        m_col,
                    );
                    if mresp
                        .on_hover_text(if *mute_flag { "Unmute speaker" } else { "Mute speaker" })
                        .clicked()
                    {
                        *mute_flag = !*mute_flag;
                        persist_dirty = true;
                    }
                });
            });

            // Subtle role badge pill + truncated hardware path
            ui.horizontal(|ui| {
                Frame::none()
                    .fill(BG_CONTROL)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::symmetric(6.0, 1.5))
                    .rounding(Rounding::same(4.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(role_badge).size(10.0).color(accent));
                    });
            });
            ui.add_space(if compact { 4.0 } else { 8.0 });

            let mut g_f = *gain_db as f32;
            let (c, s) = studio_slider(
                ui,
                salt,
                "Level",
                &mut g_f,
                (*range_db.start() as f32)..=(*range_db.end() as f32),
                default_db,
                accent,
                "Adjust speaker output level (double-click to reset)",
                format_db,
            );
            if c {
                *gain_db = g_f as f64;
                live_dirty = true;
            }
            if s {
                persist_dirty = true;
            }
        })
        .response;

    if resp.clicked() {
        clicked = true;
    }

    (live_dirty, persist_dirty, clicked)
}

fn paint_pan_and_spectrum_strip(ui: &mut Ui, t: &EngineTelemetry, lap_muted: bool) {
    let w = ui.available_width().max(260.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 36.0), Sense::hover());
    let p = ui.painter_at(rect);

    p.rect_filled(rect, Rounding::same(8.0), BG_WELL);
    p.rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, BORDER_LINE));

    // Left->Center->Right Pan Line
    let left_x = rect.left() + 44.0;
    let right_x = rect.right() - 44.0;
    let cy = rect.top() + 11.0;
    p.line_segment(
        [Pos2::new(left_x, cy), Pos2::new(right_x, cy)],
        Stroke::new(2.0_f32, BORDER_LINE),
    );
    p.text(
        Pos2::new(left_x - 16.0, cy),
        Align2::CENTER_CENTER,
        "L",
        FontId::proportional(10.0),
        TEXT_MUTED,
    );
    p.text(
        Pos2::new(right_x + 16.0, cy),
        Align2::CENTER_CENTER,
        "R",
        FontId::proportional(10.0),
        TEXT_MUTED,
    );

    let pan_u = ((t.pan_position.clamp(-1.0, 1.0) + 1.0) * 0.5) as f32;
    let pan_x = egui::lerp(left_x..=right_x, pan_u);
    let pan_col = if t.pan_position.abs() < 0.28 {
        ACCENT_AMBER
    } else {
        ACCENT_CYAN
    };
    p.circle_filled(Pos2::new(pan_x, cy), 5.0_f32, pan_col);

    // 16-band Center Spectrum Bars along bottom half
    let bar_w = ((rect.width() - 40.0) / 16.0 - 4.0).clamp(4.0, 20.0);
    let gap = 4.0_f32;
    let start_x = rect.center().x - (16.0 * (bar_w + gap) - gap) * 0.5;
    let base_y = rect.bottom() - 5.0;
    for i in 0..16 {
        let mag = if lap_muted {
            0.0
        } else {
            t.center_spectrum.get(i).copied().unwrap_or(0.0) as f32
        };
        let bh = (2.0 + mag * 13.0).clamp(2.0, 13.0);
        let x = start_x + (i as f32) * (bar_w + gap);
        let r = Rect::from_min_max(Pos2::new(x, base_y - bh), Pos2::new(x + bar_w, base_y));
        let col = if (4..=11).contains(&i) { ACCENT_AMBER } else { ACCENT_CYAN };
        p.rect_filled(r, Rounding::same(1.5), col.linear_multiply(0.85));
    }
}

fn meter_scale_ticks(ui: &mut Ui) {
    ui.horizontal(|ui| {
        ui.add_space(98.0);
        let bar_w = (ui.available_width() - 56.0).max(60.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 12.0), Sense::hover());
        let ticks = [(-60.0_f32, "-60"), (-24.0, "-24"), (-12.0, "-12"), (-6.0, "-6"), (0.0, "0 dB")];
        for (db, lbl) in ticks {
            let lin = 10.0_f32.powf(db / 20.0);
            let frac = if db <= -60.0 {
                0.0
            } else {
                (lin.sqrt() * 1.10).clamp(0.0, 1.0)
            };
            let x = rect.left() + frac * rect.width();
            ui.painter().text(
                Pos2::new(x, rect.center().y),
                Align2::CENTER_CENTER,
                lbl,
                FontId::proportional(9.0),
                TEXT_DIM,
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn meter_row(
    ui: &mut Ui,
    label: &str,
    lin: f64,
    peak: f64,
    col: Color32,
    clipping: bool,
    muted: bool,
) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(Vec2::new(98.0, 20.0), Layout::left_to_right(Align::Center), |ui| {
            ui.label(RichText::new(label).size(11.5).color(TEXT_PRIMARY));
        });

        let pct = (lin.max(0.0).sqrt() * 1.10).clamp(0.0, 1.0) as f32;
        let peak_pct = (peak.max(0.0).sqrt() * 1.10).clamp(0.0, 1.0) as f32;
        let bar_w = (ui.available_width() - 56.0).max(60.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 6.0), Sense::hover());
        ui.painter().rect_filled(rect, Rounding::same(3.0), BG_WELL);

        if pct > 0.004 && !muted {
            let fill = Rect::from_min_size(rect.min, Vec2::new(rect.width() * pct, rect.height()));
            ui.painter()
                .rect_filled(fill, Rounding::same(3.0), if clipping { STATUS_RED } else { col });
        }
        if peak_pct > 0.01 && !muted {
            let px = rect.left() + rect.width() * peak_pct;
            ui.painter().line_segment(
                [Pos2::new(px, rect.top() - 1.0), Pos2::new(px, rect.bottom() + 1.0)],
                Stroke::new(1.5_f32, TEXT_PRIMARY),
            );
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if muted {
                ui.label(RichText::new("Muted").size(10.5).color(STATUS_RED));
            } else if clipping {
                ui.label(RichText::new("CLIP").size(10.5).strong().color(STATUS_RED));
            } else if lin <= 0.0005 {
                ui.label(RichText::new("--").size(10.5).color(TEXT_DIM));
            } else {
                ui.label(
                    RichText::new(format!("{:.1} dB", 20.0 * lin.log10()))
                        .size(10.5)
                        .family(FontFamily::Monospace)
                        .color(TEXT_MUTED),
                );
            }
        });
    });
}

fn device_combo(
    ui: &mut Ui,
    salt: &str,
    label: &str,
    selected_id: &mut String,
    devices: &[AudioDeviceInfo],
    flow: &str,
    auto_label: &str,
) -> bool {
    let mut changed = false;
    let cur_name = if selected_id.is_empty() {
        auto_label.to_string()
    } else {
        devices
            .iter()
            .find(|d| d.id == *selected_id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| auto_label.to_string())
    };
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new(label).size(11.5).color(TEXT_MUTED));
        ComboBox::from_id_salt(salt)
            .selected_text(cur_name)
            .width(ui.available_width().max(180.0))
            .show_ui(ui, |ui| {
                if ui.selectable_label(selected_id.is_empty(), auto_label).clicked() {
                    selected_id.clear();
                    changed = true;
                }
                for d in devices.iter().filter(|d| d.flow == flow) {
                    let lbl = format!("{} ({} Hz)", d.name, d.sample_rate);
                    if ui.selectable_label(*selected_id == d.id, lbl).clicked() {
                        *selected_id = d.id.clone();
                        changed = true;
                    }
                }
            });
        ui.add_space(6.0);
    });
    changed
}

fn routing_preset_card(
    ui: &mut Ui,
    title: &str,
    desc: &str,
    active: bool,
    accent: Color32,
) -> bool {
    let w = ui.available_width().max(110.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 66.0), Sense::click());
    let fill = if active {
        Color32::from_rgb(20, 38, 46)
    } else if resp.hovered() {
        BG_CONTROL
    } else {
        BG_WELL
    };
    let border = if active {
        accent
    } else if resp.hovered() {
        accent.linear_multiply(0.6)
    } else {
        BORDER_LINE
    };
    ui.painter().rect_filled(rect, Rounding::same(9.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(9.0), Stroke::new(if active { 1.5_f32 } else { 1.0_f32 }, border));

    let pad_x = rect.left() + 12.0;
    ui.painter().text(
        Pos2::new(pad_x, rect.top() + 18.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(13.0),
        if active { accent } else { TEXT_PRIMARY },
    );
    let galley = ui.painter().layout(
        desc.to_string(),
        FontId::proportional(10.5),
        TEXT_MUTED,
        (rect.width() - 24.0).max(60.0),
    );
    ui.painter()
        .galley(Pos2::new(pad_x, rect.top() + 30.0), galley, TEXT_MUTED);
    resp.clicked()
}

/// Interactive Acoustic EQ Curve with gridlines, dB/Hz axis labels, shaded fill & draggable nodes.
fn interactive_eq_graph(ui: &mut Ui, eq: &mut EqSettings) -> (bool, bool) {
    let mut live_dirty = false;
    let mut persist_dirty = false;

    let w = ui.available_width().max(240.0);
    let h = 210.0_f32;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let pad_l = 34.0_f32;
    let pad_r = 12.0_f32;
    let pad_t = 12.0_f32;
    let pad_b = 22.0_f32;
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + pad_l, rect.top() + pad_t),
        Pos2::new(rect.right() - pad_r, rect.bottom() - pad_b),
    );

    let p = ui.painter_at(rect);
    p.rect_filled(rect, Rounding::same(9.0), BG_WELL);
    p.rect_stroke(rect, Rounding::same(9.0), Stroke::new(1.0_f32, BORDER_LINE));

    let min_f = 30.0_f64;
    let max_f = 20000.0_f64;
    let freq_to_x = |f: f64| -> f32 {
        let t = ((f.clamp(min_f, max_f) / min_f).ln() / (max_f / min_f).ln()) as f32;
        plot.left() + t * plot.width()
    };
    let x_to_freq = |x: f32| -> f64 {
        let t = ((x - plot.left()) / plot.width().max(1.0)).clamp(0.0, 1.0) as f64;
        min_f * (max_f / min_f).powf(t)
    };
    let db_to_y = |db: f64| -> f32 {
        let t = ((12.0 - db.clamp(-18.0, 12.0)) / 30.0) as f32;
        plot.top() + t * plot.height()
    };
    let y_to_db = |y: f32| -> f64 {
        let t = ((y - plot.top()) / plot.height().max(1.0)).clamp(0.0, 1.0) as f64;
        12.0 - t * 30.0
    };

    // Horizontal dB gridlines + labels
    for &(db, lbl) in &[
        (12.0, "+12"),
        (6.0, "+6"),
        (0.0, "0 dB"),
        (-6.0, "-6"),
        (-12.0, "-12"),
    ] {
        let y = db_to_y(db);
        let col = if db == 0.0 {
            Color32::from_rgb(56, 68, 86)
        } else {
            Color32::from_rgb(28, 34, 44)
        };
        p.line_segment([Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)], Stroke::new(1.0_f32, col));
        p.text(
            Pos2::new(plot.left() - 5.0, y),
            Align2::RIGHT_CENTER,
            lbl,
            FontId::proportional(9.5),
            TEXT_DIM,
        );
    }

    // Logarithmic Hz gridlines + labels
    for &(f, lbl) in &[
        (50.0, "50"),
        (100.0, "100"),
        (250.0, "250"),
        (500.0, "500"),
        (1000.0, "1k"),
        (2000.0, "2k"),
        (5000.0, "5k"),
        (10000.0, "10k"),
        (16000.0, "16k"),
    ] {
        let x = freq_to_x(f);
        p.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            Stroke::new(1.0_f32, Color32::from_rgb(28, 34, 44)),
        );
        p.text(
            Pos2::new(x, plot.bottom() + 10.0),
            Align2::CENTER_CENTER,
            lbl,
            FontId::proportional(9.5),
            TEXT_DIM,
        );
    }

    // Compute smooth EQ magnitude curve + shaded polygon above -18 dB bottom
    let zero_y = db_to_y(0.0);
    let mut curve_pts = Vec::with_capacity(96);
    for i in 0..=95 {
        let t = (i as f64) / 95.0;
        let f = min_f * (max_f / min_f).powf(t);
        let mut db = 0.0;
        if eq.enabled {
            let hp_r = f / eq.high_pass_hz.max(20.0);
            db += -10.0 * (1.0 + (1.0 / hp_r).powi(4)).log10();
            let lp_r = f / eq.low_pass_hz.max(500.0);
            db += -10.0 * (1.0 + lp_r.powi(4)).log10();
            let oct = (f / eq.presence_freq_hz.max(200.0)).ln() / std::f64::consts::LN_2;
            let bw = 1.0 / eq.presence_q.max(0.4);
            db += eq.presence_gain_db * (-(oct * oct) / (0.65 * bw)).exp();
        }
        curve_pts.push(Pos2::new(freq_to_x(f), db_to_y(db)));
    }

    // Subtle shaded fill under the curve toward 0 dB / plot floor
    let fill_col = if eq.enabled {
        ACCENT_AMBER.linear_multiply(0.16)
    } else {
        TEXT_DIM.linear_multiply(0.08)
    };
    for i in 0..(curve_pts.len() - 1) {
        let a = curve_pts[i];
        let b = curve_pts[i + 1];
        let poly = vec![a, b, Pos2::new(b.x, zero_y), Pos2::new(a.x, zero_y)];
        p.add(Shape::convex_polygon(poly, fill_col, Stroke::NONE));
    }

    let line_col = if eq.enabled {
        ACCENT_AMBER
    } else {
        ACCENT_AMBER.linear_multiply(0.35)
    };
    p.add(Shape::line(curve_pts, Stroke::new(2.2_f32, line_col)));

    // 3 Draggable Handles synced live with EQ controls
    if eq.enabled {
        let hp_pos = Pos2::new(freq_to_x(eq.high_pass_hz), db_to_y(-3.0));
        let pres_pos = Pos2::new(freq_to_x(eq.presence_freq_hz), db_to_y(eq.presence_gain_db));
        let lp_pos = Pos2::new(freq_to_x(eq.low_pass_hz), db_to_y(-3.0));

        let mut handle_node = |id_s: &str, center: Pos2, col: Color32, tip: &str| -> Option<Pos2> {
            let hr = Rect::from_center_size(center, Vec2::new(20.0, 20.0));
            let r = ui.interact(hr, Id::new(id_s), Sense::click_and_drag());
            let hovered = r.hovered() || r.dragged();
            if hovered {
                p.circle_filled(center, 11.0_f32, col.linear_multiply(0.28));
            }
            p.circle_filled(center, 5.5_f32, BG_CARD);
            p.circle_stroke(center, 5.5_f32, Stroke::new(2.2_f32, col));
            let out = if r.dragged() {
                live_dirty = true;
                r.interact_pointer_pos()
            } else {
                None
            };
            if r.drag_stopped() {
                persist_dirty = true;
            }
            r.on_hover_text(tip);
            out
        };

        if let Some(pos) = handle_node(
            "eq_node_hp",
            hp_pos,
            ACCENT_CYAN,
            "Drag horizontally to adjust High-Pass Bass Cut (Hz)",
        ) {
            eq.high_pass_hz = x_to_freq(pos.x).clamp(40.0, 400.0);
        }
        if let Some(pos) = handle_node(
            "eq_node_pres",
            pres_pos,
            ACCENT_AMBER,
            "Drag 2D to adjust Vocal Presence Frequency (Hz) & Gain (dB)",
        ) {
            eq.presence_freq_hz = x_to_freq(pos.x).clamp(600.0, 6000.0);
            eq.presence_gain_db = y_to_db(pos.y).clamp(-6.0, 9.0);
        }
        if let Some(pos) = handle_node(
            "eq_node_lp",
            lp_pos,
            ACCENT_CYAN,
            "Drag horizontally to adjust Low-Pass Ceiling (Hz)",
        ) {
            eq.low_pass_hz = x_to_freq(pos.x).clamp(4000.0, 18000.0);
        }
    }

    (live_dirty, persist_dirty)
}

/// Crisp vector geometric icons (100% immune to missing Unicode glyph boxes).
fn paint_icon(ui: &mut Ui, icon: VectorIcon, size: Vec2, col: Color32) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    draw_vector_icon(ui.painter(), icon, rect, col);
}

fn draw_vector_icon(p: &egui::Painter, icon: VectorIcon, r: Rect, col: Color32) {
    let c = r.center();
    let rad = r.width().min(r.height()) * 0.45;
    let stroke = Stroke::new(1.5_f32, col);
    match icon {
        VectorIcon::WaveLogo => {
            for (dx, h) in [(-rad * 0.65, rad * 0.55), (0.0, rad * 0.95), (rad * 0.65, rad * 0.55)] {
                p.line_segment(
                    [Pos2::new(c.x + dx, c.y - h), Pos2::new(c.x + dx, c.y + h)],
                    Stroke::new(2.2_f32, col),
                );
            }
        }
        VectorIcon::Listen => {
            p.circle_stroke(c, rad * 0.72, stroke);
            p.circle_filled(c, rad * 0.28, col);
        }
        VectorIcon::Sliders => {
            for dy in [-rad * 0.55, 0.0, rad * 0.55] {
                p.line_segment(
                    [Pos2::new(c.x - rad, c.y + dy), Pos2::new(c.x + rad, c.y + dy)],
                    stroke,
                );
            }
            p.circle_filled(Pos2::new(c.x - rad * 0.35, c.y - rad * 0.55), 2.2_f32, col);
            p.circle_filled(Pos2::new(c.x + rad * 0.40, c.y), 2.2_f32, col);
            p.circle_filled(Pos2::new(c.x - rad * 0.15, c.y + rad * 0.55), 2.2_f32, col);
        }
        VectorIcon::Speakers => {
            let box_r = Rect::from_center_size(c, Vec2::new(rad * 1.45, rad * 1.85));
            p.rect_stroke(box_r, Rounding::same(2.0), stroke);
            p.circle_stroke(Pos2::new(c.x, c.y + rad * 0.25), rad * 0.38, stroke);
            p.circle_filled(Pos2::new(c.x, c.y - rad * 0.42), 1.5_f32, col);
        }
        VectorIcon::Movie => {
            let box_r = Rect::from_center_size(c, Vec2::new(rad * 1.9, rad * 1.45));
            p.rect_stroke(box_r, Rounding::same(2.0), stroke);
            let tri = vec![
                Pos2::new(c.x - rad * 0.28, c.y - rad * 0.35),
                Pos2::new(c.x + rad * 0.42, c.y),
                Pos2::new(c.x - rad * 0.28, c.y + rad * 0.35),
            ];
            p.add(Shape::convex_polygon(tri, col, Stroke::NONE));
        }
        VectorIcon::Test => {
            let pts = vec![
                Pos2::new(c.x - rad, c.y),
                Pos2::new(c.x - rad * 0.35, c.y),
                Pos2::new(c.x - rad * 0.10, c.y - rad * 0.75),
                Pos2::new(c.x + rad * 0.20, c.y + rad * 0.75),
                Pos2::new(c.x + rad * 0.45, c.y),
                Pos2::new(c.x + rad, c.y),
            ];
            p.add(Shape::line(pts, stroke));
        }
        VectorIcon::Play => {
            let tri = vec![
                Pos2::new(c.x - rad * 0.45, c.y - rad * 0.65),
                Pos2::new(c.x + rad * 0.65, c.y),
                Pos2::new(c.x - rad * 0.45, c.y + rad * 0.65),
            ];
            p.add(Shape::convex_polygon(tri, col, Stroke::NONE));
        }
        VectorIcon::Pause => {
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x - rad * 0.35, c.y), Vec2::new(rad * 0.38, rad * 1.3)),
                Rounding::same(1.0),
                col,
            );
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x + rad * 0.35, c.y), Vec2::new(rad * 0.38, rad * 1.3)),
                Rounding::same(1.0),
                col,
            );
        }
        VectorIcon::Stop => {
            p.rect_filled(
                Rect::from_center_size(c, Vec2::new(rad * 1.2, rad * 1.2)),
                Rounding::same(1.5),
                col,
            );
        }
        VectorIcon::Unmute => {
            let cone = vec![
                Pos2::new(c.x - rad * 0.85, c.y - rad * 0.30),
                Pos2::new(c.x - rad * 0.35, c.y - rad * 0.30),
                Pos2::new(c.x + rad * 0.22, c.y - rad * 0.72),
                Pos2::new(c.x + rad * 0.22, c.y + rad * 0.72),
                Pos2::new(c.x - rad * 0.35, c.y + rad * 0.30),
                Pos2::new(c.x - rad * 0.85, c.y + rad * 0.30),
            ];
            p.add(Shape::convex_polygon(cone, col, Stroke::NONE));
            p.line_segment(
                [Pos2::new(c.x + rad * 0.58, c.y - rad * 0.38), Pos2::new(c.x + rad * 0.58, c.y + rad * 0.38)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(c.x + rad * 0.90, c.y - rad * 0.62), Pos2::new(c.x + rad * 0.90, c.y + rad * 0.62)],
                stroke,
            );
        }
        VectorIcon::Mute => {
            let cone = vec![
                Pos2::new(c.x - rad * 0.85, c.y - rad * 0.30),
                Pos2::new(c.x - rad * 0.35, c.y - rad * 0.30),
                Pos2::new(c.x + rad * 0.15, c.y - rad * 0.68),
                Pos2::new(c.x + rad * 0.15, c.y + rad * 0.68),
                Pos2::new(c.x - rad * 0.35, c.y + rad * 0.30),
                Pos2::new(c.x - rad * 0.85, c.y + rad * 0.30),
            ];
            p.add(Shape::convex_polygon(cone, col, Stroke::NONE));
            p.line_segment(
                [Pos2::new(c.x + rad * 0.35, c.y - rad * 0.35), Pos2::new(c.x + rad * 0.95, c.y + rad * 0.35)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(c.x + rad * 0.95, c.y - rad * 0.35), Pos2::new(c.x + rad * 0.35, c.y + rad * 0.35)],
                stroke,
            );
        }
        VectorIcon::Refresh => {
            p.circle_stroke(c, rad * 0.72, stroke);
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x + rad * 0.65, c.y), Vec2::new(rad * 0.5, rad * 0.5)),
                Rounding::ZERO,
                BG_CONTROL,
            );
            p.line_segment(
                [Pos2::new(c.x + rad * 0.35, c.y - rad * 0.55), Pos2::new(c.x + rad * 0.85, c.y - rad * 0.25)],
                stroke,
            );
        }
        VectorIcon::Swap => {
            p.line_segment([Pos2::new(c.x - rad, c.y - rad * 0.35), Pos2::new(c.x + rad, c.y - rad * 0.35)], stroke);
            p.line_segment([Pos2::new(c.x + rad * 0.45, c.y - rad * 0.70), Pos2::new(c.x + rad, c.y - rad * 0.35)], stroke);
            p.line_segment([Pos2::new(c.x - rad, c.y + rad * 0.35), Pos2::new(c.x + rad, c.y + rad * 0.35)], stroke);
            p.line_segment([Pos2::new(c.x - rad * 0.45, c.y + rad * 0.70), Pos2::new(c.x - rad, c.y + rad * 0.35)], stroke);
        }
        VectorIcon::Fullscreen => {
            let s = rad * 0.75;
            p.line_segment([Pos2::new(c.x - s, c.y - s), Pos2::new(c.x - s * 0.3, c.y - s)], stroke);
            p.line_segment([Pos2::new(c.x - s, c.y - s), Pos2::new(c.x - s, c.y - s * 0.3)], stroke);
            p.line_segment([Pos2::new(c.x + s, c.y + s), Pos2::new(c.x + s * 0.3, c.y + s)], stroke);
            p.line_segment([Pos2::new(c.x + s, c.y + s), Pos2::new(c.x + s, c.y + s * 0.3)], stroke);
        }
        VectorIcon::Warning => {
            let tri = vec![
                Pos2::new(c.x, c.y - rad * 0.85),
                Pos2::new(c.x + rad * 0.88, c.y + rad * 0.72),
                Pos2::new(c.x - rad * 0.88, c.y + rad * 0.72),
            ];
            p.add(Shape::closed_line(tri, stroke));
            p.line_segment([Pos2::new(c.x, c.y - rad * 0.25), Pos2::new(c.x, c.y + rad * 0.22)], stroke);
            p.circle_filled(Pos2::new(c.x, c.y + rad * 0.45), 1.3_f32, col);
        }
        VectorIcon::Info => {
            p.circle_stroke(c, rad * 0.88, stroke);
            p.circle_filled(Pos2::new(c.x, c.y - rad * 0.38), 1.3_f32, col);
            p.line_segment([Pos2::new(c.x, c.y - rad * 0.05), Pos2::new(c.x, c.y + rad * 0.48)], stroke);
        }
    }
}

fn format_db(db: f32) -> String {
    if db <= -59.5 {
        "-inf dB".to_string()
    } else if db > 0.05 {
        format!("+{:.1} dB", db)
    } else {
        format!("{:.1} dB", db)
    }
}

fn fmt_time(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wired_only_telemetry() -> EngineTelemetry {
        let mut t = EngineTelemetry::default();
        t.active_external_id = "ext-hp".to_string();
        t.external_device_name = "Headphones (Realtek(R) Audio)".to_string();
        t.active_center_id = "lap-spkr".to_string();
        t.center_device_name = "Speakers (Realtek(R) Audio)".to_string();
        t
    }

    #[test]
    fn test_dynamic_visibility_zero_bluetooth() {
        let t = wired_only_telemetry();
        let s = AppSettings::default();
        let slots = collect_connected_speaker_slots(&t, &s);
        let meters = collect_active_meter_rows(&t, &s);

        assert_eq!(slots, vec![SelectedSpeaker::ExtLeft, SelectedSpeaker::Center, SelectedSpeaker::ExtRight]);
        assert_eq!(meters.len(), 3);
        assert_eq!(connected_physical_count(&t, &s), 2);
        assert!(!any_bt_connected(&t, &s, &[]));
    }

    #[test]
    fn test_dynamic_visibility_one_bluetooth_only() {
        let mut t = wired_only_telemetry();
        t.active_rear_id = "bt-jbl".to_string();
        t.rear_device_name = "JBL Flip 6 (Bluetooth)".to_string();
        let s = AppSettings::default();

        let slots = collect_connected_speaker_slots(&t, &s);
        let meters = collect_active_meter_rows(&t, &s);

        assert_eq!(
            slots,
            vec![
                SelectedSpeaker::RearLeft,
                SelectedSpeaker::ExtLeft,
                SelectedSpeaker::Center,
                SelectedSpeaker::ExtRight
            ]
        );
        assert_eq!(meters.len(), 4);
        assert_eq!(meters[3].label, "JBL Flip 6");
        assert_eq!(short_device_label("Headphones (BT SPEAKER Stereo)", "BT"), "BT SPEAKER");
        assert_eq!(short_device_label("Headphones (Realtek(R) Audio)", "HP"), "Realtek Headphon..");
        assert_eq!(short_device_label("Speakers (Realtek(R) Audio)", "Lap"), "Realtek Speakers");
        assert_eq!(connected_physical_count(&t, &s), 3);
        assert!(any_bt_connected(&t, &s, &[]));
    }

    #[test]
    fn test_dynamic_visibility_all_connected_and_disabled() {
        let mut t = wired_only_telemetry();
        t.active_rear_id = "bt-1".to_string();
        t.rear_device_name = "BT SPEAKER".to_string();
        t.active_rear_right_id = "bt-2".to_string();
        t.rear_right_device_name = "TR-SP912".to_string();
        t.active_woofer_id = "bt-3".to_string();
        t.woofer_device_name = "2- X1 Cube".to_string();
        let mut s = AppSettings::default();

        assert_eq!(collect_connected_speaker_slots(&t, &s).len(), 6);
        assert_eq!(collect_active_meter_rows(&t, &s).len(), 6);
        assert_eq!(connected_physical_count(&t, &s), 5);

        // Disabling rear removes rear cards/meters while keeping connected woofer visible
        s.enable_rear = false;
        let slots = collect_connected_speaker_slots(&t, &s);
        let meters = collect_active_meter_rows(&t, &s);
        assert!(!slots.contains(&SelectedSpeaker::RearLeft));
        assert!(!slots.contains(&SelectedSpeaker::RearRight));
        assert!(slots.contains(&SelectedSpeaker::Woofer));
        assert_eq!(meters.len(), 4);
    }
}
