use std::collections::BTreeMap;

use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Frame, Id, Label, Layout, Margin, Pos2,
    Rect, RichText, Rounding, ScrollArea, Sense, Shape, Stroke, Ui, Vec2,
};

use crate::app_ui::{
    draw_vector_icon, paint_ambient_silk_waves, VectorIcon, ACCENT_AMBER, ACCENT_CYAN, BG_APP,
    BG_CARD, BG_CARD_LOW, BG_CONTROL, BG_HOVER, BG_SUBCARD, BG_WELL, BORDER_LINE, ON_PRIMARY,
    STATUS_SUCCESS, TEXT_DIM, TEXT_MUTED, TEXT_PRIMARY,
};
use crate::audio_router::{estimate_picks_alignment, SetupPreviewTiming};
use crate::brand_icon::paint_studio_brand_mark;
use crate::models::{
    AppSettings, AudioDeviceInfo, ConfiguredSpeakerPick, LayoutProfile, OutputBus, SpeakerRole,
};

const BG_CTRL: Color32 = BG_CONTROL;
const BORDER_HOVER: Color32 = BG_HOVER;
const STATUS_GREEN: Color32 = STATUS_SUCCESS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PickerStep {
    ChooseProfile,
    PlaceSpeakers,
}

#[derive(Clone, Debug)]
pub enum ProfilePickerAction {
    None,
    RefreshDevices,
    SetDeviceChannels {
        device_id: String,
        bt_mac: String,
        channels: i32,
    },
    OpenInstructions,
    OpenDeviceSetup,
    OpenMobileConnect,
    TestDeviceTone(String, SpeakerRole, OutputBus),
    StopTone,
    ToggleSyncClap(bool),
    ApplyAndOpenDashboard {
        profile: LayoutProfile,
        picks: Vec<ConfiguredSpeakerPick>,
        preferred_count: u8,
        strict_sub_only: bool,
        sub_crossover_hz: f64,
        ask_on_launch: bool,
    },
    SkipToDashboard {
        ask_on_launch: bool,
    },
}

pub struct ProfilePickerState {
    pub visible: bool,
    pub step: PickerStep,
    pub selected_profile: LayoutProfile,
    pub target_speaker_count: usize,
    pub active_slot: SpeakerRole,
    pub assignments: Vec<ConfiguredSpeakerPick>,
    pub strict_sub_only: bool,
    pub sub_crossover_hz: f64,
    pub ask_on_launch: bool,
    pub testing_device_id: String,
    pub sync_clap_playing: bool,
    pub show_stereo_center: bool,
    pub usb_phone_hint: Option<crate::mobile_bridge::UsbPhoneStatus>,
}

impl ProfilePickerState {
    pub fn new(settings: &AppSettings, devices: &[AudioDeviceInfo]) -> Self {
        let avail = clean_available_speakers(devices);
        let init_count = if settings.preferred_speaker_count > 0 {
            settings.preferred_speaker_count as usize
        } else {
            avail.len().max(2)
        };
        let show_stereo_center = settings
            .configured_speakers
            .iter()
            .any(|p| p.role == SpeakerRole::Center)
            || (settings.enable_laptop_speaker && settings.laptop_speaker_role == SpeakerRole::Center);
        let mut st = Self {
            visible: settings.ask_profile_on_launch || !settings.device_configured,
            step: PickerStep::ChooseProfile,
            selected_profile: settings.layout_profile,
            target_speaker_count: init_count,
            active_slot: SpeakerRole::FrontLeft,
            assignments: settings.configured_speakers.clone(),
            strict_sub_only: settings.strict_sub_only,
            sub_crossover_hz: settings.woofer_crossover_hz.clamp(45.0, 200.0),
            ask_on_launch: settings.ask_profile_on_launch,
            testing_device_id: String::new(),
            sync_clap_playing: false,
            show_stereo_center,
            usb_phone_hint: None,
        };
        st.prune_unavailable(&avail);
        st
    }

    pub fn open(&mut self, settings: &AppSettings, devices: &[AudioDeviceInfo]) {
        let avail = clean_available_speakers(devices);
        self.visible = true;
        self.step = PickerStep::ChooseProfile;
        self.selected_profile = settings.layout_profile;
        self.strict_sub_only = settings.strict_sub_only;
        self.sub_crossover_hz = settings.woofer_crossover_hz.clamp(45.0, 200.0);
        self.ask_on_launch = settings.ask_profile_on_launch;
        self.testing_device_id.clear();
        self.sync_clap_playing = false;
        self.target_speaker_count = if settings.preferred_speaker_count > 0 {
            settings.preferred_speaker_count as usize
        } else {
            avail.len().max(2)
        };
        if !settings.configured_speakers.is_empty() {
            self.assignments = settings.configured_speakers.clone();
            self.prune_unavailable(&avail);
        } else {
            self.assignments = auto_assign_for_profile(settings.layout_profile, &avail, self.target_speaker_count);
        }
        self.show_stereo_center = self.assignments.iter().any(|p| p.role == SpeakerRole::Center);
    }

    pub fn sync_with_devices(&mut self, devices: &[AudioDeviceInfo]) {
        let avail = clean_available_speakers(devices);
        self.prune_unavailable(&avail);
    }

    fn prune_unavailable(&mut self, avail: &[AudioDeviceInfo]) {
        self.assignments.retain(|pick| {
            avail.iter().any(|d| {
                d.id.eq_ignore_ascii_case(&pick.device_id)
                    || (!pick.bt_mac.is_empty()
                        && !d.bt_mac.is_empty()
                        && d.bt_mac.eq_ignore_ascii_case(&pick.bt_mac))
            })
        });
        for pick in &mut self.assignments {
            if let Some(d) = avail.iter().find(|d| {
                d.id.eq_ignore_ascii_case(&pick.device_id)
                    || (!pick.bt_mac.is_empty()
                        && !d.bt_mac.is_empty()
                        && d.bt_mac.eq_ignore_ascii_case(&pick.bt_mac))
            }) {
                pick.device_id = d.id.clone();
                pick.device_name = d.name.clone();
                pick.is_bluetooth = d.is_bluetooth;
                pick.bt_mac = d.bt_mac.clone();
            }
        }
    }

    pub fn render(
        &mut self,
        ctx: &egui::Context,
        settings: &AppSettings,
        devices: &[AudioDeviceInfo],
        reduced_motion: bool,
    ) -> ProfilePickerAction {
        let avail = clean_available_speakers(devices);
        let hfp_only_bt = devices.iter().any(|d| {
            d.flow == "render"
                && d.is_active()
                && d.is_bluetooth
                && d.bt_profile.contains("HFP")
        });
        let mut action = ProfilePickerAction::None;

        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(20.0, 14.0)))
            .show(ctx, |ui| {
                let r = ui.max_rect();
                paint_ambient_silk_waves(ui.painter_at(r), r, true);
                paint_ambient_silk_waves(ui.painter_at(r), r, false);
                match self.step {
                    PickerStep::ChooseProfile => {
                        action = self.render_choose_profile(ui, settings, &avail, hfp_only_bt, reduced_motion);
                    }
                    PickerStep::PlaceSpeakers => {
                        action = self.render_place_speakers(ui, settings, &avail, hfp_only_bt, reduced_motion);
                    }
                }
            });

        action
    }

    fn render_choose_profile(
        &mut self,
        ui: &mut Ui,
        settings: &AppSettings,
        avail: &[AudioDeviceInfo],
        hfp_only_bt: bool,
        reduced_motion: bool,
    ) -> ProfilePickerAction {
        let mut action = ProfilePickerAction::None;
        let wired_cnt = avail.iter().filter(|d| !d.is_bluetooth && !d.is_laptop_hint).count();
        let built_cnt = avail.iter().filter(|d| !d.is_bluetooth && d.is_laptop_hint).count();
        let bt_cnt = avail.iter().filter(|d| d.is_bluetooth).count();

        let total_w = ui.available_width().min(1090.0).max(360.0);
        let side_pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
        let top_pad = ((ui.available_height() - 620.0) * 0.34).max(6.0);

        let (rec_profile, rec_reason) = recommend_profile_for_devices(avail);

        ui.horizontal(|ui| {
            if side_pad > 0.0 {
                ui.add_space(side_pad);
            }
            ui.allocate_ui_with_layout(
                Vec2::new(total_w, ui.available_height()),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.add_space(top_pad);

                    // Top header bar
                    ui.horizontal(|ui| {
                        let t_now = ui.ctx().input(|i| i.time) as f32;
                        paint_studio_brand_mark(ui, "picker_logo", Vec2::new(36.0, 36.0), bt_cnt > 0, t_now, reduced_motion);
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("Choose Your Speaker Setup")
                                    .size(20.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("Pick how to combine your connected wired, built-in, and Bluetooth speakers")
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                        let mob_cnt = avail.iter().filter(|d| d.is_mobile).count();
                        let usb_ready = self
                            .usb_phone_hint
                            .as_ref()
                            .map_or(false, |u| u.is_any_usb_connected());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_pill_btn(ui, Some(VectorIcon::Headphones), "Bluetooth / Scan", ACCENT_CYAN, false) {
                                action = ProfilePickerAction::OpenDeviceSetup;
                            }
                            let (mob_lbl, mob_col, mob_hi) = if mob_cnt > 0 {
                                (format!("Mobile ({mob_cnt})"), STATUS_GREEN, true)
                            } else if usb_ready {
                                ("Mobile (USB)".to_string(), ACCENT_AMBER, true)
                            } else {
                                ("Mobile Phone".to_string(), ACCENT_CYAN, false)
                            };
                            if icon_pill_btn(
                                ui,
                                Some(VectorIcon::Speakers),
                                &mob_lbl,
                                mob_col,
                                mob_hi,
                            ) {
                                action = ProfilePickerAction::OpenMobileConnect;
                            }
                            if icon_pill_btn(ui, Some(VectorIcon::Refresh), "Refresh", TEXT_MUTED, false) {
                                action = ProfilePickerAction::RefreshDevices;
                            }
                            if icon_pill_btn(ui, Some(VectorIcon::Info), "Instructions", TEXT_MUTED, false) {
                                action = ProfilePickerAction::OpenInstructions;
                            }
                        });
                    });

                    ui.add_space(10.0);

                    // Live connected devices + channel summary + Recommended setup pill strip
                    Frame::none()
                        .fill(BG_CARD_LOW)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .rounding(Rounding::same(10.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (dr, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                                let dot_col = if avail.is_empty() { ACCENT_AMBER } else { STATUS_GREEN };
                                ui.painter().circle_filled(dr.center(), 3.6, dot_col);
                                ui.add(
                                    Label::new(
                                        RichText::new(format_channel_summary(avail, wired_cnt, built_cnt, bt_cnt))
                                            .size(11.6)
                                            .color(TEXT_PRIMARY),
                                    )
                                    .truncate(),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    Frame::none()
                                        .fill(ACCENT_AMBER.linear_multiply(0.14))
                                        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.65)))
                                        .inner_margin(Margin::symmetric(9.0, 3.0))
                                        .rounding(Rounding::same(99.0))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!("Recommended: {}", rec_profile.label()))
                                                    .size(10.8)
                                                    .strong()
                                                    .color(ACCENT_AMBER),
                                            );
                                        });
                                });
                            });
                            if hfp_only_bt && bt_cnt == 0 {
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new("Tip: Bluetooth headset is currently in Hands-Free mode (click Bluetooth / Scan to enable A2DP Stereo).")
                                        .size(10.8)
                                        .color(ACCENT_AMBER),
                                );
                            }
                        });

                    ui.add_space(12.0);

                    // 2 x 3 Profile Selection Cards with Image 2 diagrams + Recommended star pill
                    let row1 = [
                        (LayoutProfile::Auto, ACCENT_CYAN, "INSTANT SETUP"),
                        (LayoutProfile::CombineAllMono, STATUS_GREEN, "SKIPS PLACEMENT -> DASHBOARD"),
                        (LayoutProfile::Stereo20, ACCENT_CYAN, "VISUAL L / R + OPTIONAL CENTER"),
                    ];
                    let row2 = [
                        (LayoutProfile::Surround51, ACCENT_AMBER, "5.1 DIAGRAM + MULTI-DEVICE"),
                        (LayoutProfile::Surround71, ACCENT_AMBER, "7.1 DIAGRAM + MULTI-DEVICE"),
                        (LayoutProfile::Custom, ACCENT_CYAN, "PLACE OR STACK ON ANY CHANNEL"),
                    ];

                    for row in [row1, row2] {
                        ui.columns(3, |cols| {
                            for (idx, (prof, accent, badge)) in row.iter().enumerate() {
                                let is_saved = settings.device_configured && settings.layout_profile == *prof;
                                let is_rec = *prof == rec_profile && !avail.is_empty();
                                let rec_hint = if is_rec { Some(rec_reason.as_str()) } else { None };
                                if profile_card(&mut cols[idx], *prof, badge, *accent, is_saved, rec_hint) {
                                    self.selected_profile = *prof;
                                    match *prof {
                                        LayoutProfile::Auto => {
                                            let picks = auto_assign_for_profile(LayoutProfile::Auto, avail, avail.len());
                                            self.assignments = picks.clone();
                                            action = ProfilePickerAction::ApplyAndOpenDashboard {
                                                profile: LayoutProfile::Auto,
                                                picks,
                                                preferred_count: avail.len().min(16) as u8,
                                                strict_sub_only: self.strict_sub_only,
                                                sub_crossover_hz: self.sub_crossover_hz,
                                                ask_on_launch: self.ask_on_launch,
                                            };
                                        }
                                        LayoutProfile::CombineAllMono => {
                                            let picks = auto_assign_for_profile(LayoutProfile::CombineAllMono, avail, avail.len());
                                            self.assignments = picks.clone();
                                            action = ProfilePickerAction::ApplyAndOpenDashboard {
                                                profile: LayoutProfile::CombineAllMono,
                                                picks,
                                                preferred_count: avail.len().min(16) as u8,
                                                strict_sub_only: self.strict_sub_only,
                                                sub_crossover_hz: self.sub_crossover_hz,
                                                ask_on_launch: self.ask_on_launch,
                                            };
                                        }
                                        LayoutProfile::Stereo20 => {
                                            self.target_speaker_count = avail.len().max(2);
                                            self.assignments = auto_assign_for_profile(LayoutProfile::Stereo20, avail, self.target_speaker_count);
                                            self.show_stereo_center = self.assignments.iter().any(|p| p.role == SpeakerRole::Center);
                                            self.active_slot = SpeakerRole::FrontLeft;
                                            self.step = PickerStep::PlaceSpeakers;
                                        }
                                        LayoutProfile::Surround51 => {
                                            self.target_speaker_count = avail.len().clamp(2, 6);
                                            self.assignments = auto_assign_for_profile(LayoutProfile::Surround51, avail, self.target_speaker_count);
                                            self.active_slot = SpeakerRole::FrontLeft;
                                            self.step = PickerStep::PlaceSpeakers;
                                        }
                                        LayoutProfile::Surround71 => {
                                            self.target_speaker_count = avail.len().clamp(2, 8);
                                            self.assignments = auto_assign_for_profile(LayoutProfile::Surround71, avail, self.target_speaker_count);
                                            self.active_slot = SpeakerRole::FrontLeft;
                                            self.step = PickerStep::PlaceSpeakers;
                                        }
                                        LayoutProfile::Custom => {
                                            self.target_speaker_count = avail.len().max(2);
                                            if self.assignments.is_empty() {
                                                self.assignments = auto_assign_for_profile(LayoutProfile::Custom, avail, self.target_speaker_count);
                                            }
                                            self.active_slot = SpeakerRole::FrontLeft;
                                            self.step = PickerStep::PlaceSpeakers;
                                        }
                                    }
                                }
                            }
                        });
                        ui.add_space(10.0);
                    }

                    // Bottom bar: Amber Checkbox left + Honey Gold CTA right (Image 2)
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        mini_checkbox(ui, "pk_ask_launch", &mut self.ask_on_launch, ACCENT_AMBER);
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Ask me which speaker profile to use every time I open CenterStage")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if settings.device_configured {
                                let skip_btn = egui::Button::new(
                                    RichText::new("Skip to Dashboard ->")
                                        .size(12.4)
                                        .strong()
                                        .color(ON_PRIMARY),
                                )
                                .fill(ACCENT_AMBER)
                                .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
                                .rounding(Rounding::same(9.0))
                                .min_size(Vec2::new(0.0, 34.0));
                                if ui.add(skip_btn).clicked() {
                                    action = ProfilePickerAction::SkipToDashboard {
                                        ask_on_launch: self.ask_on_launch,
                                    };
                                }
                            }
                        });
                    });
                },
            );
        });

        action
    }

    fn render_place_speakers(
        &mut self,
        ui: &mut Ui,
        settings: &AppSettings,
        avail: &[AudioDeviceInfo],
        hfp_only_bt: bool,
        reduced_motion: bool,
    ) -> ProfilePickerAction {
        let mut action = ProfilePickerAction::None;

        // Top Bar
        Frame::none()
            .fill(BG_CARD_LOW)
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(14.0, 8.0))
            .rounding(Rounding::same(11.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if pill_btn(ui, "< Profiles", TEXT_MUTED, false) {
                        if !self.testing_device_id.is_empty() || self.sync_clap_playing {
                            self.testing_device_id.clear();
                            self.sync_clap_playing = false;
                            action = ProfilePickerAction::StopTone;
                        }
                        self.step = PickerStep::ChooseProfile;
                    }
                    ui.add_space(6.0);
                    let t_now = ui.ctx().input(|i| i.time) as f32;
                    paint_studio_brand_mark(ui, "place_logo", Vec2::new(24.0, 24.0), false, t_now, reduced_motion);
                    ui.label(
                        RichText::new(self.selected_profile.label())
                            .size(15.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    if matches!(self.selected_profile, LayoutProfile::Surround51 | LayoutProfile::Surround71) {
                        ui.add_space(10.0);
                        ui.label(RichText::new("Speakers:").size(11.5).color(TEXT_MUTED));
                        let counts: &[usize] = if self.selected_profile == LayoutProfile::Surround51 {
                            &[2, 3, 4, 5, 6]
                        } else {
                            &[2, 3, 4, 5, 6, 7, 8]
                        };
                        for &c in counts {
                            let active = self.target_speaker_count == c;
                            if count_chip(ui, c, active) {
                                self.target_speaker_count = c;
                                self.assignments = auto_assign_for_profile(self.selected_profile, avail, c);
                            }
                        }
                    } else if self.selected_profile == LayoutProfile::Stereo20 {
                        ui.add_space(10.0);
                        let c_lbl = if self.show_stereo_center { "Center Added" } else { "+ Add Center" };
                        if pill_btn(ui, c_lbl, ACCENT_AMBER, self.show_stereo_center) {
                            self.show_stereo_center = !self.show_stereo_center;
                            if self.show_stereo_center {
                                self.active_slot = SpeakerRole::Center;
                            } else {
                                self.assignments.retain(|p| p.role != SpeakerRole::Center);
                                if self.active_slot == SpeakerRole::Center {
                                    self.active_slot = SpeakerRole::FrontLeft;
                                }
                            }
                        }
                    }

                    let mob_cnt = avail.iter().filter(|d| d.is_mobile).count();
                    let usb_ready = self
                        .usb_phone_hint
                        .as_ref()
                        .map_or(false, |u| u.is_any_usb_connected());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let total_ch: i32 = avail.iter().map(|d| d.channels.max(1)).sum();
                        if pill_btn(ui, "Bluetooth / Scan", ACCENT_CYAN, false) {
                            action = ProfilePickerAction::OpenDeviceSetup;
                        }
                        let (mob_lbl, mob_col, mob_hi) = if mob_cnt > 0 {
                            (format!("Mobile ({mob_cnt})"), STATUS_GREEN, true)
                        } else if usb_ready {
                            ("Mobile (USB)".to_string(), ACCENT_AMBER, true)
                        } else {
                            ("Mobile Phone".to_string(), ACCENT_CYAN, false)
                        };
                        if pill_btn(ui, &mob_lbl, mob_col, mob_hi) {
                            action = ProfilePickerAction::OpenMobileConnect;
                        }
                        if pill_btn(ui, "Refresh", TEXT_MUTED, false) {
                            action = ProfilePickerAction::RefreshDevices;
                        }
                        if !avail.is_empty() {
                            Frame::none()
                                .fill(BG_WELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                .inner_margin(Margin::symmetric(9.0, 4.0))
                                .rounding(Rounding::same(99.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("{} spk · {} ch", avail.len(), total_ch))
                                            .size(10.8)
                                            .family(FontFamily::Monospace)
                                            .color(TEXT_MUTED),
                                    );
                                })
                                .response
                                .on_hover_text(format_channel_summary(avail, 0, 0, 0));
                        }
                    });
                });
            });

        ui.add_space(10.0);

        // Main Split Area: Left Visual Room Stage (~56%) | Right Available Device Picker (~44%)
        let bottom_reserve = 74.0_f32;
        let main_h = (ui.available_height() - bottom_reserve).max(260.0);
        let full_w = ui.available_width();
        let left_w = (full_w * 0.56).max(320.0);
        let right_w = (full_w - left_w - 12.0).max(260.0);

        ui.horizontal(|ui| {
            // Left: Visual Room Diagram
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, main_h),
                Layout::top_down(Align::LEFT),
                |ui| {
                    Frame::none()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(14.0))
                        .rounding(Rounding::same(12.0))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(left_w - 28.0, main_h - 28.0));
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Visual Speaker Layout")
                                        .size(13.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new("Click any speaker to assign or stack devices")
                                            .size(11.0)
                                            .color(TEXT_MUTED),
                                    );
                                });
                            });
                            ui.add_space(8.0);
                            let stage_h = (main_h - 80.0).max(210.0);
                            self.render_visual_room_stage(ui, stage_h);
                        });
                },
            );

            ui.add_space(12.0);

            // Right: Available Device Picker for the active clicked speaker slot
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, main_h),
                Layout::top_down(Align::LEFT),
                |ui| {
                    Frame::none()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(14.0))
                        .rounding(Rounding::same(12.0))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(right_w - 28.0, main_h - 28.0));
                            let assigned_here = self.assignments.iter().filter(|p| p.role == self.active_slot).count();
                            ui.horizontal(|ui| {
                                let role_col = role_accent(self.active_slot);
                                ui.label(
                                    RichText::new(self.active_slot.label())
                                        .size(13.8)
                                        .strong()
                                        .color(role_col),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{assigned_here} assigned"))
                                            .size(11.0)
                                            .color(TEXT_MUTED),
                                    );
                                });
                            });
                            ui.label(
                                RichText::new("Assign L, R, or L+R — one stereo speaker can feed multiple channels, and multiple speakers can share one channel.")
                                    .size(10.8)
                                    .color(TEXT_MUTED),
                            );

                            // Dedicated Pure Bass / Acoustic Resonance card when Sub / LFE is selected
                            if self.active_slot == SpeakerRole::Subwoofer {
                                ui.add_space(8.0);
                                Frame::none()
                                    .fill(BG_WELL)
                                    .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.55)))
                                    .inner_margin(Margin::symmetric(10.0, 8.0))
                                    .rounding(Rounding::same(9.0))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            mini_toggle(ui, "pk_strict_sub", &mut self.strict_sub_only, ACCENT_AMBER);
                                            ui.add_space(4.0);
                                            ui.label(
                                                RichText::new("Pure Sub / Boom Only (no vocals or mids)")
                                                    .size(11.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                        });
                                        ui.add_space(4.0);
                                        let max_hz = if self.strict_sub_only { 105.0 } else { 200.0 };
                                        if self.sub_crossover_hz > max_hz {
                                            self.sub_crossover_hz = max_hz;
                                        }
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new("Bass Cutoff").size(11.0).color(TEXT_MUTED));
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                ui.label(
                                                    RichText::new(format!("{:.0} Hz", self.sub_crossover_hz))
                                                        .size(11.2)
                                                        .family(FontFamily::Monospace)
                                                        .color(ACCENT_AMBER),
                                                );
                                            });
                                        });
                                        ui.add(
                                            egui::Slider::new(&mut self.sub_crossover_hz, 40.0..=max_hz)
                                                .show_value(false),
                                        );
                                    });
                            }

                            ui.add_space(8.0);

                            let mob_cnt = avail.iter().filter(|d| d.is_mobile).count();
                            let usb_ready = self
                                .usb_phone_hint
                                .as_ref()
                                .map_or(false, |u| u.is_any_usb_connected());

                            if avail.is_empty() && !usb_ready {
                                Frame::none()
                                    .fill(BG_WELL)
                                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                    .inner_margin(Margin::same(12.0))
                                    .rounding(Rounding::same(9.0))
                                    .show(ui, |ui| {
                                        ui.add(
                                            Label::new(
                                                RichText::new("No active speakers found. Plug in wired speakers or click Bluetooth / Scan to enable A2DP audio.")
                                                    .size(11.5)
                                                    .color(TEXT_MUTED),
                                            )
                                            .wrap(),
                                        );
                                    });
                            } else {
                                let timing_map = preview_map(settings, avail, &self.assignments, self.strict_sub_only, self.sub_crossover_hz);
                                let scroll_h = (ui.available_height() - 4.0).max(120.0);
                                ScrollArea::vertical()
                                    .id_salt("pk_device_list")
                                    .max_height(scroll_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        for dev in avail {
                                            let dev_picks: Vec<ConfiguredSpeakerPick> = self
                                                .assignments
                                                .iter()
                                                .filter(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
                                                .cloned()
                                                .collect();
                                            let active_buses: Vec<OutputBus> = dev_picks
                                                .iter()
                                                .filter(|p| p.role == self.active_slot)
                                                .map(|p| p.output_bus)
                                                .collect();
                                            let other_picks: Vec<&ConfiguredSpeakerPick> = dev_picks
                                                .iter()
                                                .filter(|p| p.role != self.active_slot)
                                                .collect();
                                            let in_active_slot = !active_buses.is_empty();
                                            let is_testing = !self.testing_device_id.is_empty()
                                                && self.testing_device_id.eq_ignore_ascii_case(&dev.id);
                                            let timing = timing_map.get(&dev.id.to_ascii_lowercase());
                                            let is_stereo = dev.channels != 1;
                                            let test_bus = active_buses.first().copied().unwrap_or(OutputBus::Both);

                                            let row_bg = if in_active_slot {
                                                Color32::from_rgb(42, 33, 24)
                                            } else {
                                                BG_CARD_LOW
                                            };
                                            let row_border = if in_active_slot {
                                                role_accent(self.active_slot)
                                            } else {
                                                BORDER_LINE
                                            };

                                            Frame::none()
                                                .fill(row_bg)
                                                .stroke(Stroke::new(if in_active_slot { 1.4_f32 } else { 1.0_f32 }, row_border))
                                                .inner_margin(Margin::symmetric(10.0, 8.0))
                                                .rounding(Rounding::same(9.0))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        let kind_txt = if dev.is_mobile {
                                                            "Mobile Wi-Fi"
                                                        } else if dev.is_bluetooth {
                                                            "BT A2DP"
                                                        } else if dev.is_laptop_hint {
                                                            "Built-in"
                                                        } else {
                                                            "Wired"
                                                        };
                                                        let ch_txt = if dev.channels >= 6 {
                                                            format!("{}-ch Surround", dev.channels)
                                                        } else if dev.channels == 2 || dev.channels == 0 {
                                                            "2-ch (L, R)".to_string()
                                                        } else if dev.channels == 1 {
                                                            "1-ch (Mono)".to_string()
                                                        } else {
                                                            format!("{}-ch", dev.channels)
                                                        };
                                                        let kind_col = if dev.is_mobile {
                                                            STATUS_GREEN
                                                        } else if dev.is_bluetooth {
                                                            ACCENT_AMBER
                                                        } else {
                                                            ACCENT_CYAN
                                                        };
                                                        ui.vertical(|ui| {
                                                            ui.set_max_width((right_w - 132.0).max(110.0));
                                                            ui.add(
                                                                Label::new(
                                                                    RichText::new(compact_name(&dev.name))
                                                                        .size(12.2)
                                                                        .strong()
                                                                        .color(TEXT_PRIMARY),
                                                                )
                                                                .truncate(),
                                                            );
                                                            ui.horizontal(|ui| {
                                                                ui.label(RichText::new(kind_txt).size(10.2).strong().color(kind_col));
                                                                if dev.channels <= 2 {
                                                                    let next_ch = if dev.channels == 1 { 2 } else { 1 };
                                                                    let ch_col = if dev.channels == 1 { ACCENT_AMBER } else { ACCENT_CYAN };
                                                                    let ch_resp = ui
                                                                        .add(
                                                                            egui::Button::new(
                                                                                RichText::new(ch_txt)
                                                                                    .size(10.0)
                                                                                    .color(ch_col),
                                                                            )
                                                                            .fill(Color32::TRANSPARENT)
                                                                            .stroke(Stroke::new(0.8_f32, BORDER_LINE.linear_multiply(0.85)))
                                                                            .rounding(Rounding::same(99.0))
                                                                            .min_size(Vec2::new(0.0, 17.0)),
                                                                        )
                                                                        .on_hover_text("Detected physical channel count — click to switch between 1-ch (Mono) and 2-ch (L, R)");
                                                                    if ch_resp.clicked() {
                                                                        if next_ch == 1 {
                                                                            normalize_device_picks_to_mono(&mut self.assignments, &dev.id);
                                                                        }
                                                                        action = ProfilePickerAction::SetDeviceChannels {
                                                                            device_id: dev.id.clone(),
                                                                            bt_mac: dev.bt_mac.clone(),
                                                                            channels: next_ch,
                                                                        };
                                                                    }
                                                                } else {
                                                                    ui.label(RichText::new(format!("· {ch_txt}")).size(10.2).color(TEXT_DIM));
                                                                }
                                                                if let Some(tm) = timing {
                                                                    let d_txt = if tm.applied_delay_ms >= 0.5 {
                                                                        format!("· sync +{:.0} ms", tm.applied_delay_ms)
                                                                    } else if tm.is_bluetooth {
                                                                        format!("· path {:.0} ms", tm.path_latency_ms)
                                                                    } else {
                                                                        "· direct".to_string()
                                                                    };
                                                                    ui.label(RichText::new(d_txt).size(10.2).family(FontFamily::Monospace).color(TEXT_MUTED));
                                                                }
                                                            });
                                                        });

                                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                            let t_lbl = if is_testing { "Stop" } else { "Test" };
                                                            if pill_btn(ui, t_lbl, ACCENT_AMBER, is_testing) {
                                                                if is_testing {
                                                                    self.testing_device_id.clear();
                                                                    action = ProfilePickerAction::StopTone;
                                                                } else {
                                                                    self.sync_clap_playing = false;
                                                                    self.testing_device_id = dev.id.clone();
                                                                    action = ProfilePickerAction::TestDeviceTone(
                                                                        dev.id.clone(),
                                                                        self.active_slot,
                                                                        test_bus,
                                                                    );
                                                                }
                                                            }
                                                        });
                                                    });

                                                    ui.add_space(6.0);
                                                    ui.horizontal_wrapped(|ui| {
                                                        let acc = role_accent(self.active_slot);
                                                        if is_stereo {
                                                            for (bus, lbl) in [
                                                                (OutputBus::Both, "L+R (Both)"),
                                                                (OutputBus::Left, "Left (L)"),
                                                                (OutputBus::Right, "Right (R)"),
                                                            ] {
                                                                let on = active_buses.contains(&bus);
                                                                if pill_btn(ui, lbl, acc, on) {
                                                                    toggle_device_bus_in_role_strict(
                                                                        &mut self.assignments,
                                                                        dev,
                                                                        self.active_slot,
                                                                        bus,
                                                                        self.strict_sub_only,
                                                                    );
                                                                }
                                                            }
                                                        } else {
                                                            let on = active_buses.contains(&OutputBus::Both);
                                                            let lbl = if on { "Remove" } else { "Add" };
                                                            if pill_btn(ui, lbl, acc, on) {
                                                                toggle_device_bus_in_role_strict(
                                                                    &mut self.assignments,
                                                                    dev,
                                                                    self.active_slot,
                                                                    OutputBus::Both,
                                                                    self.strict_sub_only,
                                                                );
                                                            }
                                                        }
                                                    });

                                                    if !other_picks.is_empty() {
                                                        ui.add_space(3.0);
                                                        let summary = other_picks
                                                            .iter()
                                                            .map(|p| format!("{} [{}]", p.role.short_label(), p.output_bus.short_label()))
                                                            .collect::<Vec<_>>()
                                                            .join(" · ");
                                                        ui.label(
                                                            RichText::new(format!("Also assigned: {summary}"))
                                                                .size(10.0)
                                                                .color(TEXT_DIM),
                                                        );
                                                    }
                                                });
                                            ui.add_space(6.0);
                                        }
                                        if mob_cnt == 0 && usb_ready {
                                            if let Some(ref usb) = self.usb_phone_hint {
                                                Frame::none()
                                                    .fill(BG_CARD_LOW)
                                                    .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.75)))
                                                    .inner_margin(Margin::symmetric(10.0, 8.0))
                                                    .rounding(Rounding::same(9.0))
                                                    .show(ui, |ui| {
                                                        ui.horizontal(|ui| {
                                                            ui.vertical(|ui| {
                                                                ui.set_max_width((right_w - 138.0).max(110.0));
                                                                ui.label(
                                                                    RichText::new("USB Phone Cable Detected")
                                                                        .size(12.2)
                                                                        .strong()
                                                                        .color(ACCENT_AMBER),
                                                                );
                                                                ui.add(
                                                                    Label::new(
                                                                        RichText::new(&usb.summary)
                                                                            .size(10.4)
                                                                            .color(TEXT_MUTED),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                            });
                                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                                if pill_btn(ui, "Connect USB", ACCENT_CYAN, true) {
                                                                    action = ProfilePickerAction::OpenMobileConnect;
                                                                }
                                                            });
                                                        });
                                                    });
                                                ui.add_space(6.0);
                                            }
                                        }
                                        if hfp_only_bt {
                                            ui.add_space(4.0);
                                            ui.add(
                                                Label::new(
                                                    RichText::new("Tip: A paired Bluetooth headset is in Hands-Free telephony mode. Click Bluetooth / Scan to enable A2DP Stereo.")
                                                        .size(10.8)
                                                        .color(ACCENT_AMBER),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    });
                            }
                        });
                },
            );
        });

        ui.add_space(10.0);

        // Bottom Live Sync Preview + Actions Bar
        let preview_timings = compute_preview(settings, avail, &self.assignments, self.strict_sub_only, self.sub_crossover_hz);
        let max_delay = preview_timings
            .iter()
            .filter(|t| t.online)
            .map(|t| t.applied_delay_ms)
            .fold(0.0_f64, f64::max);
        let has_bt = preview_timings.iter().any(|t| t.online && t.is_bluetooth);
        let has_wired = preview_timings.iter().any(|t| t.online && !t.is_bluetooth);
        let sync_text = if self.assignments.is_empty() {
            "Pick at least one speaker to enable synchronized playback.".to_string()
        } else if has_bt && has_wired {
            format!(
                "Synchronized: fast wired speaker(s) delayed +{:.0} ms to match Bluetooth timing.",
                max_delay
            )
        } else if has_bt {
            "Bluetooth timing active — click Test Sync Clap after starting to fine-tune delay.".to_string()
        } else {
            "Wired-only ultra-low latency sync (~4 ms) across assigned speakers.".to_string()
        };

        Frame::none()
            .fill(BG_CARD_LOW)
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(14.0, 10.0))
            .rounding(Rounding::same(11.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (dr, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                    let sc = if has_bt && has_wired { ACCENT_AMBER } else { STATUS_GREEN };
                    ui.painter().circle_filled(dr.center(), 3.6, sc);
                    ui.add(Label::new(RichText::new(sync_text).size(11.6).color(TEXT_PRIMARY)).truncate());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let can_go = !self.assignments.is_empty();
                        ui.add_enabled_ui(can_go, |ui| {
                            if primary_btn(ui, "Apply & Run Sync Test", ACCENT_CYAN) {
                                self.testing_device_id.clear();
                                self.sync_clap_playing = false;
                                action = ProfilePickerAction::ApplyAndOpenDashboard {
                                    profile: self.selected_profile,
                                    picks: self.assignments.clone(),
                                    preferred_count: self.target_speaker_count.min(16) as u8,
                                    strict_sub_only: self.strict_sub_only,
                                    sub_crossover_hz: self.sub_crossover_hz,
                                    ask_on_launch: self.ask_on_launch,
                                };
                            }
                        });
                        let clap_lbl = if self.sync_clap_playing { "Stop Clap" } else { "Test Sync Clap" };
                        if pill_btn(ui, clap_lbl, ACCENT_AMBER, self.sync_clap_playing) {
                            self.testing_device_id.clear();
                            self.sync_clap_playing = !self.sync_clap_playing;
                            action = ProfilePickerAction::ToggleSyncClap(self.sync_clap_playing);
                        }
                        if pill_btn(ui, "Auto-Fill", TEXT_MUTED, false) {
                            self.assignments = auto_assign_for_profile(
                                self.selected_profile,
                                avail,
                                self.target_speaker_count,
                            );
                        }
                    });
                });
            });

        action
    }

    fn render_visual_room_stage(&mut self, ui: &mut Ui, stage_h: f32) {
        let stage_w = ui.available_width().max(260.0);
        let (stage_rect, _) = ui.allocate_exact_size(Vec2::new(stage_w, stage_h), Sense::hover());
        let p = ui.painter();

        // Deep studio floor + subtle concentric listening rings
        p.rect_filled(stage_rect, Rounding::same(10.0), BG_WELL);
        p.rect_stroke(stage_rect, Rounding::same(10.0), Stroke::new(1.0_f32, BORDER_LINE));

        let center = stage_rect.center();
        let rad = stage_w.min(stage_h) * 0.36;
        p.circle_stroke(center, rad, Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(234, 200, 158, 34)));
        p.circle_stroke(center, rad * 0.58, Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(169, 158, 146, 26)));

        // Subtle listener head/chair silhouette in the center
        if self.selected_profile != LayoutProfile::Custom {
            p.circle_filled(center, 15.0, BG_CTRL);
            p.circle_stroke(center, 15.0, Stroke::new(1.2_f32, BORDER_HOVER));
            p.text(
                center,
                egui::Align2::CENTER_CENTER,
                "YOU",
                FontId::proportional(9.0),
                TEXT_MUTED,
            );
        }

        // Role positions normalized (x in 0..1, y in 0..1)
        let slots: Vec<(SpeakerRole, f32, f32)> = match self.selected_profile {
            LayoutProfile::Stereo20 => {
                let mut v = vec![
                    (SpeakerRole::FrontLeft, 0.22, 0.42),
                    (SpeakerRole::FrontRight, 0.78, 0.42),
                ];
                if self.show_stereo_center {
                    v.push((SpeakerRole::Center, 0.50, 0.22));
                }
                v
            }
            LayoutProfile::Surround51 => vec![
                (SpeakerRole::FrontLeft, 0.18, 0.20),
                (SpeakerRole::Center, 0.50, 0.14),
                (SpeakerRole::FrontRight, 0.82, 0.20),
                (SpeakerRole::Subwoofer, 0.50, 0.34),
                (SpeakerRole::RearLeft, 0.18, 0.80),
                (SpeakerRole::RearRight, 0.82, 0.80),
            ],
            LayoutProfile::Surround71 => vec![
                (SpeakerRole::FrontLeft, 0.18, 0.16),
                (SpeakerRole::Center, 0.50, 0.12),
                (SpeakerRole::FrontRight, 0.82, 0.16),
                (SpeakerRole::Subwoofer, 0.50, 0.31),
                (SpeakerRole::SideLeft, 0.12, 0.52),
                (SpeakerRole::SideRight, 0.88, 0.52),
                (SpeakerRole::RearLeft, 0.22, 0.84),
                (SpeakerRole::RearRight, 0.78, 0.84),
            ],
            _ => vec![
                (SpeakerRole::FrontLeft, 0.17, 0.15),
                (SpeakerRole::Center, 0.50, 0.15),
                (SpeakerRole::FrontRight, 0.83, 0.15),
                (SpeakerRole::FrontLR, 0.17, 0.41),
                (SpeakerRole::Subwoofer, 0.50, 0.41),
                (SpeakerRole::MirrorAll, 0.83, 0.41),
                (SpeakerRole::SideLeft, 0.17, 0.65),
                (SpeakerRole::MonoAll, 0.50, 0.65),
                (SpeakerRole::SideRight, 0.83, 0.65),
                (SpeakerRole::RearLeft, 0.28, 0.87),
                (SpeakerRole::RearRight, 0.72, 0.87),
            ],
        };

        let node_w = match self.selected_profile {
            LayoutProfile::Stereo20 => 142.0_f32.min(stage_w * 0.33),
            LayoutProfile::Surround51 => 126.0_f32.min(stage_w * 0.29),
            LayoutProfile::Surround71 => 112.0_f32.min(stage_w * 0.25),
            _ => 118.0_f32.min(stage_w * 0.28),
        };
        let node_h = match self.selected_profile {
            LayoutProfile::Stereo20 => 78.0_f32,
            LayoutProfile::Surround51 => 62.0_f32,
            _ => 52.0_f32,
        };

        for (role, nx, ny) in slots {
            let pos = Pos2::new(
                stage_rect.left() + stage_rect.width() * nx,
                stage_rect.top() + stage_rect.height() * ny,
            );
            let rect = Rect::from_center_size(pos, Vec2::new(node_w, node_h));
            let resp = ui.interact(rect, Id::new(("pk_slot", role)), Sense::click());
            let selected = self.active_slot == role;
            let assigned: Vec<&ConfiguredSpeakerPick> =
                self.assignments.iter().filter(|a| a.role == role).collect();
            let has_dev = !assigned.is_empty();
            let accent = role_accent(role);

            // Subtle connecting line to listener
            if has_dev && self.selected_profile != LayoutProfile::Custom {
                p.line_segment(
                    [pos, center],
                    Stroke::new(1.0_f32, accent.linear_multiply(0.28)),
                );
            }

            let fill = if selected {
                Color32::from_rgb(44, 34, 24)
            } else if has_dev {
                BG_SUBCARD
            } else {
                BG_CARD_LOW
            };
            let stroke_col = if selected {
                accent
            } else if resp.hovered() {
                BORDER_HOVER
            } else if has_dev {
                accent.linear_multiply(0.50)
            } else {
                BORDER_LINE
            };
            p.rect_filled(rect, Rounding::same(10.0), fill);
            p.rect_stroke(rect, Rounding::same(10.0), Stroke::new(if selected { 1.8_f32 } else { 1.0_f32 }, stroke_col));

            // Top role label + count badge
            let title = if role == SpeakerRole::Subwoofer {
                "SUB / LFE"
            } else {
                role.short_label()
            };
            p.text(
                Pos2::new(rect.left() + 9.0, rect.top() + 14.0),
                egui::Align2::LEFT_CENTER,
                title,
                FontId::proportional(11.2),
                if selected || has_dev { accent } else { TEXT_MUTED },
            );
            if has_dev {
                let badge = if assigned.len() > 1 {
                    format!("{}x", assigned.len())
                } else {
                    "ON".to_string()
                };
                p.text(
                    Pos2::new(rect.right() - 8.0, rect.top() + 14.0),
                    egui::Align2::RIGHT_CENTER,
                    badge,
                    FontId::monospace(9.8),
                    accent,
                );
            }

            // Subtitle: real device names + [L]/[R]/[L+R] bus tag
            let sub = if assigned.is_empty() {
                if role == SpeakerRole::Subwoofer {
                    "Bass only · click".to_string()
                } else {
                    "Click to assign".to_string()
                }
            } else if assigned.len() == 1 {
                let b = assigned[0].output_bus;
                if b == OutputBus::Both {
                    compact_name(&assigned[0].device_name)
                } else {
                    format!("{} [{}]", compact_name(&assigned[0].device_name), b.short_label())
                }
            } else {
                let first = compact_name(&assigned[0].device_name);
                let b = assigned[0].output_bus;
                if b == OutputBus::Both {
                    format!("{first} +{}", assigned.len() - 1)
                } else {
                    format!("{first} [{}] +{}", b.short_label(), assigned.len() - 1)
                }
            };
            p.text(
                Pos2::new(rect.left() + 9.0, rect.bottom() - 15.0),
                egui::Align2::LEFT_CENTER,
                truncate_chars(&sub, 16),
                FontId::proportional(10.2),
                if has_dev { TEXT_PRIMARY } else { TEXT_DIM },
            );

            if resp.clicked() {
                self.active_slot = role;
            }
        }
    }
}

/// Active clean render endpoints sorted: Wired external -> Built-in laptop -> Bluetooth A2DP.
pub fn clean_available_speakers(devices: &[AudioDeviceInfo]) -> Vec<AudioDeviceInfo> {
    let mut out: Vec<AudioDeviceInfo> = devices
        .iter()
        .filter(|d| {
            if d.flow != "render" || !d.is_active() {
                return false;
            }
            let n = d.name.to_ascii_lowercase();
            if n.contains("hands-free")
                || n.contains("headset (")
                || crate::core_audio::is_virtual_audio_name(&n)
            {
                return false;
            }
            if d.is_bluetooth && d.bt_profile.contains("HFP") {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    out.sort_by_key(|d| {
        if d.is_mobile {
            (3u8, d.name.to_ascii_lowercase())
        } else if !d.is_bluetooth && !d.is_laptop_hint {
            (0u8, d.name.to_ascii_lowercase())
        } else if !d.is_bluetooth && d.is_laptop_hint {
            (1u8, d.name.to_ascii_lowercase())
        } else {
            (2u8, d.name.to_ascii_lowercase())
        }
    });
    out
}

/// Generates clean default speaker assignments for any chosen profile & requested speaker count.
pub fn auto_assign_for_profile(
    profile: LayoutProfile,
    avail: &[AudioDeviceInfo],
    requested_count: usize,
) -> Vec<ConfiguredSpeakerPick> {
    if avail.is_empty() {
        return Vec::new();
    }
    let to_pick = |d: &AudioDeviceInfo, role: SpeakerRole| ConfiguredSpeakerPick {
        device_id: d.id.clone(),
        device_name: d.name.clone(),
        is_bluetooth: d.is_bluetooth,
        bt_mac: d.bt_mac.clone(),
        role,
        output_bus: OutputBus::Both,
    };
    let to_pick_bus = |d: &AudioDeviceInfo, role: SpeakerRole, bus: OutputBus| ConfiguredSpeakerPick {
        device_id: d.id.clone(),
        device_name: d.name.clone(),
        is_bluetooth: d.is_bluetooth,
        bt_mac: d.bt_mac.clone(),
        role,
        output_bus: bus,
    };

    if profile == LayoutProfile::CombineAllMono {
        return avail.iter().map(|d| to_pick(d, SpeakerRole::MonoAll)).collect();
    }

    let limit = if requested_count == 0 {
        avail.len()
    } else {
        requested_count.max(1).min(avail.len())
    };
    let subset = &avail[..limit];

    match profile {
        LayoutProfile::Stereo20 => match subset.len() {
            1 => {
                if subset[0].channels != 1 {
                    vec![
                        to_pick_bus(&subset[0], SpeakerRole::FrontLeft, OutputBus::Left),
                        to_pick_bus(&subset[0], SpeakerRole::FrontRight, OutputBus::Right),
                    ]
                } else {
                    vec![to_pick(&subset[0], SpeakerRole::FrontLR)]
                }
            }
            2 => {
                if subset[0].is_laptop_hint && !subset[0].is_bluetooth && subset[0].channels != 1 {
                    vec![
                        to_pick_bus(&subset[0], SpeakerRole::FrontLeft, OutputBus::Left),
                        to_pick_bus(&subset[0], SpeakerRole::FrontRight, OutputBus::Right),
                        to_pick(&subset[1], SpeakerRole::Center),
                    ]
                } else {
                    vec![
                        to_pick(&subset[0], SpeakerRole::FrontLeft),
                        to_pick(&subset[1], SpeakerRole::FrontRight),
                    ]
                }
            }
            _ => {
                // 3+ devices: wired external -> FrontLR or FL/FR, built-in -> Center, extra -> stacked FL/FR
                let mut out = Vec::with_capacity(subset.len());
                let mut has_fl = false;
                let mut has_fr = false;
                let mut has_c = false;
                for d in subset {
                    if d.is_laptop_hint && !d.is_bluetooth && !has_c {
                        out.push(to_pick(d, SpeakerRole::Center));
                        has_c = true;
                    } else if !has_fl {
                        out.push(to_pick(d, SpeakerRole::FrontLeft));
                        has_fl = true;
                    } else if !has_fr {
                        out.push(to_pick(d, SpeakerRole::FrontRight));
                        has_fr = true;
                    } else {
                        let role = if !has_c {
                            has_c = true;
                            SpeakerRole::Center
                        } else if out.len() % 2 == 0 {
                            SpeakerRole::FrontLeft
                        } else {
                            SpeakerRole::FrontRight
                        };
                        out.push(to_pick(d, role));
                    }
                }
                out
            }
        },
        LayoutProfile::Surround51 => assign_by_slot_order(
            subset,
            &[
                SpeakerRole::FrontLR,
                SpeakerRole::Center,
                SpeakerRole::Subwoofer,
                SpeakerRole::RearLeft,
                SpeakerRole::RearRight,
                SpeakerRole::FrontLeft,
                SpeakerRole::FrontRight,
            ],
            true,
        ),
        LayoutProfile::Surround71 => assign_by_slot_order(
            subset,
            &[
                SpeakerRole::FrontLeft,
                SpeakerRole::FrontRight,
                SpeakerRole::Center,
                SpeakerRole::Subwoofer,
                SpeakerRole::SideLeft,
                SpeakerRole::SideRight,
                SpeakerRole::RearLeft,
                SpeakerRole::RearRight,
            ],
            false,
        ),
        LayoutProfile::Auto | LayoutProfile::Custom => assign_by_slot_order(
            subset,
            &[
                SpeakerRole::FrontLR,
                SpeakerRole::Center,
                SpeakerRole::Subwoofer,
                SpeakerRole::RearLeft,
                SpeakerRole::RearRight,
                SpeakerRole::SideLeft,
                SpeakerRole::SideRight,
            ],
            true,
        ),
        LayoutProfile::CombineAllMono => unreachable!(),
    }
}

fn assign_by_slot_order(
    devs: &[AudioDeviceInfo],
    order: &[SpeakerRole],
    prefer_laptop_center: bool,
) -> Vec<ConfiguredSpeakerPick> {
    let mut out = Vec::with_capacity(devs.len());
    let mut used_roles = Vec::new();
    for (idx, d) in devs.iter().enumerate() {
        let low = d.name.to_ascii_lowercase();
        let role = if (low.contains("woofer") || low.contains("subwoofer") || low.contains("lfe"))
            && !used_roles.contains(&SpeakerRole::Subwoofer)
        {
            SpeakerRole::Subwoofer
        } else if prefer_laptop_center
            && d.is_laptop_hint
            && !d.is_bluetooth
            && devs.len() >= 2
            && !used_roles.contains(&SpeakerRole::Center)
        {
            SpeakerRole::Center
        } else {
            order
                .iter()
                .copied()
                .find(|r| !used_roles.contains(r))
                .unwrap_or(order[idx % order.len()])
        };
        used_roles.push(role);
        out.push(ConfiguredSpeakerPick {
            device_id: d.id.clone(),
            device_name: d.name.clone(),
            is_bluetooth: d.is_bluetooth,
            bt_mac: d.bt_mac.clone(),
            role,
            output_bus: OutputBus::Both,
        });
    }
    out
}

/// Toggles a specific `(device, role, output_bus)` binding.
/// When `strict_sub_only` is enabled, assigning a speaker bus to `Subwoofer` automatically removes
/// conflicting full-range song roles from that exact bus so the subwoofer plays ONLY bass booms ("bom bom").
pub fn toggle_device_bus_in_role_strict(
    picks: &mut Vec<ConfiguredSpeakerPick>,
    dev: &AudioDeviceInfo,
    role: SpeakerRole,
    bus: OutputBus,
    strict_sub_only: bool,
) {
    if let Some(pos) = picks.iter().position(|p| {
        p.device_id.eq_ignore_ascii_case(&dev.id) && p.role == role && p.output_bus == bus
    }) {
        picks.remove(pos);
        return;
    }
    if strict_sub_only && role == SpeakerRole::Subwoofer {
        // Dedicate this physical device bus strictly to pure bass resonance (strip song/vocals from same bus)
        picks.retain(|p| {
            let same_dev = p.device_id.eq_ignore_ascii_case(&dev.id);
            let overlap = bus == OutputBus::Both || p.output_bus == OutputBus::Both || p.output_bus == bus;
            !(same_dev && overlap && p.role != SpeakerRole::Subwoofer)
        });
    }
    // Never leave FrontLR stacked alongside FrontLeft/FrontRight on the same physical device
    if matches!(role, SpeakerRole::FrontLeft | SpeakerRole::FrontRight) {
        picks.retain(|p| !(p.device_id.eq_ignore_ascii_case(&dev.id) && p.role == SpeakerRole::FrontLR));
    } else if role == SpeakerRole::FrontLR {
        picks.retain(|p| {
            !(p.device_id.eq_ignore_ascii_case(&dev.id)
                && matches!(p.role, SpeakerRole::FrontLeft | SpeakerRole::FrontRight))
        });
    }
    // If selecting Both for the same (device, role), replace individual L/R for that SAME role cleanly
    if bus == OutputBus::Both {
        picks.retain(|p| !(p.device_id.eq_ignore_ascii_case(&dev.id) && p.role == role));
    } else {
        // If selecting L or R for the same (device, role), clear Both for that SAME role (keeps L and R toggleable!)
        picks.retain(|p| {
            !(p.device_id.eq_ignore_ascii_case(&dev.id)
                && p.role == role
                && p.output_bus == OutputBus::Both)
        });
    }
    picks.push(ConfiguredSpeakerPick {
        device_id: dev.id.clone(),
        device_name: dev.name.clone(),
        is_bluetooth: dev.is_bluetooth,
        bt_mac: dev.bt_mac.clone(),
        role,
        output_bus: bus,
    });
}

#[allow(dead_code)]
pub fn toggle_device_bus_in_role(
    picks: &mut Vec<ConfiguredSpeakerPick>,
    dev: &AudioDeviceInfo,
    role: SpeakerRole,
    bus: OutputBus,
) {
    toggle_device_bus_in_role_strict(picks, dev, role, bus, true);
}

/// Collapses any L/R split bus assignments on a mono device to `OutputBus::Both`, deduplicating
/// per role so switching from 2-ch to 1-ch stays clean.
pub fn normalize_device_picks_to_mono(picks: &mut Vec<ConfiguredSpeakerPick>, dev_id: &str) {
    let mut seen_roles: Vec<SpeakerRole> = Vec::new();
    picks.retain_mut(|p| {
        if !p.device_id.eq_ignore_ascii_case(dev_id) {
            return true;
        }
        p.output_bus = OutputBus::Both;
        if seen_roles.contains(&p.role) {
            false
        } else {
            seen_roles.push(p.role);
            true
        }
    });
}

fn format_channel_summary(
    avail: &[AudioDeviceInfo],
    wired_cnt: usize,
    built_cnt: usize,
    bt_cnt: usize,
) -> String {
    let total_ch: usize = avail
        .iter()
        .map(|d| d.channels.max(1) as usize)
        .sum();
    let per_dev: Vec<String> = avail
        .iter()
        .map(|d| format!("{} {}-ch", compact_name(&d.name), d.channels.max(1)))
        .collect();
    if per_dev.is_empty() {
        "0 active audio devices".to_string()
    } else {
        let mob_cnt = avail.iter().filter(|d| d.is_mobile).count();
        let mob_sfx = if mob_cnt > 0 {
            format!(" · {mob_cnt} Mobile")
        } else {
            String::new()
        };
        format!(
            "{} device{} · {} audio channels ({})  ·  {} Wired · {} Built-in · {} BT A2DP{mob_sfx}",
            avail.len(),
            if avail.len() == 1 { "" } else { "s" },
            total_ch,
            per_dev.join(" + "),
            wired_cnt,
            built_cnt,
            bt_cnt
        )
    }
}

fn compute_preview(
    settings: &AppSettings,
    avail: &[AudioDeviceInfo],
    picks: &[ConfiguredSpeakerPick],
    strict_sub_only: bool,
    sub_crossover_hz: f64,
) -> Vec<SetupPreviewTiming> {
    let mut tmp = settings.clone();
    tmp.strict_sub_only = strict_sub_only;
    tmp.woofer_crossover_hz = sub_crossover_hz;
    estimate_picks_alignment(&tmp, avail, picks)
}

fn preview_map(
    settings: &AppSettings,
    avail: &[AudioDeviceInfo],
    picks: &[ConfiguredSpeakerPick],
    strict_sub_only: bool,
    sub_crossover_hz: f64,
) -> BTreeMap<String, SetupPreviewTiming> {
    let list = compute_preview(settings, avail, picks, strict_sub_only, sub_crossover_hz);
    let mut map = BTreeMap::new();
    for (p, t) in picks.iter().zip(list.into_iter()) {
        map.insert(p.device_id.to_ascii_lowercase(), t);
    }
    map
}

fn role_accent(role: SpeakerRole) -> Color32 {
    match role {
        SpeakerRole::Center | SpeakerRole::Subwoofer => ACCENT_AMBER,
        SpeakerRole::MonoAll => STATUS_GREEN,
        _ => ACCENT_CYAN,
    }
}

fn compact_name(name: &str) -> String {
    let trimmed = name.trim();
    if let (Some(a), Some(b)) = (trimmed.find('('), trimmed.rfind(')')) {
        if b > a + 1 {
            let prefix = trimmed[..a].trim();
            let inner = trimmed[a + 1..b].trim();
            if inner.eq_ignore_ascii_case("mobile") && !prefix.is_empty() {
                return trimmed.to_string();
            }
            if !inner.is_empty() && inner.len() <= 24 {
                return inner.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// Computes the recommended speaker layout profile based on connected speaker count
/// and total available Windows audio channels (plus dedicated hardware hints).
pub fn recommend_profile_for_devices(avail: &[AudioDeviceInfo]) -> (LayoutProfile, String) {
    if avail.is_empty() {
        return (LayoutProfile::Auto, "Connect speakers to get a recommendation".to_string());
    }
    let dev_cnt = avail.len();
    let total_ch: usize = avail.iter().map(|d| d.channels.max(1) as usize).sum();
    let max_dev_ch = avail.iter().map(|d| d.channels).max().unwrap_or(0);

    if max_dev_ch >= 8 || dev_cnt >= 6 {
        (
            LayoutProfile::Surround71,
            format!("Recommended · Fits {dev_cnt} speakers ({total_ch} ch)"),
        )
    } else if max_dev_ch >= 6 || dev_cnt >= 3 {
        (
            LayoutProfile::Surround51,
            format!("Recommended · Fits {dev_cnt} speakers ({total_ch} ch)"),
        )
    } else if dev_cnt == 2 {
        (
            LayoutProfile::Auto,
            format!("Recommended · Ideal for 2 speakers ({total_ch} ch)"),
        )
    } else if total_ch >= 2 {
        (
            LayoutProfile::Stereo20,
            format!("Recommended · Matches your {total_ch}-ch Stereo output"),
        )
    } else {
        (
            LayoutProfile::CombineAllMono,
            "Recommended · Best for 1-ch Mono speaker".to_string(),
        )
    }
}

fn profile_card(
    ui: &mut Ui,
    prof: LayoutProfile,
    badge: &str,
    accent: Color32,
    is_saved: bool,
    recommended_hint: Option<&str>,
) -> bool {
    let card_h = 204.0_f32;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, card_h), Sense::click());
    let hovered = resp.hovered();
    let is_rec = recommended_hint.is_some();
    let p = ui.painter();

    let bg = if is_rec {
        Color32::from_rgb(36, 28, 19)
    } else if hovered {
        BG_SUBCARD
    } else {
        BG_CARD
    };
    let border = if is_rec {
        ACCENT_AMBER
    } else if hovered {
        accent.linear_multiply(0.78)
    } else {
        BORDER_LINE
    };
    p.rect_filled(rect, Rounding::same(13.0), bg);
    p.rect_stroke(
        rect,
        Rounding::same(13.0),
        Stroke::new(if is_rec { 1.7_f32 } else if hovered { 1.2_f32 } else { 1.0_f32 }, border),
    );

    // Mini painted speaker diagram panel at top of card
    let diag = Rect::from_min_size(
        Pos2::new(rect.left() + 12.0, rect.top() + 11.0),
        Vec2::new(w - 24.0, 76.0),
    );
    p.rect_filled(
        diag,
        Rounding::same(8.0),
        if is_rec { Color32::from_rgb(23, 18, 13) } else { BG_WELL },
    );
    p.rect_stroke(
        diag,
        Rounding::same(8.0),
        Stroke::new(
            1.0_f32,
            if is_rec {
                ACCENT_AMBER.linear_multiply(0.42)
            } else {
                BORDER_LINE.linear_multiply(0.75)
            },
        ),
    );
    draw_mini_diagram(&p.with_clip_rect(diag.shrink(1.0)), diag, prof, accent, is_rec);

    // Top-right badge: ONLY Recommended highlights in gold; previously saved profile shows a quiet muted tag
    if is_rec {
        let pill_w = 98.0_f32;
        let pill_r = Rect::from_min_size(
            Pos2::new(diag.right() - pill_w - 6.0, diag.top() + 5.0),
            Vec2::new(pill_w, 17.0),
        );
        p.rect_filled(pill_r, Rounding::same(99.0), ACCENT_AMBER);
        draw_mini_star(p, Pos2::new(pill_r.left() + 10.0, pill_r.center().y), 4.1, ON_PRIMARY);
        p.text(
            Pos2::new(pill_r.left() + 17.0, pill_r.center().y),
            Align2::LEFT_CENTER,
            "RECOMMENDED",
            FontId::proportional(9.0),
            ON_PRIMARY,
        );
    } else if is_saved {
        let pill_w = 56.0_f32;
        let pill_r = Rect::from_min_size(
            Pos2::new(diag.right() - pill_w - 6.0, diag.top() + 5.0),
            Vec2::new(pill_w, 16.0),
        );
        p.rect_filled(pill_r, Rounding::same(99.0), BG_CONTROL);
        p.rect_stroke(pill_r, Rounding::same(99.0), Stroke::new(1.0_f32, BORDER_LINE));
        p.text(
            pill_r.center(),
            Align2::CENTER_CENTER,
            "SAVED",
            FontId::proportional(8.6),
            TEXT_MUTED,
        );
    }

    // Uppercase badge subtitle (with reason hint when recommended)
    let top_lbl = if let Some(hint) = recommended_hint {
        hint.to_ascii_uppercase()
    } else {
        badge.to_string()
    };
    p.text(
        Pos2::new(rect.left() + 14.0, diag.bottom() + 17.0),
        Align2::LEFT_CENTER,
        top_lbl,
        FontId::proportional(9.8),
        if is_rec { ACCENT_AMBER } else { TEXT_MUTED },
    );

    // Title (clean across all cards without competing pre-selected checkmarks)
    p.text(
        Pos2::new(rect.left() + 14.0, diag.bottom() + 36.0),
        Align2::LEFT_CENTER,
        prof.label(),
        FontId::proportional(14.8),
        TEXT_PRIMARY,
    );

    // Wrapped description
    let desc_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, diag.bottom() + 50.0),
        Pos2::new(rect.right() - 14.0, rect.bottom() - 10.0),
    );
    let galley = p.layout(
        prof.description().to_string(),
        FontId::proportional(11.0),
        TEXT_MUTED,
        desc_rect.width(),
    );
    p.galley(desc_rect.left_top(), galley, TEXT_MUTED);

    let r = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if let Some(hint) = recommended_hint {
        r.clone().on_hover_text(hint);
    }
    r.clicked()
}

fn draw_mini_star(p: &egui::Painter, c: Pos2, outer_r: f32, col: Color32) {
    let inner_r = outer_r * 0.44;
    let pts: Vec<Pos2> = (0..10)
        .map(|i| {
            let rad = if i % 2 == 0 { outer_r } else { inner_r };
            let a = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::PI / 5.0;
            Pos2::new(c.x + a.cos() * rad, c.y + a.sin() * rad)
        })
        .collect();
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn draw_mini_speaker_box(p: &egui::Painter, pt: Pos2, w: f32, h: f32, fill: Color32, inner: Color32) {
    let r = Rect::from_center_size(pt, Vec2::new(w, h));
    p.rect_filled(r, Rounding::same(2.8), fill);
    p.circle_filled(Pos2::new(pt.x, pt.y - h * 0.22), (w * 0.16).max(1.4), inner);
    p.circle_stroke(Pos2::new(pt.x, pt.y + h * 0.20), (w * 0.26).max(2.2), Stroke::new(1.3_f32, inner));
}

fn draw_mini_chip(p: &egui::Painter, pt: Pos2, text: &str, col: Color32) {
    let w = if text.len() > 4 { 42.0 } else { 22.0 };
    let r = Rect::from_center_size(pt, Vec2::new(w, 13.0));
    p.rect_filled(r, Rounding::same(3.5), col);
    p.text(pt, Align2::CENTER_CENTER, text, FontId::proportional(8.8), ON_PRIMARY);
}

fn draw_listener_bust(p: &egui::Painter, c: Pos2, col: Color32) {
    p.circle_filled(Pos2::new(c.x, c.y - 4.0), 4.0, col);
    let pts = vec![
        Pos2::new(c.x - 6.5, c.y + 6.5),
        Pos2::new(c.x - 4.5, c.y + 1.5),
        Pos2::new(c.x + 4.5, c.y + 1.5),
        Pos2::new(c.x + 6.5, c.y + 6.5),
    ];
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

fn draw_mini_diagram(p: &egui::Painter, r: Rect, prof: LayoutProfile, accent: Color32, selected: bool) {
    let c = r.center();
    let cream = TEXT_PRIMARY;
    let gold = ACCENT_CYAN;
    let soft = TEXT_DIM;
    let ring_col = if selected {
        ACCENT_AMBER.linear_multiply(0.28)
    } else {
        Color32::from_rgba_unmultiplied(169, 158, 146, 36)
    };
    let pt = |nx: f32, ny: f32| Pos2::new(r.left() + r.width() * nx, r.top() + r.height() * ny);

    match prof {
        LayoutProfile::Auto => {
            p.circle_stroke(c, 13.0, Stroke::new(1.0_f32, ring_col));
            p.circle_stroke(c, 25.0, Stroke::new(1.0_f32, ring_col));
            p.line_segment([c, Pos2::new(c.x + 17.0, c.y - 18.0)], Stroke::new(1.8_f32, ACCENT_AMBER));
            p.circle_filled(c, 3.5, gold);
            draw_mini_speaker_box(p, pt(0.25, 0.44), 12.0, 20.0, cream, BG_WELL);
            draw_mini_speaker_box(p, pt(0.75, 0.44), 12.0, 20.0, cream, BG_WELL);
            draw_mini_speaker_box(p, pt(0.56, 0.68), 11.0, 17.0, gold, BG_WELL);
        }
        LayoutProfile::CombineAllMono => {
            let link = Stroke::new(1.2_f32, gold.linear_multiply(0.65));
            for (nx, ny) in [(0.18, 0.56), (0.31, 0.28), (0.32, 0.74), (0.68, 0.28), (0.82, 0.52), (0.68, 0.74)] {
                p.line_segment([c, pt(nx, ny)], link);
            }
            p.circle_filled(c, 17.0, Color32::from_rgb(36, 28, 19));
            p.circle_stroke(c, 17.0, Stroke::new(1.3_f32, ACCENT_AMBER));
            for (dx, h) in [(-8.0_f32, 7.0), (-4.0, 13.0), (0.0, 17.0), (4.0, 13.0), (8.0, 7.0)] {
                p.line_segment(
                    [Pos2::new(c.x + dx, c.y - 2.0 - h * 0.45), Pos2::new(c.x + dx, c.y - 2.0 + h * 0.45)],
                    Stroke::new(2.0_f32, cream),
                );
            }
            p.text(Pos2::new(c.x, c.y + 11.0), Align2::CENTER_CENTER, "MONO", FontId::proportional(7.5), gold);
            draw_mini_speaker_box(p, pt(0.18, 0.56), 10.0, 16.0, gold, BG_WELL);
            draw_mini_speaker_box(p, pt(0.68, 0.26), 10.0, 16.0, cream, BG_WELL);
            draw_mini_speaker_box(p, pt(0.83, 0.52), 11.0, 15.0, soft, BG_WELL);
            p.rect_filled(Rect::from_center_size(pt(0.32, 0.25), Vec2::new(20.0, 12.0)), Rounding::same(2.0), cream);
            p.circle_filled(pt(0.32, 0.74), 5.0, gold);
            p.rect_filled(Rect::from_center_size(pt(0.68, 0.74), Vec2::new(18.0, 9.0)), Rounding::same(2.5), cream);
        }
        LayoutProfile::Stereo20 => {
            let lx = r.left() + r.width() * 0.24;
            let rx = r.left() + r.width() * 0.72;
            let sy = r.top() + r.height() * 0.50;
            // Subtle dispersion arcs from L and R speakers inward toward listener
            for &(sx, dir, rad) in &[(lx + 7.0, 1.0_f32, 11.0_f32), (lx + 7.0, 1.0, 17.0), (rx - 7.0, -1.0, 11.0), (rx - 7.0, -1.0, 17.0)] {
                let pts: Vec<Pos2> = (-4..=4)
                    .map(|k| {
                        let a = (k as f32 / 4.0) * 0.65;
                        Pos2::new(sx + dir * (a.cos() * rad), sy + a.sin() * rad)
                    })
                    .collect();
                p.add(Shape::line(pts, Stroke::new(1.1_f32, gold.linear_multiply(0.45))));
            }
            draw_mini_speaker_box(p, Pos2::new(lx, sy), 14.0, 22.0, cream, BG_WELL);
            draw_mini_speaker_box(p, Pos2::new(rx, sy), 14.0, 22.0, cream, BG_WELL);
            p.text(Pos2::new(lx, r.top() + r.height() * 0.80), Align2::CENTER_CENTER, "L", FontId::proportional(9.8), gold);
            p.text(Pos2::new(rx, r.top() + r.height() * 0.80), Align2::CENTER_CENTER, "R", FontId::proportional(9.8), gold);
            draw_listener_bust(p, pt(0.48, 0.70), cream);
            p.text(pt(0.48, 0.36), Align2::CENTER_CENTER, "+ Center", FontId::proportional(9.0), TEXT_MUTED);
        }
        LayoutProfile::Surround51 => {
            p.circle_stroke(c, 19.0, Stroke::new(1.0_f32, ring_col));
            draw_listener_bust(p, pt(0.50, 0.49), cream);
            draw_mini_chip(p, pt(0.28, 0.23), "FL", gold);
            draw_mini_chip(p, pt(0.50, 0.16), "FC", cream);
            draw_mini_chip(p, pt(0.72, 0.23), "FR", gold);
            draw_mini_chip(p, pt(0.28, 0.75), "RL", gold);
            draw_mini_chip(p, pt(0.72, 0.75), "RR", gold);
            draw_mini_chip(p, pt(0.50, 0.83), "Sub/LFE", cream);
        }
        LayoutProfile::Surround71 => {
            p.circle_stroke(c, 20.0, Stroke::new(1.0_f32, ring_col));
            draw_listener_bust(p, pt(0.50, 0.49), cream);
            draw_mini_chip(p, pt(0.29, 0.21), "FL", gold);
            draw_mini_chip(p, pt(0.50, 0.15), "FC", cream);
            draw_mini_chip(p, pt(0.71, 0.21), "FR", gold);
            draw_mini_chip(p, pt(0.16, 0.50), "SL", cream);
            draw_mini_chip(p, pt(0.84, 0.50), "SR", cream);
            draw_mini_chip(p, pt(0.29, 0.79), "BL", gold);
            draw_mini_chip(p, pt(0.71, 0.79), "BR", gold);
            draw_mini_chip(p, pt(0.50, 0.84), "Sub/LFE", cream);
        }
        LayoutProfile::Custom => {
            for gx in [0.25, 0.50, 0.75] {
                p.line_segment([pt(gx, 0.12), pt(gx, 0.88)], Stroke::new(0.8_f32, ring_col));
            }
            for gy in [0.30, 0.56, 0.82] {
                p.line_segment([pt(0.08, gy), pt(0.92, gy)], Stroke::new(0.8_f32, ring_col));
            }
            p.text(pt(0.15, 0.30), Align2::CENTER_CENTER, "CH 1", FontId::proportional(9.2), gold);
            p.text(pt(0.15, 0.70), Align2::CENTER_CENTER, "CH 2", FontId::proportional(9.2), gold);
            draw_mini_speaker_box(p, pt(0.27, 0.30), 11.0, 17.0, cream, BG_WELL);
            draw_mini_speaker_box(p, pt(0.27, 0.70), 11.0, 17.0, cream, BG_WELL);
            p.rect_stroke(Rect::from_center_size(pt(0.37, 0.30), Vec2::splat(11.0)), Rounding::same(2.0), Stroke::new(1.0_f32, accent));
            p.text(pt(0.37, 0.30), Align2::CENTER_CENTER, "+", FontId::proportional(9.5), gold);

            // Clean gold routing arrow pointing neatly to right-column slots (zero overlap)
            let a_y = r.top() + r.height() * 0.70;
            let a_x0 = r.left() + r.width() * 0.57;
            let a_x1 = r.left() + r.width() * 0.67;
            p.line_segment([Pos2::new(a_x0, a_y), Pos2::new(a_x1, a_y)], Stroke::new(1.4_f32, ACCENT_AMBER));
            p.line_segment([Pos2::new(a_x1 - 3.0, a_y - 3.0), Pos2::new(a_x1, a_y)], Stroke::new(1.4_f32, ACCENT_AMBER));
            p.line_segment([Pos2::new(a_x1 - 3.0, a_y + 3.0), Pos2::new(a_x1, a_y)], Stroke::new(1.4_f32, ACCENT_AMBER));

            draw_mini_speaker_box(p, pt(0.76, 0.30), 11.0, 17.0, cream, BG_WELL);
            draw_mini_speaker_box(p, pt(0.76, 0.70), 11.0, 17.0, cream, BG_WELL);
        }
    }
}

fn icon_pill_btn(
    ui: &mut Ui,
    icon: Option<VectorIcon>,
    label: &str,
    accent: Color32,
    active: bool,
) -> bool {
    let fg = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let bg = if active { accent } else { BG_CTRL };
    let border = if active { accent } else { BORDER_LINE };
    let resp = Frame::none()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .inner_margin(Margin::symmetric(11.0, 5.0))
        .rounding(Rounding::same(8.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if let Some(ic) = icon {
                    let (ir, _) = ui.allocate_exact_size(Vec2::splat(12.5), Sense::hover());
                    draw_vector_icon(ui.painter(), ic, ir, if active { ON_PRIMARY } else { accent });
                }
                ui.label(RichText::new(label).size(11.3).strong().color(fg));
            })
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if !active && resp.hovered() {
        ui.painter().rect_stroke(
            resp.rect,
            Rounding::same(8.0),
            Stroke::new(1.0_f32, accent.linear_multiply(0.85)),
        );
    }
    resp.clicked()
}

fn draw_crisp_checkmark(p: &egui::Painter, rect: Rect, col: Color32) {
    let x0 = rect.left() + rect.width() * 0.22;
    let y0 = rect.top() + rect.height() * 0.54;
    let x1 = rect.left() + rect.width() * 0.43;
    let y1 = rect.top() + rect.height() * 0.75;
    let x2 = rect.left() + rect.width() * 0.78;
    let y2 = rect.top() + rect.height() * 0.26;
    p.add(Shape::line(
        vec![Pos2::new(x0, y0), Pos2::new(x1, y1), Pos2::new(x2, y2)],
        Stroke::new(1.8_f32, col),
    ));
}

fn mini_checkbox(ui: &mut Ui, id_salt: &str, val: &mut bool, accent: Color32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::click());
    let mut changed = false;
    if resp.clicked() {
        *val = !*val;
        changed = true;
    }
    let _ = ui.ctx().animate_bool_with_time(Id::new(id_salt), *val, 0.12);
    let fill = if *val { accent } else { BG_CTRL };
    let border = if *val { accent } else { BORDER_HOVER };
    ui.painter().rect_filled(rect, Rounding::same(4.0), fill);
    ui.painter().rect_stroke(rect, Rounding::same(4.0), Stroke::new(1.0_f32, border));
    if *val {
        draw_crisp_checkmark(ui.painter(), rect, ON_PRIMARY);
    }
    changed
}

fn pill_btn(ui: &mut Ui, label: &str, accent: Color32, active: bool) -> bool {
    let fg = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let bg = if active { accent } else { BG_CTRL };
    let border = if active { accent } else { BORDER_LINE };
    let btn = egui::Button::new(RichText::new(label).size(11.3).strong().color(fg))
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .rounding(Rounding::same(99.0))
        .min_size(Vec2::new(0.0, 28.0));
    ui.add(btn).clicked()
}

fn primary_btn(ui: &mut Ui, label: &str, accent: Color32) -> bool {
    let btn = egui::Button::new(RichText::new(label).size(12.0).strong().color(ON_PRIMARY))
        .fill(accent)
        .stroke(Stroke::new(1.0_f32, accent))
        .rounding(Rounding::same(99.0))
        .min_size(Vec2::new(0.0, 32.0));
    ui.add(btn).clicked()
}

fn count_chip(ui: &mut Ui, count: usize, active: bool) -> bool {
    let fg = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let bg = if active { ACCENT_AMBER } else { BG_CTRL };
    let btn = egui::Button::new(RichText::new(format!("{count}")).size(11.2).strong().color(fg))
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, if active { ACCENT_AMBER } else { BORDER_LINE }))
        .rounding(Rounding::same(99.0))
        .min_size(Vec2::new(26.0, 24.0));
    ui.add(btn).clicked()
}

fn mini_toggle(ui: &mut Ui, id_salt: &str, val: &mut bool, accent: Color32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(34.0, 19.0), Sense::click());
    let mut changed = false;
    if resp.clicked() {
        *val = !*val;
        changed = true;
    }
    let t = ui.ctx().animate_bool_with_time(Id::new(id_salt), *val, 0.14);
    let bg = if *val { accent } else { BG_CTRL };
    ui.painter().rect_filled(rect, Rounding::same(9.5), bg);
    ui.painter().rect_stroke(rect, Rounding::same(9.5), Stroke::new(1.0_f32, if *val { accent } else { BORDER_HOVER }));
    let cx = egui::lerp((rect.left() + 9.5)..=(rect.right() - 9.5), t);
    ui.painter().circle_filled(Pos2::new(cx, rect.center().y), 6.5, TEXT_PRIMARY);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dev(id: &str, name: &str, is_bt: bool, is_lap: bool, prof: &str) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: id.to_string(),
            name: name.to_string(),
            flow: "render".to_string(),
            is_bluetooth: is_bt,
            is_laptop_hint: is_lap,
            bt_profile: prof.to_string(),
            state_bits: 1,
            ..Default::default()
        }
    }

    #[test]
    fn test_clean_available_speakers_skips_hfp_and_sorts() {
        let devs = vec![
            mk_dev("bt-hfp", "Headset (X1 Hands-Free)", true, false, "HFP Hands-Free"),
            mk_dev("bt-a2dp", "Headphones (X1)", true, false, "A2DP Stereo"),
            mk_dev("lap", "Speakers (Realtek(R) Audio)", false, true, ""),
            mk_dev("wired", "Headphones (HP DHS-2111)", false, false, ""),
        ];
        let clean = clean_available_speakers(&devs);
        assert_eq!(clean.len(), 3);
        assert_eq!(clean[0].id, "wired");
        assert_eq!(clean[1].id, "lap");
        assert_eq!(clean[2].id, "bt-a2dp");
    }

    #[test]
    fn test_mono_profile_assigns_all_devices_to_mono_all() {
        let devs = vec![
            mk_dev("w", "Headphones (HP)", false, false, ""),
            mk_dev("l", "Speakers (Realtek)", false, true, ""),
            mk_dev("b", "Headphones (X1)", true, false, "A2DP Stereo"),
        ];
        let picks = auto_assign_for_profile(LayoutProfile::CombineAllMono, &devs, 3);
        assert_eq!(picks.len(), 3);
        assert!(picks.iter().all(|p| p.role == SpeakerRole::MonoAll));
    }

    #[test]
    fn test_stereo_multi_device_stacking_and_single_device_lr_split() {
        let lap = AudioDeviceInfo {
            channels: 2,
            ..mk_dev("lap1", "Speakers (Realtek(R) Audio)", false, true, "")
        };
        let b1 = AudioDeviceInfo {
            channels: 2,
            ..mk_dev("b1", "Headphones (X1)", true, false, "A2DP Stereo")
        };
        let mut picks = Vec::new();
        // Single 2-ch laptop speaker feeds BOTH Front Left (L) AND Front Right (R)!
        toggle_device_bus_in_role(&mut picks, &lap, SpeakerRole::FrontLeft, OutputBus::Left);
        toggle_device_bus_in_role(&mut picks, &lap, SpeakerRole::FrontRight, OutputBus::Right);
        assert_eq!(picks.len(), 2);
        assert!(picks.iter().any(|p| p.device_id == "lap1" && p.role == SpeakerRole::FrontLeft && p.output_bus == OutputBus::Left));
        assert!(picks.iter().any(|p| p.device_id == "lap1" && p.role == SpeakerRole::FrontRight && p.output_bus == OutputBus::Right));

        // Stack BT speaker on Front Left [L+R] without disturbing Realtek [L] or Realtek [R]!
        toggle_device_bus_in_role(&mut picks, &b1, SpeakerRole::FrontLeft, OutputBus::Both);
        assert_eq!(picks.iter().filter(|p| p.role == SpeakerRole::FrontLeft).count(), 2);
        assert_eq!(picks.iter().filter(|p| p.role == SpeakerRole::FrontRight).count(), 1);

        // Toggle Realtek [L] off leaves Realtek [R] and X1 [L+R] intact
        toggle_device_bus_in_role(&mut picks, &lap, SpeakerRole::FrontLeft, OutputBus::Left);
        assert_eq!(picks.len(), 2);
        assert!(picks.iter().any(|p| p.device_id == "lap1" && p.role == SpeakerRole::FrontRight && p.output_bus == OutputBus::Right));

        // Stereo auto-assign for 1 stereo device creates FL[L] + FR[R]
        let single_stereo = auto_assign_for_profile(LayoutProfile::Stereo20, &[lap], 1);
        assert_eq!(single_stereo.len(), 2);
        assert_eq!(single_stereo[0].output_bus, OutputBus::Left);
        assert_eq!(single_stereo[1].output_bus, OutputBus::Right);

        // Assigning Subwoofer in strict_sub_only strips full-range song roles on the same device/bus
        let mut sub_picks = vec![ConfiguredSpeakerPick {
            device_id: "x1".to_string(),
            device_name: "Headphones (X1)".to_string(),
            is_bluetooth: true,
            bt_mac: String::new(),
            role: SpeakerRole::FrontLR,
            output_bus: OutputBus::Both,
        }];
        let x1 = AudioDeviceInfo {
            channels: 2,
            ..mk_dev("x1", "Headphones (X1)", true, false, "A2DP Stereo")
        };
        toggle_device_bus_in_role_strict(&mut sub_picks, &x1, SpeakerRole::Subwoofer, OutputBus::Both, true);
        assert_eq!(sub_picks.len(), 1, "Subwoofer must strip FrontLR song mix from same bus");
        assert_eq!(sub_picks[0].role, SpeakerRole::Subwoofer);
    }

    #[test]
    fn test_surround_71_and_sub_auto_assignment() {
        let devs = vec![
            mk_dev("w", "Headphones (HP)", false, false, ""),
            mk_dev("l", "Speakers (Realtek)", false, true, ""),
            mk_dev("sub", "Headphones (X1 Woofer)", true, false, "A2DP Stereo"),
            mk_dev("sl", "Headphones (BT L)", true, false, "A2DP Stereo"),
            mk_dev("sr", "Headphones (BT R)", true, false, "A2DP Stereo"),
            mk_dev("bl", "Headphones (TR L)", true, false, "A2DP Stereo"),
        ];
        let picks71 = auto_assign_for_profile(LayoutProfile::Surround71, &devs, 6);
        assert_eq!(picks71.len(), 6);
        assert!(picks71.iter().any(|p| p.device_id == "sub" && p.role == SpeakerRole::Subwoofer));
        assert!(picks71.iter().any(|p| p.role == SpeakerRole::SideLeft));
        assert!(picks71.iter().any(|p| p.role == SpeakerRole::SideRight));
    }

    #[test]
    fn test_clean_available_speakers_hides_virtual_cables() {
        let devs = vec![
            mk_dev("w", "Headphones (HP)", false, false, ""),
            mk_dev("l", "Speakers (Realtek(R) Audio)", false, true, ""),
            mk_dev("v1", "CABLE Input (VB-Audio Virtual Cable)", false, false, ""),
            mk_dev("v2", "Voicemeeter Input (VB-Audio Voicemeeter VAIO)", false, false, ""),
            mk_dev("v3", "Oculus Virtual Audio Device", false, false, ""),
            mk_dev("b1", "Headphones (X1)", true, false, "A2DP Stereo"),
        ];
        let clean = clean_available_speakers(&devs);
        let ids: Vec<&str> = clean.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["w", "l", "b1"]);
    }

    #[test]
    fn test_recommend_profile_for_devices_scales_by_channels_and_speakers() {
        let dev = |id: &str, ch: i32| AudioDeviceInfo {
            channels: ch,
            ..mk_dev(id, id, false, false, "")
        };
        assert_eq!(recommend_profile_for_devices(&[]).0, LayoutProfile::Auto);
        assert_eq!(recommend_profile_for_devices(&[dev("mono", 1)]).0, LayoutProfile::CombineAllMono);
        assert_eq!(recommend_profile_for_devices(&[dev("lap", 2)]).0, LayoutProfile::Stereo20);
        assert_eq!(recommend_profile_for_devices(&[dev("hp", 2), dev("lap", 2)]).0, LayoutProfile::Auto);
        assert_eq!(recommend_profile_for_devices(&[dev("d1", 2), dev("d2", 2), dev("d3", 2)]).0, LayoutProfile::Surround51);
        assert_eq!(recommend_profile_for_devices(&[dev("avr51", 6)]).0, LayoutProfile::Surround51);
        assert_eq!(
            recommend_profile_for_devices(&[dev("1", 2), dev("2", 2), dev("3", 2), dev("4", 2), dev("5", 2), dev("6", 2)]).0,
            LayoutProfile::Surround71
        );
        assert_eq!(recommend_profile_for_devices(&[dev("avr71", 8)]).0, LayoutProfile::Surround71);
    }

    #[test]
    fn test_mono_bt_plus_stereo_laptop_channel_summary_is_3_channels() {
        let lap = AudioDeviceInfo {
            channels: 2,
            ..mk_dev("lap1", "Speakers (Realtek(R) Audio)", false, true, "")
        };
        let x1 = AudioDeviceInfo {
            channels: 1,
            ..mk_dev("x1", "Headphones (X1)", true, false, "A2DP Stereo")
        };
        let summary = format_channel_summary(&[lap.clone(), x1.clone()], 0, 1, 1);
        assert!(summary.contains("2 devices · 3 audio channels"), "Got: {summary}");
        assert!(summary.contains("Realtek(R) Audio 2-ch"), "Got: {summary}");
        assert!(summary.contains("X1 1-ch"), "Got: {summary}");

        let mut picks = vec![
            ConfiguredSpeakerPick {
                device_id: "x1".to_string(),
                device_name: "Headphones (X1)".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::FrontRight,
                output_bus: OutputBus::Right,
            },
            ConfiguredSpeakerPick {
                device_id: "lap1".to_string(),
                device_name: "Speakers (Realtek(R) Audio)".to_string(),
                is_bluetooth: false,
                bt_mac: String::new(),
                role: SpeakerRole::FrontLeft,
                output_bus: OutputBus::Left,
            },
        ];
        normalize_device_picks_to_mono(&mut picks, "x1");
        assert_eq!(picks[0].output_bus, OutputBus::Both);
        assert_eq!(picks[1].output_bus, OutputBus::Left);
    }

    #[test]
    fn test_compact_name_preserves_mobile_device_identity() {
        assert_eq!(compact_name("Lg (Mobile)"), "Lg (Mobile)");
        assert_eq!(compact_name("Moto g84 (Mobile)"), "Moto g84 (Mobile)");
        assert_eq!(compact_name("Headphones (2- X1)"), "2- X1");
        assert_eq!(compact_name("Speakers (Realtek(R) Audio)"), "Realtek(R) Audio");
    }
}
