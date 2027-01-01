use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ComboBox, FontFamily, FontId, Frame, Id, Label, Layout, Margin,
    Pos2, Rect, RichText, Rounding, ScrollArea, Sense, Shadow, Shape, Slider, Stroke, Ui, Vec2,
    ViewportCommand,
};

use crate::audio_router::{apply_laptop_makeup_to_settings, detect_virtual_bridge_cable, AudioRouter};
use crate::core_audio::is_virtual_audio_name;
use crate::device_setup::{DeviceSetupState, SetupAction};
use crate::media_decoder::{ffmpeg_path, refresh_ffmpeg_paths};
use crate::models::{
    apply_routing_preset_to_settings, apply_scanned_device_channels, device_channel_override_key,
    is_mobile_device_id, recommended_routing_preset_for_setup, ActiveSpeakerStatus, AppSettings,
    AudioDeviceInfo, ChannelMix, EngineTelemetry, EqSettings, LayoutProfile, OutputBus,
    RoutingMatrix, RoutingPresetChoice, SpeakerRole, Test30sStatus,
};
use crate::profile_picker::{ProfilePickerAction, ProfilePickerState};
use crate::settings_store::SettingsStore;
use crate::video_player::NativeVideoPlayer;

pub type FilePickerFn = Arc<dyn Fn() -> String + Send + Sync>;

// CenterStage Studio Design System Palette (Warm Obsidian & Champagne Gold)
pub(crate) const BG_APP: Color32 = Color32::from_rgb(13, 11, 10);            // #0D0B0A warm obsidian canvas
pub(crate) const BG_SIDEBAR: Color32 = Color32::from_rgb(17, 15, 13);        // #110F0D smoked espresso rail
pub(crate) const BG_CARD_LOW: Color32 = Color32::from_rgb(20, 18, 16);       // #141210 surface-container-low
pub(crate) const BG_CARD: Color32 = Color32::from_rgb(24, 21, 19);           // #181513 surface-container
pub(crate) const BG_SUBCARD: Color32 = Color32::from_rgb(29, 25, 22);        // #1D1916 speaker node inset card
pub(crate) const BG_WELL: Color32 = Color32::from_rgb(14, 12, 11);           // #0E0C0B recessed trough
pub(crate) const BG_CONTROL: Color32 = Color32::from_rgb(36, 31, 27);        // #241F1B dark espresso control
pub(crate) const BG_HOVER: Color32 = Color32::from_rgb(49, 42, 36);          // #312A24 warm hover
pub(crate) const BORDER_LINE: Color32 = Color32::from_rgb(46, 39, 33);       // #2E2721 warm hairline border
pub(crate) const TEXT_PRIMARY: Color32 = Color32::from_rgb(243, 236, 228);   // #F3ECE4 warm soft ivory
pub(crate) const TEXT_MUTED: Color32 = Color32::from_rgb(169, 158, 146);     // #A99E92 warm stone gray
pub(crate) const TEXT_DIM: Color32 = Color32::from_rgb(119, 110, 101);       // #776E65 warm taupe
pub(crate) const ACCENT_CYAN: Color32 = Color32::from_rgb(234, 200, 158);    // #EAC89E brushed champagne gold (primary accent)
pub(crate) const ON_PRIMARY: Color32 = Color32::from_rgb(27, 20, 14);         // #1B140E deep espresso on gold
pub(crate) const ACCENT_AMBER: Color32 = Color32::from_rgb(240, 176, 96);    // #F0B060 honey amber (Center / Crown / Warning)
pub(crate) const STATUS_SUCCESS: Color32 = Color32::from_rgb(82, 214, 148);  // #52D694 live emerald dot
pub(crate) const STATUS_RED: Color32 = Color32::from_rgb(242, 118, 108);     // #F2766C warm coral error/mute

const MATRIX_COLS: [&str; 8] = ["FL", "FR", "FC", "LFE", "SL", "SR", "BL", "BR"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Listen,
    Channels,
    AdvancedSettings,
    SpeakersSync,
    TuningEq,
    RoutingMedia,
    TestSync,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VectorIcon {
    Listen,
    Waveform,
    Sliders,
    Speakers,
    Headphones,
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
    Crown,
    Gear,
    User,
    Leaf,
    Bolt,
    Music,
    Moon,
    Check,
    Bars,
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DelayTrimChannel {
    External,
    Center,
    Rear,
    Woofer,
}

#[derive(Clone, PartialEq, Debug)]
enum CalibratedOverrideAction {
    SetLatencyMode(String),
    SetAutoAlign(bool),
    SetChannelDelayTrim {
        channel: DelayTrimChannel,
        next_ms: f64,
    },
    NudgeBtOffset {
        bt_id: String,
        delta_ms: f64,
    },
    SetBtOffsetExact {
        bt_id: String,
        next_ms: f64,
    },
    SetMobileTrim {
        mob_id: String,
        trim_ms: f64,
    },
    NudgeMobileTrim {
        mob_id: String,
        delta_ms: f64,
    },
    SetWooferCrossoverHz(f64),
    SetStrictSubOnly(bool),
    SetRoutingPreset(RoutingPresetChoice),
    SetCenterBleed(f64),
    SetMatrixCell {
        row: usize,
        col: usize,
        value: f64,
    },
    UnlockOnly,
}

#[derive(Clone, PartialEq, Debug)]
enum PendingReviewAction {
    SwapFrontCenter,
    ApplyRoutingPreset(RoutingPresetChoice),
    OverrideCalibratedSetting {
        setting_label: String,
        change_desc: String,
        action: CalibratedOverrideAction,
    },
    ResetDefaults,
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
    pending_action: Option<PendingReviewAction>,
    show_welcome_onboarding: bool,
    focused_test_flow: bool,
    show_ffmpeg_help: bool,
    show_sync_steps: bool,
    show_manual_trim: bool,
    dismissed_ear_guide: bool,
    selected_bt_tune_id: String,
    onboarding_opened_at: Instant,

    active_test_channel: String,
    tester_pan: f64,
    tester_vol: f64,
    test30_status: Test30sStatus,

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
    last_ui_poll_at: Instant,
    last_store_revision: u64,
    last_overlay_dev_rev: u64,
    last_dev_snapshot_rev: u64,
    recording_overlay_hotkey: bool,
    overlay_hotkey_draft: String,
    device_setup: DeviceSetupState,
    profile_picker: ProfilePickerState,
    return_to_profile_picker: bool,
    main_transition_start: Option<Instant>,
    adv_draft_laptop_role: SpeakerRole,
    adv_draft_multi_bt: bool,
    seen_active_dev_ids: Vec<String>,
    show_mobile_modal: bool,
    last_mobile_snapshot_rev: u64,
    mobile_lan_urls: Vec<crate::mobile_bridge::LanEndpointUrl>,
    mobile_lan_selected_idx: usize,
    mobile_modal_feedback: Option<(String, bool)>,
    mobile_pin_draft: String,
    mobile_usb_status: crate::mobile_bridge::UsbPhoneStatus,
    mobile_usb_scan_rx: Option<
        std::sync::mpsc::Receiver<(
            crate::mobile_bridge::UsbPhoneStatus,
            Vec<crate::mobile_bridge::LanEndpointUrl>,
            Option<(String, bool)>,
        )>,
    >,
}

impl CenterStageApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        _base_dir: std::path::PathBuf,
        store: Arc<SettingsStore>,
        router: Arc<AudioRouter>,
        open_media_fn: FilePickerFn,
        open_sub_fn: FilePickerFn,
    ) -> Self {
        apply_studio_theme(&cc.egui_ctx);
        let mut settings = store.get();
        let devices = router.cached_devices();
        let last_dev_snapshot_rev = router.device_snapshot_revision();
        let render_ids: Vec<String> = devices
            .iter()
            .filter(|d| d.flow == "render" && d.is_active())
            .map(|d| d.id.clone())
            .collect();
        let restore_prev_id = if !settings.virtual_master_output
            && !settings.virtual_master_prev_default_id.is_empty()
        {
            let prev = settings.virtual_master_prev_default_id.clone();
            settings.virtual_master_prev_default_id.clear();
            settings = store.save(settings, true);
            router.update_settings(settings.clone());
            Some(prev)
        } else {
            None
        };
        router.restore_startup_audio_async(render_ids, restore_prev_id);
        let telemetry = router.get_telemetry();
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

        let device_setup = DeviceSetupState::new(&settings, &devices);
        let mut profile_picker = ProfilePickerState::new(&settings, &devices);
        let (show_welcome_onboarding, picker_vis) = compute_initial_onboarding_visibility(&settings);
        profile_picker.visible = picker_vis;

        let adv_draft_laptop_role = if settings.laptop_role_unlocked {
            settings.laptop_speaker_role
        } else {
            SpeakerRole::Center
        };
        let adv_draft_multi_bt = settings.allow_multi_bt;
        let last_store_revision = store.revision();
        let last_overlay_dev_rev = crate::hotkey_overlay::external_device_revision();
        let overlay_hotkey_draft = settings.volume_overlay_hotkey.clone();
        let last_mobile_snapshot_rev = router.mobile_bridge().snapshot_revision();
        let mobile_pin_draft = if !settings.mobile_bridge_pin.is_empty() {
            settings.mobile_bridge_pin.clone()
        } else {
            router.mobile_bridge().pin()
        };

        let mut app = Self {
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
            pending_action: None,
            show_welcome_onboarding,
            focused_test_flow: false,
            show_ffmpeg_help: false,
            show_sync_steps: true,
            show_manual_trim: false,
            dismissed_ear_guide: false,
            selected_bt_tune_id: String::new(),
            onboarding_opened_at: Instant::now(),
            active_test_channel: "none".to_string(),
            tester_pan: 0.0,
            tester_vol: 0.55,
            test30_status: Test30sStatus {
                total_sec: 30.0,
                phase: "idle".to_string(),
                phase_label: "Ready".to_string(),
                ..Default::default()
            },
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
            last_ui_poll_at: Instant::now(),
            last_store_revision,
            last_overlay_dev_rev,
            last_dev_snapshot_rev,
            recording_overlay_hotkey: false,
            overlay_hotkey_draft,
            device_setup,
            profile_picker,
            return_to_profile_picker: false,
            main_transition_start: None,
            adv_draft_laptop_role,
            adv_draft_multi_bt,
            seen_active_dev_ids: Vec::new(),
            show_mobile_modal: false,
            last_mobile_snapshot_rev,
            mobile_lan_urls: Vec::new(),
            mobile_lan_selected_idx: 0,
            mobile_modal_feedback: None,
            mobile_pin_draft,
            mobile_usb_status: crate::mobile_bridge::UsbPhoneStatus::default(),
            mobile_usb_scan_rx: None,
        };
        app.refresh_mobile_urls();
        app
    }

    fn show_toast(&mut self, msg: impl Into<String>, is_err: bool) {
        self.toast_msg = Some((msg.into(), is_err, Instant::now() + Duration::from_secs(4)));
    }

    fn commit_settings(&mut self, persist: bool) {
        self.settings = self.store.save(self.settings.clone(), persist);
        self.last_store_revision = self.store.revision();
        self.router.update_settings(self.settings.clone());
        if persist {
            self.save_dirty_at = None;
            self.save_status = "All changes saved".to_string();
        } else {
            self.save_dirty_at = Some(Instant::now() + Duration::from_millis(380));
            self.save_status = "Updating...".to_string();
        }
    }

    fn apply_overlay_hotkey_change(&mut self, enabled: bool, raw_hotkey: &str) -> Result<(), String> {
        let trimmed = raw_hotkey.trim();
        let canonical = if trimmed.is_empty() {
            crate::hotkey_overlay::DEFAULT_OVERLAY_HOTKEY.to_string()
        } else {
            crate::hotkey_overlay::parse_hotkey_spec(trimmed)?.canonical
        };
        self.settings.volume_overlay_enabled = enabled;
        self.settings.volume_overlay_hotkey = canonical.clone();
        self.overlay_hotkey_draft = canonical;
        self.commit_settings(true);
        crate::hotkey_overlay::set_recording_pause(false);
        crate::hotkey_overlay::notify_settings_changed();
        Ok(())
    }

    fn poll_hotkey_recorder(&mut self, ctx: &egui::Context) {
        if !self.recording_overlay_hotkey {
            return;
        }
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                repeat: false,
                modifiers,
            } = ev
            {
                let effective_key = if matches!(key, egui::Key::Escape) {
                    key
                } else {
                    physical_key.unwrap_or(key)
                };
                if effective_key == egui::Key::Escape
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.shift
                {
                    self.recording_overlay_hotkey = false;
                    crate::hotkey_overlay::set_recording_pause(false);
                    self.show_toast("Shortcut recording cancelled", false);
                    return;
                }
                match crate::hotkey_overlay::format_egui_key_as_hotkey(effective_key, modifiers) {
                    Ok(canon) => {
                        self.recording_overlay_hotkey = false;
                        if let Err(e) = self.apply_overlay_hotkey_change(true, &canon) {
                            self.show_toast(e, true);
                        } else {
                            self.show_toast(format!("Global volume overlay shortcut set to {canon}"), false);
                        }
                        return;
                    }
                    Err(hint) => {
                        self.show_toast(hint, true);
                        return;
                    }
                }
            }
        }
    }

    fn desired_engine_mode(&self) -> &'static str {
        let modal_solo_playing = (self.device_setup.visible && !self.device_setup.testing_device_id.is_empty())
            || (self.profile_picker.visible
                && (!self.profile_picker.testing_device_id.is_empty()
                    || self.profile_picker.sync_clap_playing));
        desired_mode_for_state(
            self.active_tab,
            self.profile_picker.visible || self.device_setup.visible || self.show_welcome_onboarding,
            self.test30_status.running || self.telemetry.auto_sync.running,
            self.active_test_channel != "none" || self.telemetry.tester.playing || modal_solo_playing,
            self.telemetry.media.loaded,
        )
    }

    fn switch_tab(&mut self, tab: NavTab, ctx: &egui::Context) {
        self.active_tab = tab;
        if tab != NavTab::TestSync {
            self.focused_test_flow = false;
        }
        match tab {
            NavTab::Listen | NavTab::RoutingMedia | NavTab::TestSync => {
                self.router.set_mode(self.desired_engine_mode());
            }
            // Technical & Channels tabs keep the active playback engine running uninterrupted
            NavTab::Channels | NavTab::AdvancedSettings | NavTab::SpeakersSync | NavTab::TuningEq => {}
        }
        if tab != NavTab::RoutingMedia && self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
    }

    fn restore_active_tab_mode(&self) {
        self.router.set_mode(self.desired_engine_mode());
    }

    fn stop_setup_test_tone(&self) {
        self.router.set_tester(false, "none", 0.0, self.tester_vol);
        self.router.update_settings(self.settings.clone());
        self.restore_active_tab_mode();
    }

    fn poll_async(&mut self) {
        if self.device_setup.poll() {
            self.stop_setup_test_tone();
        }
        if self.router.take_ui_device_changed() {
            self.device_setup.on_os_device_change(&self.settings);
            self.router.refresh_devices_async();
            self.refresh_mobile_urls();
        }
        let snap_rev = self.router.device_snapshot_revision();
        let mob_rev = self.router.mobile_bridge().snapshot_revision();
        if snap_rev != self.last_dev_snapshot_rev || mob_rev != self.last_mobile_snapshot_rev {
            self.last_dev_snapshot_rev = snap_rev;
            self.last_mobile_snapshot_rev = mob_rev;
            self.devices = self.router.cached_devices();
            self.device_setup.cached_audio_devices = self.devices.clone();
            if self.profile_picker.visible {
                self.profile_picker.sync_with_devices(&self.devices);
            }
        }
        if !self.device_setup.cached_audio_devices.is_empty()
            && self.device_setup.cached_audio_devices.len() != self.devices.len()
        {
            let mut next = self.device_setup.cached_audio_devices.clone();
            for m in self.router.mobile_bridge().connected_devices_info() {
                if !next.iter().any(|d| d.id.eq_ignore_ascii_case(&m.id)) {
                    next.push(m);
                }
            }
            self.device_setup.cached_audio_devices = next.clone();
            self.devices = next;
            if self.profile_picker.visible {
                self.profile_picker.sync_with_devices(&self.devices);
            }
        }

        if let Some(ref usb) = self.device_setup.usb_phone_hint {
            if self.profile_picker.usb_phone_hint.as_ref().map(|u| &u.summary) != Some(&usb.summary) {
                self.profile_picker.usb_phone_hint = Some(usb.clone());
                if !self.show_mobile_modal {
                    self.mobile_usb_status = usb.clone();
                }
            }
        }
        if let Some(ref rx) = self.mobile_usb_scan_rx {
            if let Ok((st, urls, fb)) = rx.try_recv() {
                self.mobile_usb_scan_rx = None;
                self.mobile_usb_status = st.clone();
                self.device_setup.usb_phone_hint = Some(st.clone());
                self.profile_picker.usb_phone_hint = Some(st);
                self.mobile_lan_urls = urls;
                self.mobile_lan_selected_idx = 0;
                if let Some(f) = fb {
                    self.mobile_modal_feedback = Some(f);
                }
            }
        }

        let store_rev = self.store.revision();
        if store_rev != self.last_store_revision {
            self.settings = self.store.get();
            self.last_store_revision = store_rev;
            self.overlay_hotkey_draft = self.settings.volume_overlay_hotkey.clone();
        }
        let ov_dev_rev = crate::hotkey_overlay::external_device_revision();
        if ov_dev_rev != self.last_overlay_dev_rev {
            self.last_overlay_dev_rev = ov_dev_rev;
            self.devices = self.router.cached_devices();
            self.router.refresh_devices_async();
        }

        // Throttle telemetry polling & peak decay smoothly (~30 fps cap) to eliminate UI frame overhead
        let ui_poll_due = self.last_ui_poll_at.elapsed() >= Duration::from_millis(32);
        if ui_poll_due {
            self.last_ui_poll_at = Instant::now();
            self.telemetry = self.router.get_telemetry();
            let sync_snap = self.router.get_auto_sync_status();
            if sync_snap.running || !sync_snap.steps.is_empty() {
                self.telemetry.auto_sync = sync_snap;
            }
            if let Some((offsets, reset_trims)) = self.router.take_pending_calibration() {
                self.settings.calibrated_device_offsets_ms = offsets;
                if reset_trims {
                    self.settings.external_delay_ms = 0.0;
                    self.settings.laptop_delay_ms = 0.0;
                    self.settings.rear_delay_ms = 0.0;
                    self.settings.rear_right_delay_ms = 0.0;
                }
                self.settings.auto_sync_enabled = true;
                self.settings.test_calibration_locked = true;
                let msg = if self.telemetry.auto_sync.summary_message.is_empty() {
                    "Auto-Sync calibration completed (delay settings locked)".to_string()
                } else {
                    self.telemetry.auto_sync.summary_message.clone()
                };
                self.settings.test_calibrated_summary = msg.clone();
                self.dismissed_ear_guide = false;
                self.commit_settings(true);
                self.show_toast(msg, false);
            }
            self.test30_status = self.router.get_30s_test_status();
            if let Some(adj) = self.router.take_pending_30s_adjustment() {
                if !adj.calibrated_offsets_ms.is_empty() {
                    self.settings.calibrated_device_offsets_ms = adj.calibrated_offsets_ms;
                }
                if adj.reset_manual_trims {
                    self.settings.external_delay_ms = 0.0;
                    self.settings.laptop_delay_ms = 0.0;
                    self.settings.rear_delay_ms = 0.0;
                    self.settings.rear_right_delay_ms = 0.0;
                    self.settings.auto_sync_enabled = true;
                }
                if let Some(mode) = adj.latency_mode {
                    self.settings.latency_mode = mode;
                }
                if let Some(xo) = adj.woofer_crossover_hz {
                    self.settings.woofer_crossover_hz = xo;
                }
                if let Some(rp) = adj.routing_preset {
                    apply_routing_preset_to_settings(&mut self.settings, rp);
                }
                if let Some((ref lap_id, lap_role, gain_db)) = adj.laptop_makeup_gain {
                    let split_fr = self.settings.configured_speakers.iter().any(|p| p.role == SpeakerRole::FrontLeft)
                        && self.settings.configured_speakers.iter().any(|p| p.role == SpeakerRole::FrontRight);
                    apply_laptop_makeup_to_settings(&mut self.settings, lap_id, lap_role, gain_db, split_fr);
                }
                if adj.lock_calibrated_values {
                    self.settings.test_calibration_locked = true;
                    self.settings.test_calibrated_summary = adj.summary.clone();
                }
                self.commit_settings(true);
                self.show_toast(adj.summary, false);
            }
            // Keep Live audio forwarding running whenever 30s Test finishes or Cinema 5.1 has no file loaded
            let want_mode = self.desired_engine_mode();
            if want_mode == "live" && self.telemetry.mode == "test" {
                self.router.set_mode("live");
            }
            self.master_mute = self.router.master_mute();
            if self.telemetry.media.loaded {
                self.media_vol = self.telemetry.media.volume as f32;
                self.av_offset_ms = self.telemetry.media.av_offset_ms as f32;
            }
            self.restore_newly_connected_device_gains();

            // Auto-stop active test tone only once router is settled in test mode and its target disconnected
            if self.active_test_channel != "none"
                && !self.device_setup.visible
                && !self.profile_picker.visible
                && self.telemetry.mode == "test"
                && !self.telemetry.status.starts_with("Reconnecting")
            {
                let conn_cnt = connected_physical_count(&self.telemetry, &self.settings);
                let still_ok = if self.active_test_channel == "pan" {
                    tester_pad_cardspec(&self.telemetry, &self.settings, conn_cnt, "fl").2
                        || tester_pad_cardspec(&self.telemetry, &self.settings, conn_cnt, "fr").2
                        || tester_pad_cardspec(&self.telemetry, &self.settings, conn_cnt, "fc").2
                } else {
                    tester_pad_cardspec(&self.telemetry, &self.settings, conn_cnt, &self.active_test_channel).2
                };
                if !still_ok {
                    self.active_test_channel = "none".to_string();
                    self.router.set_tester(false, "none", 0.0, self.tester_vol);
                }
            }

            // Peak-hold tracking for smoother studio meters
            let split_fr = has_split_front_telemetry(&self.telemetry);
            let fr_muted = if split_fr { self.settings.mute_front_right } else { self.settings.mute_external };
            let vals = [
                if self.master_mute || self.settings.mute_external { 0.0 } else { self.telemetry.ext_left },
                if self.master_mute || fr_muted { 0.0 } else { self.telemetry.ext_right },
                if self.master_mute || self.settings.mute_laptop { 0.0 } else { self.telemetry.lap_left.max(self.telemetry.lap_right) },
                if self.master_mute || self.settings.mute_rear || !self.settings.enable_rear { 0.0 } else { self.telemetry.rear_left },
                if self.master_mute || self.settings.mute_rear_right || !self.settings.enable_rear { 0.0 } else { self.telemetry.rear_right },
                if self.master_mute || self.settings.mute_woofer || !self.settings.enable_woofer { 0.0 } else { self.telemetry.woofer_level },
            ];
            for i in 0..6 {
                if vals[i] >= self.meter_peaks[i] {
                    self.meter_peaks[i] = vals[i];
                    self.meter_peak_hold_ticks[i] = 12;
                } else if self.meter_peak_hold_ticks[i] > 0 {
                    self.meter_peak_hold_ticks[i] -= 1;
                } else {
                    self.meter_peaks[i] *= 0.88;
                }
            }
        }

        if let Some(deadline) = self.save_dirty_at {
            if Instant::now() >= deadline {
                self.commit_settings(true);
            }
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
        // Snapshot focus & key presses separately so egui's non-reentrant Context RwLock never self-deadlocks.
        let nothing_focused = ctx.memory(|m| m.focused().is_none());
        let (k_space, k_left, k_right, k_f, k_esc, k_m) = ctx.input(|inp| {
            (
                inp.key_pressed(egui::Key::Space),
                inp.key_pressed(egui::Key::ArrowLeft),
                inp.key_pressed(egui::Key::ArrowRight),
                inp.key_pressed(egui::Key::F),
                inp.key_pressed(egui::Key::Escape),
                inp.key_pressed(egui::Key::M),
            )
        });
        if self.active_tab == NavTab::RoutingMedia && self.telemetry.media.loaded {
            if k_space {
                let act = if self.telemetry.media.playing { "pause" } else { "play" };
                self.router.control_media(act, 0.0);
                return;
            } else if k_left {
                let tgt = (self.telemetry.media.position_sec - 10.0).max(0.0);
                self.router.control_media("seek", tgt);
            } else if k_right {
                let dur = self.telemetry.media.duration_sec.max(0.0);
                let tgt = (self.telemetry.media.position_sec + 10.0).min(dur);
                self.router.control_media("seek", tgt);
            } else if k_f {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
            } else if k_esc && self.fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            }
        } else if k_space
            && nothing_focused
            && !self.show_welcome_onboarding
            && !self.profile_picker.visible
            && !self.device_setup.visible
            && !self.test30_status.running
            && !self.focused_test_flow
        {
            if self.telemetry.running {
                self.router.stop_async();
            } else {
                self.router.start_async();
            }
            self.telemetry = self.router.get_telemetry();
        }
        if k_m && nothing_focused {
            self.router.set_master_mute(!self.master_mute);
        }
    }

    fn render_sidebar(&mut self, ui: &mut Ui) {
        let panel_rect = ui.max_rect();
        paint_ambient_silk_waves(ui.painter_at(panel_rect), panel_rect, true);

        let t_now = ui.ctx().input(|i| i.time) as f32;
        let active_sig = self.telemetry.running && self.telemetry.signal_detected;

        ui.vertical(|ui| {
            ui.add_space(10.0);
            ui.vertical_centered(|ui| {
                crate::brand_icon::paint_studio_brand_mark(
                    ui,
                    "sidebar_studio_logo",
                    Vec2::new(40.0, 40.0),
                    active_sig,
                    t_now,
                    self.device_setup.reduced_motion,
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("CenterStage")
                        .size(16.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("Audio")
                        .size(13.0)
                        .color(TEXT_MUTED),
                );
            });

            ui.add_space(16.0);

            let main_items = [
                (NavTab::Listen, VectorIcon::Waveform, "Mixer"),
                (NavTab::Channels, VectorIcon::Sliders, "Channels"),
                (NavTab::RoutingMedia, VectorIcon::Movie, "Cinema 5.1"),
                (NavTab::TestSync, VectorIcon::Refresh, "Test & Sync"),
            ];
            for (tab, icon, label) in main_items {
                let active = self.active_tab == tab;
                if sidebar_nav_button(ui, icon, label, active) {
                    self.switch_tab(tab, ui.ctx());
                }
                ui.add_space(4.0);
            }

            if self.show_advanced {
                ui.add_space(6.0);
                ui.label(RichText::new("  ADVANCED").size(9.5).color(TEXT_DIM));
                ui.add_space(3.0);
                for (tab, icon, label) in [
                    (NavTab::AdvancedSettings, VectorIcon::Sliders, "Overrides"),
                    (NavTab::SpeakersSync, VectorIcon::Speakers, "Speakers & Sync"),
                    (NavTab::TuningEq, VectorIcon::Bars, "Tuning & EQ"),
                ] {
                    let active = self.active_tab == tab;
                    if sidebar_nav_button(ui, icon, label, active) {
                        self.switch_tab(tab, ui.ctx());
                    }
                    ui.add_space(3.0);
                }
            }

            let avail_bottom = (ui.available_height() - 114.0).max(8.0);
            ui.add_space(avail_bottom);

            let ctx_copy = ui.ctx().clone();
            if sidebar_util_button(
                ui,
                VectorIcon::Gear,
                "Settings",
                self.show_advanced && self.active_tab == NavTab::AdvancedSettings,
            ) {
                self.show_advanced = !self.show_advanced;
                if self.show_advanced {
                    self.adv_draft_laptop_role = if self.settings.laptop_role_unlocked {
                        self.settings.laptop_speaker_role
                    } else {
                        SpeakerRole::Center
                    };
                    self.adv_draft_multi_bt = self.settings.allow_multi_bt;
                    self.switch_tab(NavTab::AdvancedSettings, &ctx_copy);
                } else if matches!(
                    self.active_tab,
                    NavTab::AdvancedSettings | NavTab::SpeakersSync | NavTab::TuningEq
                ) {
                    self.switch_tab(NavTab::Listen, &ctx_copy);
                }
            }
            ui.add_space(2.0);
            if sidebar_util_button(ui, VectorIcon::Test, "Instructions", self.show_welcome_onboarding) {
                self.show_welcome_onboarding = true;
                self.onboarding_opened_at = Instant::now();
            }
            ui.add_space(2.0);
            if sidebar_util_button(ui, VectorIcon::Info, "About", self.show_about) {
                self.show_about = !self.show_about;
            }
        });
    }

    fn render_top_bar(&mut self, ui: &mut Ui, show_brand_inline: bool) {
        let bar_rect = ui.max_rect();
        paint_ambient_silk_waves(ui.painter_at(bar_rect), bar_rect, false);

        ui.horizontal(|ui| {
            if show_brand_inline {
                let active_sig = self.telemetry.running && self.telemetry.signal_detected;
                let t_now = ui.ctx().input(|i| i.time) as f32;
                crate::brand_icon::paint_studio_brand_mark(
                    ui,
                    "top_hdr_logo",
                    Vec2::new(26.0, 26.0),
                    active_sig,
                    t_now,
                    self.device_setup.reduced_motion,
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("CenterStage Audio")
                        .size(15.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(10.0);
            }

            // Segmented Studio Navigation Pills (Sidebar hosts Advanced sub-tabs cleanly)
            let tabs: &[(NavTab, VectorIcon, &str)] = if show_brand_inline && self.show_advanced {
                &[
                    (NavTab::Listen, VectorIcon::Waveform, "Mixer"),
                    (NavTab::Channels, VectorIcon::Sliders, "Channels"),
                    (NavTab::AdvancedSettings, VectorIcon::Sliders, "Overrides"),
                    (NavTab::SpeakersSync, VectorIcon::Speakers, "Speakers"),
                    (NavTab::TuningEq, VectorIcon::Bars, "EQ"),
                    (NavTab::RoutingMedia, VectorIcon::Movie, "Cinema"),
                    (NavTab::TestSync, VectorIcon::Refresh, "Test"),
                ]
            } else {
                &[
                    (NavTab::Listen, VectorIcon::Waveform, "Mixer"),
                    (NavTab::Channels, VectorIcon::Sliders, "Channels"),
                    (NavTab::RoutingMedia, VectorIcon::Movie, "Cinema 5.1"),
                    (NavTab::TestSync, VectorIcon::Refresh, "Test & Sync"),
                ]
            };

            Frame::none()
                .fill(BG_CARD_LOW)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .inner_margin(Margin::same(3.0))
                .rounding(Rounding::same(99.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        for &(tab, icon, label) in tabs {
                            let active = self.active_tab == tab;
                            if nav_pill_button(ui, icon, label, active) {
                                self.switch_tab(tab, ui.ctx());
                            }
                        }
                    });
                });

            // Right: Advanced Crown Pill, Latency + Active Status, Circular Volume Knob, Mute All, Pause
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let pause_lbl = if self.telemetry.running { "Pause" } else { "Resume" };
                let pause_icon = if self.telemetry.running {
                    VectorIcon::Pause
                } else {
                    VectorIcon::Play
                };
                if pill_chrome_button(
                    ui,
                    Some(pause_icon),
                    pause_lbl,
                    !self.telemetry.running,
                    ACCENT_CYAN,
                    "Space to toggle Pause / Resume engine",
                ) {
                    if self.telemetry.running {
                        self.router.stop_async();
                    } else {
                        self.router.start_async();
                    }
                    self.telemetry = self.router.get_telemetry();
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

                // Rotary Circular Master Volume Ring Knob + Percentage Readout
                let mut m_pct = (self.settings.master_volume.clamp(0.0, 1.0) * 100.0) as f32;
                let (kv_chg, kv_stop) = master_volume_knob(ui, &mut m_pct, self.master_mute);
                if kv_chg {
                    self.settings.master_volume = (m_pct / 100.0) as f64;
                    self.commit_settings(false);
                }
                if kv_stop {
                    self.commit_settings(true);
                }

                // Compact status pill (emerald green dot when connected/running)
                let conn_count = connected_physical_count(&self.telemetry, &self.settings);
                let badge_delay_ms =
                    compute_badge_delay_ms(&self.telemetry, &self.settings, conn_count);
                let dot_col = if !self.telemetry.running || conn_count == 0 {
                    TEXT_DIM
                } else if self.telemetry.feedback_blocked || !self.telemetry.error.is_empty() {
                    STATUS_RED
                } else if self.telemetry.warning.contains("browser sync")
                    || self.telemetry.warning.contains("Browser Audio Note")
                {
                    ACCENT_AMBER
                } else {
                    STATUS_SUCCESS
                };
                let status_tip = if self.settings.show_technical_details {
                    format!(
                        "Status: {}\nConnected Speakers: {}\nSample Rate: {} Hz\nActive Delay: {:.1} ms (BT Software: {:.1} ms | HW Floor: {:.1} ms | Drift: {:+.1} ppm)",
                        self.telemetry.status,
                        conn_count,
                        self.telemetry.sample_rate,
                        badge_delay_ms,
                        self.telemetry.bt_software_delay_ms,
                        self.telemetry.bt_hardware_floor_ms,
                        self.telemetry.drift_ppm,
                    )
                } else if !self.telemetry.sync_note.is_empty() {
                    format!(
                        "Connected Speakers: {}\nSync Delay: {:.1} ms\n{}",
                        conn_count, badge_delay_ms, self.telemetry.sync_note
                    )
                } else {
                    format!(
                        "Connected Speakers: {}\nSync Delay: {:.1} ms",
                        conn_count, badge_delay_ms
                    )
                };
                let badge_resp = Frame::none()
                    .fill(BG_CARD_LOW)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::symmetric(12.0, 6.0))
                    .rounding(Rounding::same(99.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("{:.1} ms  ·  {} active", badge_delay_ms, conn_count))
                                    .size(11.8)
                                    .family(FontFamily::Monospace)
                                    .color(TEXT_PRIMARY),
                            );
                            let (dot_r, _) =
                                ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                            ui.painter().circle_filled(dot_r.center(), 4.2_f32, dot_col);
                        });
                    })
                    .response;
                dark_tooltip(badge_resp, &status_tip);

                if pill_chrome_button(
                    ui,
                    Some(VectorIcon::Crown),
                    if self.show_advanced { "Simple View" } else { "Advanced" },
                    self.show_advanced,
                    ACCENT_AMBER,
                    "Open Advanced Settings (role overrides, multi-Bluetooth, delays, EQ & Matrix) or return to Simple View",
                ) {
                    self.show_advanced = !self.show_advanced;
                    if self.show_advanced {
                        self.adv_draft_laptop_role = if self.settings.laptop_role_unlocked {
                            self.settings.laptop_speaker_role
                        } else {
                            SpeakerRole::Center
                        };
                        self.adv_draft_multi_bt = self.settings.allow_multi_bt;
                        self.switch_tab(NavTab::AdvancedSettings, ui.ctx());
                    } else if matches!(
                        self.active_tab,
                        NavTab::AdvancedSettings | NavTab::SpeakersSync | NavTab::TuningEq
                    ) {
                        self.switch_tab(NavTab::Listen, ui.ctx());
                    }
                }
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
            .fill(Color32::from_rgb(33, 23, 15))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(142, 92, 42)))
            .inner_margin(Margin::symmetric(14.0, 8.0))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let avail_w = ui.available_width();
                let btn_reserve = 348.0_f32;
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new((avail_w - btn_reserve - 10.0).max(160.0), 0.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            paint_icon(ui, VectorIcon::Warning, Vec2::new(16.0, 16.0), ACCENT_AMBER);
                            ui.add_space(6.0);
                            ui.add(
                                Label::new(
                                    RichText::new(msg)
                                        .size(12.0)
                                        .color(Color32::from_rgb(245, 224, 194)),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.telemetry.warning.contains("Cinema 5.1")
                            && self.active_tab != NavTab::RoutingMedia
                        {
                            if pill_chrome_button(
                                ui,
                                Some(VectorIcon::Movie),
                                "Open Cinema 5.1",
                                false,
                                ACCENT_CYAN,
                                "Switch to Cinema 5.1 player for 0 ms synchronized Dolby 5.1 across all speakers",
                            ) {
                                let ctx_c = ui.ctx().clone();
                                self.switch_tab(NavTab::RoutingMedia, &ctx_c);
                            }
                        }
                        if !self.settings.virtual_master_output
                            && self.telemetry.virtual_bridge_installed
                            && self.telemetry.warning.contains("Virtual Master")
                        {
                            if pill_chrome_button(
                                ui,
                                Some(VectorIcon::Check),
                                "Enable Virtual Master",
                                false,
                                STATUS_SUCCESS,
                                "Route Windows default through Virtual Master Cable for 0% L/R bleed in browsers",
                            ) {
                                if let Some(cable) = detect_virtual_bridge_cable(&self.devices) {
                                    self.activate_virtual_master_bridge(&cable);
                                    self.commit_settings(true);
                                }
                            }
                        }
                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::Refresh),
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
                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::Speakers),
                            "Sound Output",
                            false,
                            ACCENT_CYAN,
                            "Open Windows Sound settings to inspect default output endpoint",
                        ) {
                            crate::core_audio::open_windows_sound_settings();
                        }
                        if pill_chrome_button(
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
                            let cnt = ids.len();
                            for d in &mut self.devices {
                                if d.flow == "render" {
                                    d.win_muted = false;
                                    if d.win_volume_pct < 80 {
                                        d.win_volume_pct = 80;
                                    }
                                }
                            }
                            self.router.unmute_render_endpoints_async(ids, 80);
                            self.show_toast(
                                format!("Raising Windows volume to >=80% on {cnt} speaker(s)…"),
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
        let cards = build_listen_stage_cards(&self.telemetry, &self.settings);
        let meters = collect_active_meter_rows(&self.telemetry, &self.settings);
        let any_bt = any_bt_connected(&self.telemetry, &self.settings, &self.devices);
        let two_rows = cards.len() >= 4;

        // Top Hero Row: Left = Dynamic Spatial Speaker Stage (64%), Right = Dynamic Live Levels (36%)
        let avail_w = ui.available_width();
        let avail_h = ui.available_height();
        let gap = 14.0_f32;
        let stage_w = ((avail_w - gap) * 0.64).max(400.0);
        let meter_w = (avail_w - gap - stage_w).max(240.0);
        let hero_h = if two_rows {
            (avail_h - 188.0).clamp(235.0, 325.0)
        } else {
            (avail_h - 188.0).clamp(225.0, 300.0)
        };

        ui.add_space(2.0);
        ui.horizontal_top(|ui| {
            // Dynamic Interactive Speaker Stage Card
            ui.allocate_ui_with_layout(Vec2::new(stage_w, hero_h), Layout::top_down(Align::LEFT), |ui| {
                studio_card(ui, |ui| {
                    ui.set_min_height((hero_h - 24.0).max(210.0));
                    ui.horizontal(|ui| {
                        let (bar_r, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                        ui.painter().rect_filled(bar_r, Rounding::same(1.5), ACCENT_CYAN);
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("Speaker Stage")
                                .size(14.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let live_badge = match self.telemetry.mode.as_str() {
                                "media" => "5.1 Split Active",
                                "test" => "Tester Active",
                                _ if self.telemetry.virtual_bridge_active => "Virtual Master",
                                _ => "Live Center-Fill",
                            };
                            Frame::none()
                                .fill(ACCENT_CYAN)
                                .inner_margin(Margin::symmetric(12.0, 4.0))
                                .rounding(Rounding::same(99.0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(live_badge).size(11.3).strong().color(ON_PRIMARY));
                                });

                            // Circular Refresh icon button in Speaker Stage header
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
                    ui.add_space(if two_rows { 6.0 } else { 12.0 });

                    self.render_interactive_speaker_stage(ui, &cards);
                });
            });

            ui.add_space(gap);

            // Dynamic Live Levels Card
            ui.allocate_ui_with_layout(Vec2::new(meter_w, hero_h), Layout::top_down(Align::LEFT), |ui| {
                studio_card(ui, |ui| {
                    ui.set_min_height((hero_h - 24.0).max(210.0));
                    ui.horizontal(|ui| {
                        paint_icon(ui, VectorIcon::Bars, Vec2::new(14.0, 14.0), ACCENT_CYAN);
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Live Levels")
                                .size(14.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (dot_r, _) = ui.allocate_exact_size(Vec2::new(7.0, 7.0), Sense::hover());
                            let st_dot = if self.telemetry.signal_detected {
                                STATUS_SUCCESS
                            } else {
                                TEXT_DIM
                            };
                            ui.painter().circle_filled(dot_r.center(), 3.2_f32, st_dot);
                            if !self.telemetry.signal_detected {
                                ui.label(
                                    RichText::new("No audio playing")
                                        .size(11.3)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!(
                                        "Center {:.0}%",
                                        self.telemetry.center_activity * 100.0
                                    ))
                                    .size(11.3)
                                    .color(ACCENT_AMBER),
                                );
                            }
                        });
                    });
                    ui.add_space(8.0);

                    meter_scale_ticks(ui);
                    ui.add_space(4.0);

                    let row_gap = match meters.len() {
                        0..=3 => 10.0,
                        4 => 6.0,
                        _ => 2.5,
                    };
                    if meters.is_empty() && extra_active_speakers(&self.telemetry).is_empty() {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("No active speakers connected")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    } else {
                        let extra_spks = extra_active_speakers(&self.telemetry);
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
                            if idx + 1 < meters.len() || !extra_spks.is_empty() {
                                ui.add_space(row_gap);
                            }
                        }
                        for (idx, sp) in extra_spks.iter().enumerate() {
                            let lbl = format!(
                                "{} · {}",
                                sp.role.short_label(),
                                short_device_label(&sp.device_name, "Speaker")
                            );
                            let hold = (sp.level * 1.04).clamp(0.0, 1.0);
                            meter_row(
                                ui,
                                &lbl,
                                sp.level,
                                hold,
                                ACCENT_CYAN,
                                sp.clipping,
                                self.master_mute,
                            );
                            if idx + 1 < extra_spks.len() {
                                ui.add_space(row_gap);
                            }
                        }
                        if !self.telemetry.signal_detected {
                            ui.add_space(8.0);
                            paint_idle_listening_wave(
                                ui,
                                ui.ctx().input(|i| i.time) as f32,
                                self.device_setup.reduced_motion,
                            );
                        }
                    }

                    ui.add_space(8.0);
                    // Clean Input activity strip: active channels warm gold, unused subtle warm taupe
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Input:").size(10.5).color(TEXT_MUTED));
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
                                    .size(9.8)
                                    .color(if active_ch { TEXT_MUTED } else { TEXT_DIM }),
                            );
                            let (r, _) =
                                ui.allocate_exact_size(Vec2::new(15.0, 5.0), Sense::hover());
                            ui.painter().rect_filled(r, Rounding::same(2.5), BG_CONTROL);
                            if pct > 0.005 {
                                let f = Rect::from_min_size(
                                    r.min,
                                    Vec2::new(r.width() * pct, r.height()),
                                );
                                ui.painter().rect_filled(f, Rounding::same(2.5), col);
                            }
                        }
                    });

                    if self.settings.show_technical_details {
                        ui.add_space(5.0);
                        ui.label(
                            RichText::new(format!(
                                "Buffer {:.1} ms  |  BT Drift {:+.0} ppm",
                                self.telemetry.buffer_fill_ms, self.telemetry.drift_ppm
                            ))
                            .size(10.8)
                            .color(TEXT_MUTED),
                        );
                    }
                });
            });
        });

        ui.add_space(8.0);

        // Bottom Row: 3 Studio Sound Cards (Dialogue Boost · Listening Mode · Sync Preset)
        let mut live_dirty = false;
        let mut persist_dirty = false;
        let card_h = 142.0_f32;

        ui.columns(3, |cols| {
            // Card 1: Dialogue Boost (Toggle + Center Focus % + Natural / Clear / Strong)
            studio_card(&mut cols[0], |ui| {
                ui.set_min_height(card_h);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new("Dialogue Boost")
                                .size(13.8)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new("Keeps voices crisp on your center speaker")
                                .size(11.2)
                                .color(TEXT_MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(
                            ui,
                            "quick_eq_sw",
                            &mut self.settings.laptop_eq.enabled,
                            ACCENT_CYAN,
                            "Filter muddy bass away from your laptop speaker and boost clear speech",
                        ) {
                            persist_dirty = true;
                        }
                    });
                });
                ui.add_space(6.0);

                let mut focus_pct = (self.settings.center_focus * 100.0) as f32;
                let (c, s) = studio_slider(
                    ui,
                    "quick_center_focus",
                    "Center Focus",
                    &mut focus_pct,
                    0.0..=100.0,
                    65.0,
                    ACCENT_CYAN,
                    "Higher focus keeps side music on Front L/R speakers and pushes dialogue cleanly to Center.",
                    |v| format!("{:.0}%", v),
                );
                if c {
                    self.settings.center_focus = (focus_pct / 100.0) as f64;
                    live_dirty = true;
                }
                if s {
                    persist_dirty = true;
                }
                ui.add_space(6.0);

                let clarity_level = if self.settings.laptop_eq.presence_gain_db <= 1.25 {
                    0
                } else if self.settings.laptop_eq.presence_gain_db <= 3.25 {
                    1
                } else {
                    2
                };
                ui.add_enabled_ui(self.settings.laptop_eq.enabled, |ui| {
                    segmented_3_icons(
                        ui,
                        [
                            (Some(VectorIcon::Leaf), "Natural"),
                            (Some(VectorIcon::Waveform), "Clear"),
                            (Some(VectorIcon::Bolt), "Strong"),
                        ],
                        clarity_level,
                        ACCENT_CYAN,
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

            // Card 2: Listening Mode (Movies / Music / Late Night)
            studio_card(&mut cols[1], |ui| {
                ui.set_min_height(card_h);
                ui.label(
                    RichText::new("Listening Mode")
                        .size(13.8)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("One-click balanced tuning for what you're playing")
                        .size(11.2)
                        .color(TEXT_MUTED),
                );
                ui.add_space(12.0);

                let quick_mode = if self.settings.external_gain_db <= -3.0 {
                    2 // Late Night
                } else if self.settings.center_bleed_ext >= 0.15 || self.settings.center_focus <= 0.50 {
                    1 // Music
                } else {
                    0 // Movies
                };
                segmented_3_icons(
                    ui,
                    [
                        (Some(VectorIcon::Movie), "Movies"),
                        (Some(VectorIcon::Music), "Music"),
                        (Some(VectorIcon::Moon), "Late Night"),
                    ],
                    quick_mode,
                    ACCENT_CYAN,
                    |idx| {
                        let front_only_active = self.settings.matrix.ext_left.fl == 1.0
                            && self.settings.matrix.lap_left.fc == 0.0
                            && self.settings.matrix.lap_left.fl == 0.0;
                        match idx {
                            0 => {
                                self.settings.center_algorithm = "fast_center".to_string();
                                self.settings.center_focus = 0.65;
                                self.settings.center_gain_db = 1.5;
                                self.settings.external_gain_db = 0.0;
                                self.settings.center_bleed_ext = 0.0;
                                if !front_only_active {
                                    self.settings.matrix.ext_left.fc = 0.0;
                                    self.settings.matrix.ext_right.fc = 0.0;
                                }
                                self.settings.laptop_eq.enabled = true;
                                self.settings.laptop_eq.high_pass_hz = 165.0;
                                self.settings.laptop_eq.presence_gain_db = 2.0;
                                self.show_toast("Applied Movies / Dialogue tuning", false);
                            }
                            1 => {
                                self.settings.center_algorithm = "fast_center".to_string();
                                self.settings.center_focus = 0.42;
                                self.settings.center_gain_db = 0.0;
                                self.settings.external_gain_db = 0.0;
                                self.settings.center_bleed_ext = 0.25;
                                if !front_only_active {
                                    self.settings.matrix.ext_left.fc = 0.25;
                                    self.settings.matrix.ext_right.fc = 0.25;
                                }
                                self.settings.laptop_eq.enabled = true;
                                self.settings.laptop_eq.high_pass_hz = 135.0;
                                self.settings.laptop_eq.presence_gain_db = 0.8;
                                self.show_toast("Applied Music blend tuning", false);
                            }
                            _ => {
                                self.settings.center_algorithm = "fast_center".to_string();
                                self.settings.center_focus = 0.78;
                                self.settings.center_gain_db = 2.5;
                                self.settings.external_gain_db = -4.5;
                                self.settings.center_bleed_ext = 0.0;
                                if !front_only_active {
                                    self.settings.matrix.ext_left.fc = 0.0;
                                    self.settings.matrix.ext_right.fc = 0.0;
                                }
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
                ui.add_space(9.0);
                let mode_note = match quick_mode {
                    0 => "Movies keeps voices anchored to Center while surround stays wide.",
                    1 => "Music widens stereo warmth smoothly across Front and Rear speakers.",
                    _ => "Late Night gently boosts voices while keeping loud peaks calm.",
                };
                ui.add(Label::new(RichText::new(mode_note).size(11.0).color(TEXT_MUTED)).wrap());
            });

            // Card 3: Sync Preset (Ultra-Low / Balanced / Smooth)
            studio_card(&mut cols[2], |ui| {
                ui.set_min_height(card_h);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Sync Preset")
                            .size(13.8)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    if self.settings.test_calibration_locked {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if render_test_locked_pill(ui) {
                                self.request_unlock_all_calibrated();
                            }
                        });
                    }
                });
                ui.label(
                    RichText::new(if any_bt {
                        "Balance lip-sync speed against Bluetooth stability"
                    } else {
                        "Instant low-latency wired synchronization"
                    })
                    .size(11.2)
                    .color(TEXT_MUTED),
                );
                ui.add_space(12.0);

                let cur_lat = match self.settings.latency_mode.as_str() {
                    "low" | "ultra" => 0,
                    "smooth" | "safe" => 2,
                    _ => 1,
                };
                segmented_3_icons(
                    ui,
                    [
                        (None, "Ultra-Low"),
                        (None, "Balanced"),
                        (Some(VectorIcon::Bolt), "Smooth"),
                    ],
                    cur_lat,
                    ACCENT_CYAN,
                    |idx| {
                        persist_dirty |= self.select_latency_mode_guarded(idx);
                    },
                );
                ui.add_space(9.0);
                let sync_note = match cur_lat {
                    0 => "Ultra-Low minimizes buffer delay for tightest video lip-sync.",
                    1 => "Balanced holds tight video sync with zero Bluetooth dropouts.",
                    _ => "Smooth adds stability cushion for challenging Bluetooth connections.",
                };
                ui.add(Label::new(RichText::new(sync_note).size(11.0).color(TEXT_MUTED)).wrap());
            });
        });

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
    }

    fn render_interactive_speaker_stage(&mut self, ui: &mut Ui, cards: &[ListenStageCard]) {
        let mut live_dirty = false;
        let mut persist_dirty = false;

        match cards.len() {
            0 => {
                self.render_starter_cards_panel(ui, false);
            }
            1..=3 => {
                // Single balanced horizontal row with zero dead upper space
                let n = cards.len();
                ui.columns(n, |cols| {
                    for (i, card) in cards.iter().enumerate() {
                        let (l, p) = self.render_dynamic_listen_card(&mut cols[i], card, i, false);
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
                let top_cards: Vec<(usize, &ListenStageCard)> = cards
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| matches!(c.slot, SelectedSpeaker::RearLeft | SelectedSpeaker::Woofer | SelectedSpeaker::RearRight))
                    .collect();
                let front_cards: Vec<(usize, &ListenStageCard)> = cards
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| matches!(c.slot, SelectedSpeaker::ExtLeft | SelectedSpeaker::Center | SelectedSpeaker::ExtRight))
                    .collect();

                if !top_cards.is_empty() {
                    ui.columns(top_cards.len(), |cols| {
                        for (i, (orig_idx, card)) in top_cards.iter().enumerate() {
                            let (l, p) = self.render_dynamic_listen_card(&mut cols[i], card, *orig_idx, true);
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

                if !front_cards.is_empty() {
                    ui.add_space(5.0);
                    ui.columns(front_cards.len(), |cols| {
                        for (i, (orig_idx, card)) in front_cards.iter().enumerate() {
                            let (l, p) = self.render_dynamic_listen_card(&mut cols[i], card, *orig_idx, true);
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

    fn render_dynamic_listen_card(
        &mut self,
        ui: &mut Ui,
        card: &ListenStageCard,
        idx: usize,
        compact: bool,
    ) -> (bool, bool) {
        let selected = self.selected_speaker == card.slot;
        let master_mute = self.master_mute;
        let title = short_device_label(&card.device_name, &card.role_badge);
        let salt = format!("spk_{:?}_{idx}", card.slot);

        let (gain_ref, mute_ref, range_db, default_db): (&mut f64, &mut bool, std::ops::RangeInclusive<f64>, f32) =
            match card.slot {
                SelectedSpeaker::ExtLeft => (
                    &mut self.settings.external_gain_db,
                    &mut self.settings.mute_external,
                    -24.0..=18.0,
                    0.0,
                ),
                SelectedSpeaker::ExtRight => {
                    if card.split_front_right {
                        (
                            &mut self.settings.front_right_gain_db,
                            &mut self.settings.mute_front_right,
                            -24.0..=18.0,
                            0.0,
                        )
                    } else {
                        (
                            &mut self.settings.external_gain_db,
                            &mut self.settings.mute_external,
                            -24.0..=18.0,
                            0.0,
                        )
                    }
                }
                SelectedSpeaker::Center => (
                    &mut self.settings.center_gain_db,
                    &mut self.settings.mute_laptop,
                    -24.0..=18.0,
                    1.0,
                ),
                SelectedSpeaker::RearLeft => (
                    &mut self.settings.rear_gain_db,
                    &mut self.settings.mute_rear,
                    -24.0..=15.0,
                    0.0,
                ),
                SelectedSpeaker::RearRight => (
                    &mut self.settings.rear_right_gain_db,
                    &mut self.settings.mute_rear_right,
                    -24.0..=15.0,
                    0.0,
                ),
                SelectedSpeaker::Woofer => (
                    &mut self.settings.woofer_gain_db,
                    &mut self.settings.mute_woofer,
                    -24.0..=15.0,
                    2.0,
                ),
            };

        let is_muted = master_mute || *mute_ref;
        let (l, p, ck) = connected_speaker_card(
            ui,
            &salt,
            &title,
            &card.role_badge,
            &card.device_name,
            is_muted,
            card.level,
            gain_ref,
            range_db,
            default_db,
            card.accent,
            selected,
            compact,
            mute_ref,
        );
        let updated_gain = *gain_ref;
        if (l || p) && !card.device_id.is_empty() {
            persist_device_gain_in_map(&mut self.settings.device_gains_db, &card.device_id, updated_gain);
        }
        if ck {
            self.selected_speaker = card.slot;
        }
        (l, p)
    }

    fn restore_newly_connected_device_gains(&mut self) {
        if self.telemetry.active_speakers.is_empty() {
            return;
        }
        let mut changed = false;
        let current_ids: Vec<String> = self
            .telemetry
            .active_speakers
            .iter()
            .map(|s| s.device_id.clone())
            .collect();
        let split_fr = has_split_front_telemetry(&self.telemetry);
        for sp in self.telemetry.active_speakers.clone() {
            if sp.device_id.is_empty()
                || self.seen_active_dev_ids.iter().any(|id| id.eq_ignore_ascii_case(&sp.device_id))
            {
                continue;
            }
            if let Some(saved_db) = lookup_saved_device_gain(&self.settings.device_gains_db, &sp.device_id) {
                match sp.role {
                    SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::MonoAll | SpeakerRole::MirrorAll => {
                        if (self.settings.external_gain_db - saved_db).abs() > 0.05 {
                            self.settings.external_gain_db = saved_db;
                            changed = true;
                        }
                    }
                    SpeakerRole::FrontRight => {
                        let target_ref = if split_fr {
                            &mut self.settings.front_right_gain_db
                        } else {
                            &mut self.settings.external_gain_db
                        };
                        if (*target_ref - saved_db).abs() > 0.05 {
                            *target_ref = saved_db;
                            changed = true;
                        }
                    }
                    SpeakerRole::Center => {
                        if (self.settings.center_gain_db - saved_db).abs() > 0.05 {
                            self.settings.center_gain_db = saved_db;
                            changed = true;
                        }
                    }
                    SpeakerRole::SideLeft | SpeakerRole::RearLeft => {
                        if (self.settings.rear_gain_db - saved_db).abs() > 0.05 {
                            self.settings.rear_gain_db = saved_db;
                            changed = true;
                        }
                    }
                    SpeakerRole::SideRight | SpeakerRole::RearRight => {
                        if (self.settings.rear_right_gain_db - saved_db).abs() > 0.05 {
                            self.settings.rear_right_gain_db = saved_db;
                            changed = true;
                        }
                    }
                    SpeakerRole::Subwoofer => {
                        if (self.settings.woofer_gain_db - saved_db).abs() > 0.05 {
                            self.settings.woofer_gain_db = saved_db;
                            changed = true;
                        }
                    }
                }
            }
        }
        self.seen_active_dev_ids = current_ids;
        if changed {
            self.commit_settings(false);
        }
    }

    fn apply_recommended_advanced_defaults(&mut self) {
        apply_recommended_defaults_to_settings(&mut self.settings);
        self.adv_draft_laptop_role = self.settings.laptop_speaker_role;
        self.adv_draft_multi_bt = self.settings.allow_multi_bt;
        self.device_setup.laptop_speaker_role = SpeakerRole::Center;
        self.commit_settings(true);
        self.router.reset_bt_sync();
        self.show_toast(
            "Restored recommended setup: Laptop Speaker locked to Center & multi-Bluetooth enabled",
            false,
        );
    }

    // -------------------------------------------------------------------------
    // DEDICATED ADVANCED SETTINGS PAGE (WITH SAFETY WARNINGS & CHECKPOINT)
    // -------------------------------------------------------------------------
    fn render_advanced_settings_tab(&mut self, ui: &mut Ui) {
        let mut live_dirty = false;
        let mut persist_dirty = false;

        // 1) Always-visible safety warning banner
        Frame::none()
            .fill(Color32::from_rgb(33, 23, 15))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(142, 92, 42)))
            .inner_margin(Margin::symmetric(16.0, 10.0))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let avail_w = ui.available_width();
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new((avail_w - 196.0).max(180.0), 0.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            paint_icon(ui, VectorIcon::Warning, Vec2::new(18.0, 18.0), ACCENT_AMBER);
                            ui.add_space(6.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("Advanced Override Warning")
                                        .size(13.5)
                                        .strong()
                                        .color(ACCENT_AMBER),
                                );
                                ui.add(
                                    Label::new(
                                        RichText::new("Changing Laptop Speaker from Center, limiting multi-Bluetooth, or overriding delays & matrix may cause noticeable latency, echo, out-of-sync audio, or instability.")
                                            .size(11.8)
                                            .color(Color32::from_rgb(245, 224, 194)),
                                    )
                                    .wrap(),
                                );
                            });
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Restore Recommended",
                            false,
                            ACCENT_CYAN,
                            "Lock Laptop Speaker back to Center (Dialogue), enforce single Bluetooth, and clear manual delays",
                        ) {
                            self.apply_recommended_advanced_defaults();
                        }
                    });
                });
            });
        ui.add_space(10.0);

        let cur_lap_role = if self.settings.laptop_role_unlocked {
            self.settings.laptop_speaker_role
        } else {
            SpeakerRole::Center
        };
        let draft_differs = self.adv_draft_laptop_role != cur_lap_role
            || self.adv_draft_multi_bt != self.settings.allow_multi_bt;

        // 2) Confirmation checkpoint when pending risky overrides change locked/safe behavior
        if draft_differs {
            Frame::none()
                .fill(Color32::from_rgb(38, 22, 16))
                .stroke(Stroke::new(1.5_f32, ACCENT_AMBER))
                .inner_margin(Margin::symmetric(14.0, 10.0))
                .rounding(Rounding::same(10.0))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        paint_icon(ui, VectorIcon::Warning, Vec2::new(16.0, 16.0), ACCENT_AMBER);
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("Confirm Advanced Override?")
                                    .size(13.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            let msg = "Applying these overrides bypasses recommended defaults and may introduce echo, higher Bluetooth delay, or sync drift on some radios.";
                            ui.add(Label::new(RichText::new(msg).size(11.5).color(TEXT_MUTED)).wrap());
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if action_button(
                                ui,
                                None,
                                "Cancel",
                                false,
                                TEXT_MUTED,
                                "Discard pending override edits",
                            ) {
                                self.adv_draft_laptop_role = cur_lap_role;
                                self.adv_draft_multi_bt = self.settings.allow_multi_bt;
                            }
                            if action_button(
                                ui,
                                None,
                                "Restore Recommended",
                                false,
                                ACCENT_CYAN,
                                "Reset to Center-locked Laptop Speaker and single Bluetooth",
                            ) {
                                self.apply_recommended_advanced_defaults();
                            }
                            if primary_button(ui, None, "Apply Anyway", ACCENT_AMBER) {
                                self.settings.laptop_speaker_role = self.adv_draft_laptop_role;
                                self.settings.laptop_role_unlocked =
                                    self.adv_draft_laptop_role != SpeakerRole::Center;
                                self.settings.allow_multi_bt = self.adv_draft_multi_bt;
                                if !self.settings.allow_multi_bt {
                                    let mut kept_bt = false;
                                    self.settings.configured_speakers.retain(|p| {
                                        if !p.is_bluetooth {
                                            true
                                        } else if !kept_bt {
                                            kept_bt = true;
                                            true
                                        } else {
                                            false
                                        }
                                    });
                                }
                                self.device_setup.laptop_speaker_role = self.settings.laptop_speaker_role;
                                self.commit_settings(true);
                                self.show_toast("Applied Advanced override settings", false);
                            }
                        });
                    });
                });
            ui.add_space(10.0);
        }

        ui.columns(2, |cols| {
            // Left: Locked Overrides & Bluetooth Controls + Delays
            studio_card(&mut cols[0], |ui| {
                ui.label(
                    RichText::new("Protected Speaker & Bluetooth Overrides")
                        .size(15.0)
                        .strong()
                        .color(ACCENT_AMBER),
                );
                ui.label(
                    RichText::new("Override standard Configure Device locks when custom setups require it")
                        .size(11.8)
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Laptop Speaker Role").size(12.2).color(TEXT_MUTED));
                    ui.add_space(8.0);
                    dark_combo_scope(ui, |ui| {
                        let role_txt = if self.adv_draft_laptop_role == SpeakerRole::Center {
                            "Center (Dialogue) [Recommended]"
                        } else {
                            self.adv_draft_laptop_role.label()
                        };
                        ComboBox::from_id_salt("adv_lap_role_combo")
                            .width(220.0)
                            .selected_text(RichText::new(role_txt).color(ACCENT_AMBER))
                            .show_ui(ui, |ui| {
                                for r in SpeakerRole::LAPTOP_OPTIONS {
                                    let lbl = if r == SpeakerRole::Center {
                                        "Center (Dialogue) [Recommended]"
                                    } else {
                                        r.label()
                                    };
                                    if dark_select_item(ui, self.adv_draft_laptop_role == r, lbl) {
                                        self.adv_draft_laptop_role = r;
                                    }
                                }
                            });
                    });
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    toggle_switch(
                        ui,
                        "adv_sw_multi_bt",
                        &mut self.adv_draft_multi_bt,
                        ACCENT_AMBER,
                        "Enable simultaneous multi-Bluetooth playback alongside Wired & Laptop Speaker (hardware support depends on your Windows Bluetooth radio or Dual/LE Audio)",
                    );
                    ui.label(
                        RichText::new("Allow Simultaneous Multi-Bluetooth Speakers")
                            .size(12.2)
                            .color(TEXT_PRIMARY),
                    );
                });

                ui.add_space(12.0);
                persist_dirty |= self.render_virtual_master_bridge_box(ui, "adv_vm");

                ui.add_space(14.0);
                ui.label(
                    RichText::new("Manual Per-Channel Delay Trim")
                        .size(13.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                persist_dirty |= self.render_per_channel_timing_rows(ui);
            });

            // Right: Software vs Physical Hardware Latency Breakdown & ASRC Drift Controls
            studio_card(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Latency Breakdown & Clock Drift")
                            .size(15.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if action_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Reset Drift / Flush",
                            false,
                            ACCENT_CYAN,
                            "Drop queued Bluetooth buffers back to minimum setpoint and reset ASRC drift integrators",
                        ) {
                            self.router.reset_bt_sync();
                            self.show_toast("Flushed Bluetooth queues and reset drift tracking", false);
                        }
                    });
                });
                ui.add_space(8.0);

                Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::symmetric(12.0, 9.0))
                    .rounding(Rounding::same(8.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let sw_txt = if self.telemetry.bt_bypass_active {
                            "0.0 ms (Bypassed — Wired Instant)".to_string()
                        } else {
                            format!("{:.1} ms (Ring/WASAPI Queue)", self.telemetry.bt_software_delay_ms)
                        };
                        let hw_txt = if self.telemetry.bt_bypass_active {
                            "0.0 ms (Wired Only)".to_string()
                        } else if self.telemetry.bt_hardware_floor_ms > 0.0 {
                            format!("{:.1} ms (Physical/Calibrated Air)", self.telemetry.bt_hardware_floor_ms)
                        } else {
                            "Uncalibrated (Run Auto-Sync to measure wireless air delay)".to_string()
                        };
                        ui.label(RichText::new(format!("Avoidable Software Delay: {sw_txt}")).size(11.8).color(ACCENT_CYAN));
                        ui.add_space(3.0);
                        ui.label(RichText::new(format!("Physical BT Hardware Floor: {hw_txt}")).size(11.8).color(TEXT_MUTED));
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(format!("Live ASRC Clock Drift: {:+.1} ppm", self.telemetry.drift_ppm))
                                .size(11.5)
                                .family(FontFamily::Monospace)
                                .color(ACCENT_AMBER),
                        );
                    });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Bluetooth Buffer / Sync Stability").size(12.0).color(TEXT_MUTED));
                    if self.settings.test_calibration_locked {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if render_test_locked_pill(ui) {
                                self.request_unlock_all_calibrated();
                            }
                        });
                    }
                });
                ui.add_space(4.0);
                let cur_lat = match self.settings.latency_mode.as_str() {
                    "low" | "ultra" => 0,
                    "smooth" | "safe" => 2,
                    _ => 1,
                };
                segmented_3(
                    ui,
                    ["Ultra-Low (~10ms)", "Balanced (~16ms)", "Smooth (~29ms)"],
                    cur_lat,
                    ACCENT_CYAN,
                    |idx| {
                        persist_dirty |= self.select_latency_mode_guarded(idx);
                    },
                );

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if toggle_switch(
                        ui,
                        "adv_sw_limiter",
                        &mut self.settings.soft_limiter,
                        ACCENT_CYAN,
                        "Protects speakers from clipping when boosting volume",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Transparent Peak Limiter");
                    ui.add_space(14.0);
                    if toggle_switch(
                        ui,
                        "adv_sw_tech_det",
                        &mut self.settings.show_technical_details,
                        ACCENT_AMBER,
                        "Show raw drift ppm, sample rates, and 7x8 routing matrix editor",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Raw Technical Details");
                });

                ui.add_space(8.0);
                let mut mg = (self.settings.master_volume * 100.0) as f32;
                let (mc, ms) = studio_slider(
                    ui,
                    "adv_master_vol",
                    "Master Volume",
                    &mut mg,
                    0.0..=100.0,
                    100.0,
                    ACCENT_CYAN,
                    "Synchronized master volume across all connected speakers",
                    |v| format!("{:.0}%", v),
                );
                if mc {
                    self.settings.master_volume = (mg / 100.0) as f64;
                    live_dirty = true;
                }
                if ms {
                    persist_dirty = true;
                }
            });
        });

        ui.add_space(12.0);
        self.render_volume_overlay_controls(ui, true);

        ui.add_space(12.0);
        self.render_matrix_card(ui);

        if persist_dirty {
            self.commit_settings(true);
        } else if live_dirty {
            self.commit_settings(false);
        }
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
                        let mob_cnt = self.devices.iter().filter(|d| d.is_mobile).count();
                        let mob_lbl = if mob_cnt > 0 {
                            format!("Mobile ({mob_cnt})")
                        } else {
                            "Mobile Phone".to_string()
                        };
                        if action_button(
                            ui,
                            Some(VectorIcon::Speakers),
                            &mob_lbl,
                            mob_cnt > 0,
                            if mob_cnt > 0 { STATUS_SUCCESS } else { ACCENT_CYAN },
                            "Connect a phone / tablet over Wi-Fi or USB as a wireless CenterStage speaker",
                        ) {
                            self.open_mobile_connect_modal();
                        }
                        if action_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Refresh",
                            false,
                            ACCENT_CYAN,
                            "Rescan Windows audio endpoints",
                        ) {
                            self.router.refresh_devices_async();
                            self.show_toast("Refreshing Windows audio devices…", false);
                        }
                        if action_button(
                            ui,
                            Some(VectorIcon::Swap),
                            "Swap Front <-> Center",
                            false,
                            ACCENT_CYAN,
                            "Swap Front Left/Right and Center speaker roles",
                        ) {
                            self.pending_action = Some(PendingReviewAction::SwapFrontCenter);
                        }
                    });
                });
                ui.label(
                    RichText::new("Assign speaker roles for each active device below (saved automatically)")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                if !self.settings.configured_speakers.is_empty() {
                    ui.add_space(8.0);
                    let mut role_edit_idx: Option<(usize, SpeakerRole)> = None;
                    for (idx, pick) in self.settings.configured_speakers.iter().enumerate() {
                        Frame::none()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                            .inner_margin(Margin::symmetric(10.0, 6.0))
                            .rounding(Rounding::same(8.0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 1.0;
                                        ui.label(
                                            RichText::new(&pick.device_name)
                                                .size(12.2)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        );
                                        let kind_txt = if pick.is_bluetooth { "Bluetooth" } else { "Wired / Audio" };
                                        ui.label(
                                            RichText::new(kind_txt)
                                                .size(10.6)
                                                .color(TEXT_MUTED),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let mut cur_r = pick.role;
                                        dark_combo_scope(ui, |ui| {
                                            ComboBox::from_id_salt(("sync_tab_role", idx, &pick.device_name))
                                                .width(152.0)
                                                .selected_text(
                                                    RichText::new(cur_r.label())
                                                        .size(11.6)
                                                        .color(if cur_r == SpeakerRole::Center { ACCENT_AMBER } else { ACCENT_CYAN }),
                                                )
                                                .show_ui(ui, |ui| {
                                                    for r in SpeakerRole::ALL {
                                                        if dark_select_item(ui, cur_r == r, r.label()) {
                                                            cur_r = r;
                                                        }
                                                    }
                                                });
                                        });
                                        if cur_r != pick.role {
                                            role_edit_idx = Some((idx, cur_r));
                                        }
                                    });
                                });
                            });
                        ui.add_space(4.0);
                    }
                    if let Some((idx, new_role)) = role_edit_idx {
                        self.settings.configured_speakers[idx].role = new_role;
                        let pick_id = |r: SpeakerRole| -> String {
                            self.settings
                                .configured_speakers
                                .iter()
                                .find(|p| p.role == r && !p.device_id.is_empty())
                                .map(|p| p.device_id.clone())
                                .unwrap_or_default()
                        };
                        self.settings.external_device_id = self
                            .settings
                            .configured_speakers
                            .iter()
                            .find(|p| {
                                !p.device_id.is_empty()
                                    && matches!(
                                        p.role,
                                        SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight | SpeakerRole::MirrorAll
                                    )
                            })
                            .map(|p| p.device_id.clone())
                            .unwrap_or_default();
                        let c_id = pick_id(SpeakerRole::Center);
                        if !c_id.is_empty() {
                            self.settings.center_device_id = c_id;
                        }
                        self.settings.rear_device_id = pick_id(SpeakerRole::RearLeft);
                        self.settings.rear_right_device_id = pick_id(SpeakerRole::RearRight);
                        self.settings.woofer_device_id = pick_id(SpeakerRole::Subwoofer);
                        if matches!(new_role, SpeakerRole::RearLeft | SpeakerRole::RearRight) {
                            self.settings.enable_rear = true;
                        }
                        if new_role == SpeakerRole::Subwoofer {
                            self.settings.enable_woofer = true;
                        }
                        persist_dirty = true;
                    }
                }
                ui.add_space(10.0);

                persist_dirty |= device_combo(
                    ui,
                    "dev_ext",
                    "Front External (L/R)",
                    &mut self.settings.external_device_id,
                    &self.devices,
                    "render",
                    "Auto (Primary Wired / External Output)",
                );
                persist_dirty |= device_combo(
                    ui,
                    "dev_lap",
                    "Center Speaker (Dialogue)",
                    &mut self.settings.center_device_id,
                    &self.devices,
                    "render",
                    "Auto (Built-in / Secondary Output)",
                );
                let cap_auto_lbl = if self.settings.virtual_master_output {
                    if let Some(cable) = detect_virtual_bridge_cable(&self.devices) {
                        format!("Auto (Virtual Master: {})", cable.driver_label)
                    } else {
                        "Auto (Loopback from Front L/R)".to_string()
                    }
                } else {
                    "Auto (Loopback from Front L/R)".to_string()
                };
                persist_dirty |= device_combo(
                    ui,
                    "dev_cap",
                    "Live Audio Capture",
                    &mut self.settings.capture_device_id,
                    &self.devices,
                    "capture",
                    &cap_auto_lbl,
                );
                persist_dirty |= self.render_virtual_master_bridge_box(ui, "sync_vm");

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
                    "Configure Rear Left/Right or Subwoofer device assignments",
                ) {
                    self.show_disconnected_saved = !self.show_disconnected_saved;
                }

                if self.show_disconnected_saved {
                    ui.add_space(8.0);
                    persist_dirty |= device_combo(
                        ui,
                        "dev_rear_l",
                        "Rear Left (Surround)",
                        &mut self.settings.rear_device_id,
                        &self.devices,
                        "render",
                        "Auto (Detected Bluetooth)",
                    );
                    persist_dirty |= device_combo(
                        ui,
                        "dev_rear_r",
                        "Rear Right (Surround)",
                        &mut self.settings.rear_right_device_id,
                        &self.devices,
                        "render",
                        "Auto (Detected Rear Right)",
                    );
                    persist_dirty |= device_combo(
                        ui,
                        "dev_woofer",
                        "Subwoofer (LFE)",
                        &mut self.settings.woofer_device_id,
                        &self.devices,
                        "render",
                        "Auto (Detected Subwoofer)",
                    );
                }
            });

            // Column 2: Sync Timing + Surround & Sub
            cols[1].vertical(|ui| {
                studio_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Delay & Sync Timing")
                                    .size(15.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            if self.settings.test_calibration_locked {
                                ui.add_space(4.0);
                                if render_test_locked_pill(ui) {
                                    self.request_unlock_all_calibrated();
                                }
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(
                                ui,
                                Some(VectorIcon::Test),
                                if self.telemetry.auto_sync.running {
                                    "Calibrating…"
                                } else {
                                    "Auto-Sync Speakers"
                                },
                                ACCENT_CYAN,
                            ) && !self.telemetry.auto_sync.running
                            {
                                self.show_sync_steps = true;
                                self.router.start_auto_sync();
                                self.telemetry.auto_sync = self.router.get_auto_sync_status();
                            }
                        });
                    });
                    if self.settings.show_technical_details {
                        ui.label(
                            RichText::new(format!(
                                "Buffer {:.1} ms  |  BT Drift {:+.0} ppm  |  Floor {:.1} ms",
                                self.telemetry.buffer_fill_ms,
                                self.telemetry.drift_ppm,
                                self.telemetry.min_floor_delay_ms
                            ))
                            .size(11.0)
                            .color(TEXT_MUTED),
                        );
                    }
                    ui.add_space(8.0);
                    let timing_dirty = self.render_per_channel_timing_rows(ui);
                    persist_dirty |= timing_dirty;

                    ui.add_space(10.0);
                    ui.label(RichText::new("Smart Sync Profile").size(12.0).color(TEXT_MUTED));
                    ui.add_space(4.0);
                    let cur_lat = match self.settings.latency_mode.as_str() {
                        "low" | "ultra" => 0,
                        "smooth" | "safe" => 2,
                        _ => 1,
                    };
                    segmented_3(
                        ui,
                        ["Ultra-Low", "Balanced", "Smooth"],
                        cur_lat,
                        ACCENT_CYAN,
                        |idx| {
                            persist_dirty |= self.select_latency_mode_guarded(idx);
                        },
                    );
                });

                ui.add_space(16.0);

                // Rear Surround & Subwoofer Card (collapses/dims cleanly when disabled or standby)
                studio_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Rear Surround & Subwoofer")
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
                            "Enable rear Left/Right surround channels",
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
                            "Enable dedicated low-frequency subwoofer output",
                        ) {
                            persist_dirty = true;
                        }
                        ui.label(RichText::new("Enable Subwoofer").color(TEXT_PRIMARY));
                    });

                    if self.settings.enable_rear {
                        ui.add_space(10.0);
                        let rear_ready = !self.telemetry.active_rear_id.is_empty()
                            || !self.telemetry.active_rear_right_id.is_empty();
                        if !rear_ready {
                            ui.label(
                                RichText::new("Rear surround speakers are on standby - missing surround sound is cleanly folded into Front L/R.")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            let mut rl = self.settings.rear_gain_db as f32;
                            let (c1, s1) = studio_slider(
                                ui,
                                "sl_rear_l",
                                "Rear Left Gain",
                                &mut rl,
                                -24.0..=15.0,
                                0.0,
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
                                "Rear Right Gain",
                                &mut rr,
                                -24.0..=15.0,
                                0.0,
                                ACCENT_CYAN,
                                "Output boost or trim for right rear surround speaker",
                                format_db,
                            );
                            if c2 { self.settings.rear_right_gain_db = rr as f64; live_dirty = true; }
                            if s2 { persist_dirty = true; }

                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if toggle_switch(
                                    ui,
                                    "sw_rear_mono_blend",
                                    &mut self.settings.rear_mono_blend_single,
                                    ACCENT_CYAN,
                                    "Automatically combines Rear Left + Rear Right surround channels when only 1 rear speaker is active so no surround cue is dropped.",
                                ) {
                                    live_dirty = true;
                                    persist_dirty = true;
                                }
                                ui.label(
                                    RichText::new("Blend Rear L+R when one rear speaker is connected")
                                        .size(12.0)
                                        .color(TEXT_PRIMARY),
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if toggle_switch(
                                    ui,
                                    "sw_live_stereo_surr",
                                    &mut self.settings.live_stereo_surround,
                                    ACCENT_CYAN,
                                    "Extract Rear Left/Right ambience cleanly from 2-channel stereo playback (YouTube, browser, music) while keeping 5.1/7.1 sources isolated.",
                                ) {
                                    live_dirty = true;
                                    persist_dirty = true;
                                }
                                ui.label(
                                    RichText::new("Route stereo surround (YouTube / Browser) to Rear speakers")
                                        .size(12.0)
                                        .color(TEXT_PRIMARY),
                                );
                            });
                        }
                    }

                    if !self.settings.enable_woofer {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("Subwoofer channel turned off — deep bass stays in your Front speakers.")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                    } else {
                        ui.add_space(10.0);
                        if self.telemetry.active_woofer_id.is_empty() {
                            ui.label(
                                RichText::new(subwoofer_status_message(&self.settings, &self.telemetry))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            let mut wg = self.settings.woofer_gain_db as f32;
                            let (c1, s1) = studio_slider(
                                ui,
                                "sl_woof_g",
                                "Subwoofer Gain",
                                &mut wg,
                                -24.0..=15.0,
                                2.0,
                                ACCENT_CYAN,
                                "Bass loudness level sent to subwoofer",
                                format_db,
                            );
                            if c1 { self.settings.woofer_gain_db = wg as f64; live_dirty = true; }
                            if s1 { persist_dirty = true; }

                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let prev_sub = self.settings.strict_sub_only;
                                let mut sub_tmp = prev_sub;
                                if toggle_switch(
                                    ui,
                                    "sw_strict_sub",
                                    &mut sub_tmp,
                                    ACCENT_AMBER,
                                    "Play pure low-frequency acoustic resonance ('bom bom' bass only) with steep 48 dB/oct filtering — blocks song, vocals, and mids",
                                ) {
                                    if self.try_or_confirm_calibrated(
                                        "Subwoofer Boom-Only Mode",
                                        format!(
                                            "{} pure low-frequency boom-only isolation?",
                                            if sub_tmp { "Enable" } else { "Disable" }
                                        ),
                                        CalibratedOverrideAction::SetStrictSubOnly(sub_tmp),
                                    ) {
                                        persist_dirty = true;
                                    }
                                }
                                ui.label(
                                    RichText::new("Pure Sub / Boom Only (LFE Bass)")
                                        .size(11.8)
                                        .color(TEXT_PRIMARY),
                                );
                            });

                            ui.add_space(6.0);
                            let prev_xo = self.settings.woofer_crossover_hz;
                            let xo_max = if self.settings.strict_sub_only { 105.0 } else { 220.0 };
                            let mut xo = (prev_xo as f32).min(xo_max);
                            let (c2, s2) = studio_slider(
                                ui,
                                "sl_woof_xo",
                                "Subwoofer Crossover Frequency",
                                &mut xo,
                                40.0..=xo_max,
                                88.0,
                                ACCENT_AMBER,
                                "Frequencies below this cutoff go to subwoofer (lower = pure boom-only resonance, zero song/voice)",
                                |v| format!("{:.0} Hz", v),
                            );
                            if (c2 || s2) && (xo as f64 - prev_xo).abs() > 0.4 {
                                let next_xo = xo as f64;
                                if self.settings.test_calibration_locked {
                                    self.pending_action = Some(PendingReviewAction::OverrideCalibratedSetting {
                                        setting_label: "Subwoofer Crossover Frequency".to_string(),
                                        change_desc: format!("Change subwoofer cutoff from {:.0} Hz to {:.0} Hz?", prev_xo, next_xo),
                                        action: CalibratedOverrideAction::SetWooferCrossoverHz(next_xo),
                                    });
                                } else {
                                    self.settings.woofer_crossover_hz = next_xo;
                                    if c2 { live_dirty = true; }
                                    if s2 { persist_dirty = true; }
                                }
                            }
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
                    let tech = self.settings.show_technical_details;
                    let alg_lbl = match self.settings.center_algorithm.as_str() {
                        "fast_center" => "Zero-Latency Dialogue Focus (Recommended)",
                        "mid_side" | "classic_mid" => "Mid-Side Balance",
                        "gate_center" => "Adaptive Speech Gate",
                        "mirror" => "Full Stereo Mirror",
                        _ => if tech { "Smart STFT Spectral (10.7 ms)" } else { "Smart Spectral Focus" },
                    };
                    let combo_resp = dark_combo_scope(ui, |ui| {
                        ComboBox::from_id_salt("alg_combo_adv")
                            .selected_text(alg_lbl)
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                for (k, lbl) in [
                                    ("fast_center", "Zero-Latency Dialogue Focus (Recommended)"),
                                    (
                                        "stft_center",
                                        if tech { "Smart STFT Spectral (10.7 ms)" } else { "Smart Spectral Focus" },
                                    ),
                                    ("classic_mid", "Mid-Side Balance"),
                                    ("gate_center", "Adaptive Speech Gate"),
                                    ("mirror", "Full Stereo Mirror"),
                                ] {
                                    if dark_select_item(ui, self.settings.center_algorithm == k, lbl) {
                                        self.settings.center_algorithm = k.to_string();
                                        persist_dirty = true;
                                    }
                                }
                            })
                            .response
                    });
                    dark_tooltip(
                        combo_resp,
                        "Isolates centered speech cleanly onto your center speaker while keeping music wide",
                    );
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
                    "Higher percentages keep background music off your center speaker so voices stay clear",
                    |v| format!("{:.0}%", v),
                );
                if c1 { self.settings.center_focus = (focus_pct / 100.0) as f64; live_dirty = true; }
                if s1 { persist_dirty = true; }

                ui.add_space(8.0);
                let mut cg = self.settings.center_gain_db as f32;
                let (c2, s2) = studio_slider(
                    ui,
                    "adv_cgain",
                    "Center Speaker Gain",
                    &mut cg,
                    -24.0..=12.0,
                    1.0,
                    ACCENT_AMBER,
                    "Loudness adjustment for center dialogue speaker",
                    format_db,
                );
                if c2 { self.settings.center_gain_db = cg as f64; live_dirty = true; }
                if s2 { persist_dirty = true; }

                ui.add_space(8.0);
                let mut eg = self.settings.external_gain_db as f32;
                let (c3, s3) = studio_slider(
                    ui,
                    "adv_egain",
                    "Front External Gain",
                    &mut eg,
                    -24.0..=12.0,
                    0.0,
                    ACCENT_CYAN,
                    "Loudness trim for front left/right speakers",
                    format_db,
                );
                if c3 { self.settings.external_gain_db = eg as f64; live_dirty = true; }
                if s3 { persist_dirty = true; }

                ui.add_space(8.0);
                let prev_bleed = self.settings.center_bleed_ext;
                let mut bleed = (prev_bleed * 100.0) as f32;
                let (c4, s4) = studio_slider(
                    ui,
                    "adv_bleed",
                    "Center -> Front Bleed",
                    &mut bleed,
                    0.0..=100.0,
                    0.0,
                    ACCENT_CYAN,
                    "Center -> Front Bleed: blends a portion of center dialogue into front left/right for wider sound",
                    |v| format!("{:.0}%", v),
                );
                let next_bleed = (bleed / 100.0) as f64;
                if (c4 || s4) && (next_bleed - prev_bleed).abs() > 0.005 {
                    if self.settings.test_calibration_locked {
                        self.pending_action = Some(PendingReviewAction::OverrideCalibratedSetting {
                            setting_label: "Center -> Front Bleed".to_string(),
                            change_desc: format!(
                                "Change center-to-front dialogue bleed from {:.0}% to {:.0}%?",
                                prev_bleed * 100.0,
                                next_bleed * 100.0
                            ),
                            action: CalibratedOverrideAction::SetCenterBleed(next_bleed),
                        });
                    } else {
                        self.settings.center_bleed_ext = next_bleed;
                        self.settings.matrix.ext_left.fc = next_bleed;
                        self.settings.matrix.ext_right.fc = next_bleed;
                        if c4 { live_dirty = true; }
                        if s4 { persist_dirty = true; }
                    }
                }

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
                        "Flip Front Left and Right speaker channels digitally",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Swap Front L <-> R");
                    ui.add_space(16.0);
                    if toggle_switch(
                        ui,
                        "sw_swap_lap",
                        &mut self.settings.swap_laptop_lr,
                        ACCENT_AMBER,
                        "Flip Center speaker Left and Right channels digitally",
                    ) {
                        persist_dirty = true;
                    }
                    ui.label("Swap Center L <-> R");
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
                            "Enable tonal shaping on center speakers",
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
                        .fill(Color32::from_rgb(44, 30, 16))
                        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
                        .inner_margin(Margin::symmetric(8.0, 2.0))
                        .rounding(Rounding::same(99.0))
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
                });
            });

            ui.label(
                RichText::new(if ms.loaded {
                    if self.settings.show_technical_details {
                        format!(
                            "{}  |  {}  |  {} Hz  |  {}",
                            ms.file_name, ms.channel_layout, ms.sample_rate, ms.decoder_name
                        )
                    } else {
                        format!("{}  ·  {}", ms.file_name, ms.channel_layout)
                    }
                } else {
                    "Play .mkv, .mp4, .mov, .avi, .ac3, .eac3, .dts, .flac, .wav, .mp3 across your real speakers".to_string()
                })
                .size(12.0)
                .color(TEXT_MUTED),
            );
            let helper_missing = ffmpeg_path().is_empty()
                || ms.error.to_ascii_lowercase().contains("ffmpeg");
            if helper_missing && (!ms.loaded || !ms.error.is_empty()) {
                ui.add_space(10.0);
                self.render_media_helper_checkpoint(ui, &ms.file_path);
            } else if !ms.error.is_empty() {
                ui.add_space(8.0);
                Frame::none()
                    .fill(Color32::from_rgb(38, 22, 20))
                    .stroke(Stroke::new(1.0_f32, STATUS_RED.linear_multiply(0.75)))
                    .inner_margin(Margin::symmetric(12.0, 8.0))
                    .rounding(Rounding::same(9.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&ms.error).size(12.0).color(TEXT_PRIMARY));
                    });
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
                        dark_combo_scope(ui, |ui| {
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
                                        if dark_select_item(ui, tr.index == cur_idx, &lbl) {
                                            self.router.select_audio_track(tr.index);
                                        }
                                    }
                                });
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
                    dark_combo_scope(ui, |ui| {
                        ComboBox::from_id_salt("media_sub_tr")
                            .selected_text(sub_lbl)
                            .show_ui(ui, |ui| {
                                if dark_select_item(ui, cur_sub == -2, "Off") {
                                    self.router.select_subtitle_track(-2);
                                }
                                if !ms.external_subtitle_name.is_empty()
                                    && dark_select_item(
                                        ui,
                                        cur_sub == -1,
                                        &format!("External: {}", ms.external_subtitle_name),
                                    )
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
                                    if dark_select_item(ui, st.index == cur_sub, &lbl) {
                                        self.router.select_subtitle_track(st.index);
                                    }
                                }
                            });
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
                    RichText::new("Choose how movie and surround audio maps across your connected speakers")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                if self.settings.test_calibration_locked || self.settings.show_technical_details {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.settings.show_technical_details {
                            if toggle_switch(
                                ui,
                                "sw_edit_matrix",
                                &mut self.show_matrix_editor,
                                ACCENT_CYAN,
                                "Expand raw 7x8 channel routing grid",
                            ) {}
                            ui.label(RichText::new("Edit Matrix").size(12.5).color(TEXT_PRIMARY));
                            ui.add_space(10.0);
                        }
                        if self.settings.test_calibration_locked {
                            if render_test_locked_pill(ui) {
                                self.request_unlock_all_calibrated();
                            }
                        }
                    });
                }
            });
            ui.add_space(10.0);

            // 4 Clear Routing Preset Cards with Mini 5.1 Speaker Layout Diagrams
            let m = &self.settings.matrix;
            let rear_clean = m.rear_left.fl == 0.0
                && m.rear_left.fr == 0.0
                && m.rear_left.fc == 0.0
                && m.rear_left.lfe == 0.0
                && m.rear_left.side == 0.0
                && m.rear_right.fl == 0.0
                && m.rear_right.fr == 0.0
                && m.rear_right.fc == 0.0
                && m.rear_right.lfe == 0.0
                && m.rear_right.side == 0.0;
            let is_strict = rear_clean
                && m.ext_left.fc == 0.0
                && m.ext_left.fl == 1.0
                && m.ext_left.sl == 0.0
                && m.ext_right.fr == 1.0
                && m.ext_right.fc == 0.0
                && m.lap_left.fl == 0.0
                && m.lap_left.fc == 1.0
                && m.lap_right.fr == 0.0
                && m.lap_right.fc == 1.0;
            let is_mirror = m.ext_left.fl == 1.0 && m.lap_left.fl == 1.0;
            let is_hp_only = m.ext_left.fl == 1.0 && m.lap_left.fc == 0.0 && m.lap_left.fl == 0.0;
            let is_swapped = m.ext_left.fr == 1.0 && m.ext_right.fl == 1.0;

            let mut clicked_preset: Option<RoutingPresetChoice> = None;
            ui.columns(4, |cols| {
                if routing_preset_card(
                    &mut cols[0],
                    "Strict 5.1 Split",
                    "Dialogue isolated on Center, effects on Front & Rear",
                    is_strict,
                    ACCENT_AMBER,
                    RoutingPresetChoice::Strict51,
                ) {
                    clicked_preset = Some(RoutingPresetChoice::Strict51);
                }

                if routing_preset_card(
                    &mut cols[1],
                    "Mirror All",
                    "Plays full mix across both Front L/R and Center speakers",
                    is_mirror,
                    ACCENT_CYAN,
                    RoutingPresetChoice::MirrorAll,
                ) {
                    clicked_preset = Some(RoutingPresetChoice::MirrorAll);
                }

                if routing_preset_card(
                    &mut cols[2],
                    "Front L/R Only",
                    "Downmixes center dialogue to Front L/R, mutes Center",
                    is_hp_only,
                    ACCENT_CYAN,
                    RoutingPresetChoice::FrontOnly,
                ) {
                    clicked_preset = Some(RoutingPresetChoice::FrontOnly);
                }

                if routing_preset_card(
                    &mut cols[3],
                    "Swap L <-> R",
                    "Flips Left and Right channels on Front L/R speakers",
                    is_swapped,
                    ACCENT_CYAN,
                    RoutingPresetChoice::SwapLR,
                ) {
                    clicked_preset = Some(RoutingPresetChoice::SwapLR);
                }
            });
            if let Some(choice) = clicked_preset {
                if self.settings.test_calibration_locked {
                    self.pending_action = Some(PendingReviewAction::OverrideCalibratedSetting {
                        setting_label: "5.1 / 7.1 Channel Routing".to_string(),
                        change_desc: format!("Switch channel routing to \"{}\"?", choice.label()),
                        action: CalibratedOverrideAction::SetRoutingPreset(choice),
                    });
                } else {
                    self.pending_action = Some(PendingReviewAction::ApplyRoutingPreset(choice));
                }
            }

            // Collapsible Raw Routing Percentage Grid (active cells highlighted, 0% dimmed)
            if self.settings.show_technical_details && self.show_matrix_editor {
                ui.add_space(12.0);
                let mut pending_matrix_cell: Option<(usize, usize, f64, &str)> = None;
                let mat_locked = self.settings.test_calibration_locked;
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

                        let mut edit_row = |ui: &mut Ui, row_idx: usize, label: &str, col: Color32, mix: &mut ChannelMix| {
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
                            for (col_idx, v) in vals.into_iter().enumerate() {
                                let prev_pct = (*v * 100.0) as f32;
                                let mut pct = prev_pct;
                                let is_active = pct > 0.5;
                                let cell_bg = if is_active {
                                    Color32::from_rgb(48, 37, 25)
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
                                    if dv.changed() && (pct - prev_pct).abs() > 0.1 {
                                        if mat_locked {
                                            pending_matrix_cell = Some((
                                                row_idx,
                                                col_idx,
                                                (pct / 100.0) as f64,
                                                MATRIX_COLS[col_idx],
                                            ));
                                        } else {
                                            *v = (pct / 100.0) as f64;
                                            live_dirty = true;
                                        }
                                    }
                                    if dv.drag_stopped() && !mat_locked {
                                        persist_dirty = true;
                                    }
                                });
                            }
                            ui.end_row();
                        };

                        let ext_tag = if self.telemetry.active_external_id.is_empty() {
                            "Front External (Unassigned)".to_string()
                        } else {
                            short_device_label(&self.telemetry.external_device_name, "Front External")
                        };
                        let ctr_tag = if self.telemetry.active_center_id.is_empty() {
                            "Center (Unassigned)".to_string()
                        } else {
                            short_device_label(&self.telemetry.center_device_name, "Center")
                        };
                        let rl_tag = if self.telemetry.active_rear_id.is_empty() {
                            "Rear L (Unassigned)".to_string()
                        } else {
                            short_device_label(&self.telemetry.rear_device_name, "Rear L")
                        };
                        let rr_tag = if self.telemetry.active_rear_right_id.is_empty() {
                            "Rear R (Unassigned)".to_string()
                        } else {
                            short_device_label(&self.telemetry.rear_right_device_name, "Rear R")
                        };
                        let wf_tag = if self.telemetry.active_woofer_id.is_empty() {
                            "Subwoofer (Unassigned)".to_string()
                        } else {
                            short_device_label(&self.telemetry.woofer_device_name, "Subwoofer")
                        };

                        edit_row(ui, 0, &format!("FL: {ext_tag}"), ACCENT_CYAN, &mut self.settings.matrix.ext_left);
                        edit_row(ui, 1, &format!("FR: {ext_tag}"), ACCENT_CYAN, &mut self.settings.matrix.ext_right);
                        edit_row(ui, 2, &format!("FC L: {ctr_tag}"), ACCENT_AMBER, &mut self.settings.matrix.lap_left);
                        edit_row(ui, 3, &format!("FC R: {ctr_tag}"), ACCENT_AMBER, &mut self.settings.matrix.lap_right);
                        edit_row(ui, 4, &format!("SL: {rl_tag}"), ACCENT_CYAN, &mut self.settings.matrix.rear_left);
                        edit_row(ui, 5, &format!("SR: {rr_tag}"), ACCENT_CYAN, &mut self.settings.matrix.rear_right);
                        edit_row(ui, 6, &format!("LFE: {wf_tag}"), ACCENT_CYAN, &mut self.settings.matrix.woofer);
                    });
                if let Some((row, col, value, col_lbl)) = pending_matrix_cell {
                    self.pending_action = Some(PendingReviewAction::OverrideCalibratedSetting {
                        setting_label: "Custom Routing Matrix".to_string(),
                        change_desc: format!("Set {} matrix weight to {:.0}%?", col_lbl, value * 100.0),
                        action: CalibratedOverrideAction::SetMatrixCell { row, col, value },
                    });
                }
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
    fn render_30s_test_card(&mut self, ui: &mut Ui) {
        let st = self.test30_status.clone();
        let total_s = if st.total_sec > 1.0 { st.total_sec } else { 18.0 };
        let pct = (st.elapsed_sec / total_s).clamp(0.0, 1.0) as f32;
        let has_data = st.running || st.completed || !st.channel_results.is_empty() || !st.error.is_empty();
        let border_col = if st.running {
            ACCENT_CYAN.linear_multiply(0.75)
        } else if st.completed && st.underruns + st.overruns + st.pad_zero_hits == 0 {
            STATUS_SUCCESS.linear_multiply(0.65)
        } else if !st.error.is_empty() {
            STATUS_RED.linear_multiply(0.65)
        } else {
            BORDER_LINE
        };

        Frame::none()
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, border_col))
            .inner_margin(Margin::symmetric(16.0, 12.0))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let avail_w = ui.available_width();
                let btn_reserve = if st.running { 205.0_f32 } else { 235.0_f32 };
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new((avail_w - btn_reserve - 10.0).max(200.0), 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Adaptive Channel & Auto-Sync Test")
                                        .size(14.8)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.add_space(6.0);
                                let (badge_txt, badge_col) = match st.phase.as_str() {
                                    "freq" => ("Channel Sweep", ACCENT_CYAN),
                                    "latency" => ("Early-Lock Sync", ACCENT_AMBER),
                                    "adjust" => ("Auto-Adjusting", ACCENT_AMBER),
                                    "verify" => ("Sync Verify", STATUS_SUCCESS),
                                    "done" if st.converged_early => ("Early Lock", STATUS_SUCCESS),
                                    "done" => ("Synced", STATUS_SUCCESS),
                                    _ => ("Adaptive", TEXT_DIM),
                                };
                                Frame::none()
                                    .fill(badge_col.linear_multiply(0.14))
                                    .stroke(Stroke::new(1.0_f32, badge_col.linear_multiply(0.55)))
                                    .inner_margin(Margin::symmetric(8.0, 2.0))
                                    .rounding(Rounding::same(99.0))
                                    .show(ui, |ui| {
                                        ui.label(RichText::new(badge_txt).size(10.5).strong().color(badge_col));
                                    });
                            });
                            let sub_txt = if !st.error.is_empty() {
                                st.error.clone()
                            } else if st.running {
                                st.phase_label.clone()
                            } else if st.completed && !st.summary.is_empty() {
                                st.summary.clone()
                            } else {
                                "Adapts duration to your connected speakers: sweeps each channel, locks Bluetooth sync within ±2 ms (stops early once locked), and plays a confirmation chime.".to_string()
                            };
                            ui.add(
                                Label::new(
                                    RichText::new(sub_txt)
                                        .size(11.3)
                                        .color(if !st.error.is_empty() { STATUS_RED } else { TEXT_MUTED }),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if st.running {
                            if action_button(
                                ui,
                                None,
                                "Stop Test",
                                true,
                                STATUS_RED,
                                "Cancel the sync test and return immediately to normal playback",
                            ) {
                                self.router.stop_30s_test();
                            }
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!("{:.1} / ~{:.0}s", st.elapsed_sec, total_s))
                                    .size(12.5)
                                    .strong()
                                    .family(FontFamily::Monospace)
                                    .color(ACCENT_CYAN),
                            );
                        } else if primary_button(ui, Some(VectorIcon::Test), "Run Adaptive Test & Sync", ACCENT_CYAN) {
                            self.focused_test_flow = true;
                            self.active_test_channel = "none".to_string();
                            self.router.set_tester(false, "none", 0.0, self.tester_vol);
                            self.router.start_30s_test();
                            self.test30_status = self.router.get_30s_test_status();
                        }
                    });
                });

                if has_data {
                    ui.add_space(8.0);
                    // Smooth horizontal progress bar with phase color
                    let bar_w = ui.available_width();
                    let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 8.0), Sense::hover());
                    ui.painter().rect_filled(bar_rect, Rounding::same(4.0), BG_WELL);
                    if pct > 0.001 {
                        let fill_col = match st.phase.as_str() {
                            "latency" | "adjust" => ACCENT_AMBER,
                            "verify" | "done" => STATUS_SUCCESS,
                            _ => ACCENT_CYAN,
                        };
                        let fill_rect = Rect::from_min_size(bar_rect.min, Vec2::new(bar_rect.width() * pct, bar_rect.height()));
                        ui.painter().rect_filled(fill_rect, Rounding::same(4.0), fill_col);
                    }
                    ui.add_space(3.0);
                    let p2_lbl = if st.max_rounds_per_bt > 0 {
                        format!("2. Early-Lock Sync (up to {}x/BT)", st.max_rounds_per_bt)
                    } else {
                        "2. Clock & Buffer Verify".to_string()
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("1. Channel Sweep").size(10.0).color(TEXT_DIM));
                        ui.with_layout(Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                            ui.label(RichText::new(p2_lbl).size(10.0).color(TEXT_DIM));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new("3. Adjust & Sync Chime").size(10.0).color(TEXT_DIM));
                        });
                    });

                    ui.add_space(8.0);
                    // 4 compact tabular KPI tiles
                    ui.columns(4, |cols| {
                        let kpi = |ui: &mut Ui, lbl: &str, val: String, sub: String, col: Color32| {
                            Frame::none()
                                .fill(BG_CARD_LOW)
                                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                .inner_margin(Margin::symmetric(10.0, 7.0))
                                .rounding(Rounding::same(8.0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(lbl).size(10.0).color(TEXT_DIM));
                                    ui.add(Label::new(RichText::new(val).size(12.2).strong().family(FontFamily::Monospace).color(col)).truncate());
                                    ui.add(Label::new(RichText::new(sub).size(10.0).color(TEXT_MUTED)).truncate());
                                });
                        };
                        let ch_val = if st.active_channel.is_empty() {
                            if st.completed { "Complete".to_string() } else { "Idle".to_string() }
                        } else {
                            st.active_channel.clone()
                        };
                        let ch_sub = if st.active_target_hz > 1.0 {
                            format!("Target {:.1} Hz", st.active_target_hz)
                        } else {
                            st.mic_name.clone()
                        };
                        kpi(&mut cols[0], "ACTIVE CHANNEL", ch_val, ch_sub, TEXT_PRIMARY);

                        let f_val = if st.used_mic && st.latest_measured_hz > 1.0 {
                            format!("{:.1} Hz", st.latest_measured_hz)
                        } else if !st.used_mic {
                            "Digital only".to_string()
                        } else {
                            "Listening...".to_string()
                        };
                        let f_sub = if st.used_mic && st.latest_snr_db > 0.0 {
                            format!("SNR {:.1} dB", st.latest_snr_db)
                        } else {
                            format!("{} checks done", st.channel_results.len())
                        };
                        kpi(&mut cols[1], "MEASURED FREQ", f_val, f_sub, ACCENT_CYAN);

                        let tot_g = st.underruns + st.overruns + st.pad_zero_hits;
                        let g_col = if tot_g == 0 { STATUS_SUCCESS } else { ACCENT_AMBER };
                        kpi(
                            &mut cols[2],
                            "BT HEALTH",
                            format!("{tot_g} glitches"),
                            format!("u:{} o:{} z:{}  {:+.0} ppm", st.underruns, st.overruns, st.pad_zero_hits, st.drift_ppm),
                            g_col,
                        );

                        let l_val = if st.mean_diff_ms > 0.1 {
                            format!("{:.1} ms", st.mean_diff_ms)
                        } else if !st.latency_rounds.is_empty() {
                            format!("{} rounds", st.latency_rounds.len())
                        } else {
                            "Pending".to_string()
                        };
                        let l_sub = if st.mean_diff_ms > 0.1 {
                            format!("Jitter {:.1} ms", st.jitter_ms)
                        } else if !st.recommended_latency_mode.is_empty() {
                            format!("Mode: {}", st.recommended_latency_mode)
                        } else {
                            "Awaiting probe".to_string()
                        };
                        kpi(&mut cols[3], "SYNC LATENCY", l_val, l_sub, ACCENT_AMBER);
                    });

                    // Dynamic channel sweep results row (width-safe flex wrapping, zero char-by-char squish)
                    if !st.channel_results.is_empty() {
                        ui.add_space(7.0);
                        let chips: Vec<(String, Color32, Color32, Color32)> = st
                            .channel_results
                            .iter()
                            .map(|r| {
                                let c = if r.passed { ACCENT_CYAN } else { ACCENT_AMBER };
                                let txt = if st.used_mic {
                                    format!("{} · {:.0}->{:.0}Hz · {:.0}dB", r.channel_label, r.target_hz, r.measured_hz, r.snr_db)
                                } else {
                                    format!("{} · {:.0}Hz · {}g", r.channel_label, r.target_hz, r.bt_glitches)
                                };
                                (txt, c.linear_multiply(0.11), c.linear_multiply(0.48), TEXT_PRIMARY)
                            })
                            .collect();
                        render_flex_chips(ui, &chips, 10.3, 24.0);
                    }

                    // Latency rounds strip
                    if !st.latency_rounds.is_empty() {
                        ui.add_space(6.0);
                        let round_chips: Vec<(String, Color32, Color32, Color32)> = st
                            .latency_rounds
                            .iter()
                            .map(|lr| {
                                let c = if lr.valid { ACCENT_AMBER } else { TEXT_DIM };
                                let txt = if lr.valid {
                                    format!("R{}: {:.1}ms (air +{:.1}ms)", lr.round, lr.diff_ms, lr.extra_air_ms)
                                } else {
                                    format!("R{}: missed", lr.round)
                                };
                                (txt, BG_CARD_LOW, c.linear_multiply(0.55), c)
                            })
                            .collect();
                        render_flex_chips(ui, &round_chips, 10.2, 22.0);
                    }

                    // Applied auto-adjustments banner
                    if !st.adjustments.is_empty() {
                        ui.add_space(6.0);
                        Frame::none()
                            .fill(STATUS_SUCCESS.linear_multiply(0.10))
                            .stroke(Stroke::new(1.0_f32, STATUS_SUCCESS.linear_multiply(0.45)))
                            .inner_margin(Margin::symmetric(10.0, 5.0))
                            .rounding(Rounding::same(8.0))
                            .show(ui, |ui| {
                                ui.add(
                                    Label::new(
                                        RichText::new(format!("Auto-adjusted: {}", st.adjustments.join("  ·  ")))
                                            .size(11.0)
                                            .color(STATUS_SUCCESS),
                                    )
                                    .wrap(),
                                );
                            });
                    }
                    if !st.quiet_mic_bt_names.is_empty() && !st.running {
                        ui.add_space(6.0);
                        Frame::none()
                            .fill(ACCENT_AMBER.linear_multiply(0.10))
                            .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.55)))
                            .inner_margin(Margin::symmetric(10.0, 6.0))
                            .rounding(Rounding::same(8.0))
                            .show(ui, |ui| {
                                ui.add(
                                    Label::new(
                                        RichText::new(format!(
                                            "Quiet earbud / BT tip ({}): mic couldn't hear chirps clearly — hold 1 earbud near your laptop mic to re-test, OR tap Sync Clap and slide BT Delay Fine-Tune below.",
                                            st.quiet_mic_bt_names.join(", ")
                                        ))
                                        .size(11.0)
                                        .color(ACCENT_AMBER),
                                    )
                                    .wrap(),
                                );
                            });
                    }
                }
            });
    }

    fn render_tester_tab(&mut self, ui: &mut Ui) {
        if is_focused_testing_active(
            self.active_tab == NavTab::TestSync,
            self.focused_test_flow,
            self.test30_status.running,
        ) {
            self.render_focused_testing_view(ui);
            return;
        }

        // Stitch Step 2 Header Strip
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new("Step 2: Check speaker positions & sync timing")
                        .size(18.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("Tap any speaker pad below to hear a test chime, then run Auto-Sync so wired and Bluetooth speakers stay locked together.")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary_button(ui, Some(VectorIcon::Listen), "Next: Open Mixer ->", ACCENT_CYAN) {
                    self.switch_tab(NavTab::Listen, ui.ctx());
                }
                if action_button(
                    ui,
                    Some(VectorIcon::Speakers),
                    "<- Configure Speakers",
                    false,
                    TEXT_PRIMARY,
                    "Return to Step 1 (Connect & Assign Speakers)",
                ) {
                    self.active_test_channel = "none".to_string();
                    self.router.set_tester(false, "none", 0.0, self.tester_vol);
                    self.devices = self.router.cached_devices();
                    self.router.refresh_devices_async();
                    self.device_setup.open_reconfigure(&self.settings, &self.devices);
                }
            });
        });
        ui.add_space(10.0);

        // Live Windows System Audio + Endpoint Readiness monitor
        self.render_system_audio_monitor_strip(ui);
        ui.add_space(10.0);

        // Live 30-Second Full Test & Auto-Sync Calibration Panel
        self.render_30s_test_card(ui);
        ui.add_space(12.0);

        let avail_w = ui.available_width();
        let gap = 14.0_f32;
        let left_w = ((avail_w - gap) * 0.58).max(380.0);
        let right_w = (avail_w - gap - left_w).max(280.0);

        ui.horizontal_top(|ui| {
            // Left (7/12): Interactive Room Speaker Map (3x2 spatial grid + sweeps)
            ui.allocate_ui_with_layout(Vec2::new(left_w, 0.0), Layout::top_down(Align::LEFT), |ui| {
                self.render_room_speaker_test_grid(ui);
            });

            ui.add_space(gap);

            // Right (5/12): 1-Click Auto-Sync Timing + Sync Stability + Collapsible Trim
            ui.allocate_ui_with_layout(Vec2::new(right_w, 0.0), Layout::top_down(Align::LEFT), |ui| {
                self.render_sync_and_calibration_card(ui);
            });
        });
    }

    fn render_system_audio_monitor_strip(&mut self, ui: &mut Ui) {
        let cap_id = self.telemetry.active_capture_id.clone();
        let cap_name = short_device_label(&self.telemetry.capture_device_name, "Windows Default");
        let ext_id = self.telemetry.active_external_audio_dev_id.clone();
        let ext_name = short_device_label(&self.telemetry.active_external_audio_dev_name, "");
        let ext_differs = !ext_id.is_empty() && !cap_id.is_empty() && !ext_id.eq_ignore_ascii_case(&cap_id);

        // Find any configured/active output muted or very quiet (<25%) in Windows
        let quiet_or_muted: Vec<(String, String)> = self
            .devices
            .iter()
            .filter(|d| d.flow == "render" && d.is_active() && (d.win_muted || d.win_volume_pct < 25))
            .filter(|d| {
                d.id.eq_ignore_ascii_case(&self.telemetry.active_external_id)
                    || d.id.eq_ignore_ascii_case(&self.telemetry.active_center_id)
                    || d.id.eq_ignore_ascii_case(&self.telemetry.active_rear_id)
                    || d.id.eq_ignore_ascii_case(&self.telemetry.active_rear_right_id)
                    || d.id.eq_ignore_ascii_case(&self.telemetry.active_woofer_id)
            })
            .map(|d| (d.id.clone(), short_device_label(&d.name, "Speaker")))
            .collect();

        let (dot_col, msg_text) = if ext_differs {
            (
                ACCENT_AMBER,
                format!(
                    "System audio detected on \"{ext_name}\" while capture target is \"{cap_name}\" — switch Windows output or test chimes below."
                ),
            )
        } else if !ext_id.is_empty() {
            (
                STATUS_SUCCESS,
                format!(
                    "Live Windows app audio active on \"{ext_name}\" — test tones pause system forwarding temporarily; click Next: Open Mixer when done."
                ),
            )
        } else if !cap_id.is_empty() {
            (
                ACCENT_CYAN,
                format!(
                    "System capture ready: \"{cap_name}\" (no other app playing right now — play video/music in Chrome to verify system capture)."
                ),
            )
        } else {
            (
                ACCENT_AMBER,
                "No Windows playback device ready for system capture — check your speakers in Windows Sound.".to_string(),
            )
        };

        let border_col = if ext_differs {
            ACCENT_AMBER.linear_multiply(0.70)
        } else {
            BORDER_LINE
        };
        Frame::none()
            .fill(BG_CARD_LOW)
            .stroke(Stroke::new(1.0_f32, border_col))
            .inner_margin(Margin::symmetric(14.0, 9.0))
            .rounding(Rounding::same(10.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let (dr, _) = ui.allocate_exact_size(Vec2::new(8.0, 18.0), Sense::hover());
                    ui.painter().circle_filled(dr.center(), 3.4_f32, dot_col);
                    ui.label(
                        RichText::new("Windows System Audio:")
                            .size(11.6)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add(Label::new(RichText::new(msg_text).size(11.4).color(TEXT_MUTED)).wrap());
                });
                if ext_differs || !quiet_or_muted.is_empty() || self.active_test_channel != "none" {
                    ui.add_space(5.0);
                    ui.horizontal_wrapped(|ui| {
                        if ext_differs
                            && action_button(
                                ui,
                                Some(VectorIcon::Refresh),
                                &format!("Switch Default -> {cap_name}"),
                                false,
                                ACCENT_AMBER,
                                "Align Windows default output so other apps feed CenterStage capture",
                            )
                        {
                            self.router.set_default_render_endpoint_async(cap_id);
                            self.show_toast(&format!("Switching Windows default output to {cap_name}…"), false);
                        }
                        if !quiet_or_muted.is_empty()
                            && action_button(
                                ui,
                                Some(VectorIcon::Unmute),
                                &format!("Unmute / 80% ({})", quiet_or_muted.len()),
                                false,
                                ACCENT_CYAN,
                                "Unmute and raise quiet connected Windows speaker volume to 80% so tones are audible",
                            )
                        {
                            let q_ids: Vec<String> = quiet_or_muted.iter().map(|(id, _)| id.clone()).collect();
                            for d in &mut self.devices {
                                if q_ids.iter().any(|id| d.id.eq_ignore_ascii_case(id)) {
                                    d.win_muted = false;
                                    if d.win_volume_pct < 80 {
                                        d.win_volume_pct = 80;
                                    }
                                }
                            }
                            self.router.unmute_render_endpoints_async(q_ids, 80);
                            self.show_toast("Unmuting and raising active speakers to 80% in Windows…", false);
                        }
                        if self.active_test_channel != "none"
                            && action_button(
                                ui,
                                Some(VectorIcon::Listen),
                                "Resume System Audio",
                                false,
                                STATUS_SUCCESS,
                                "Stop test tones and immediately hear live Windows audio across your speakers",
                            )
                        {
                            self.active_test_channel = "none".to_string();
                            self.router.set_tester(false, "none", 0.0, self.tester_vol);
                            self.restore_active_tab_mode();
                        }
                    });
                }
            });
    }

    fn render_room_speaker_test_grid(&mut self, ui: &mut Ui) {
        let time_s = ui.input(|i| i.time);
        let conn_count = connected_physical_count(&self.telemetry, &self.settings);
        let front_or_center_ok =
            tester_pad_cardspec(&self.telemetry, &self.settings, conn_count, "fl").2
                || tester_pad_cardspec(&self.telemetry, &self.settings, conn_count, "fr").2
                || tester_pad_cardspec(&self.telemetry, &self.settings, conn_count, "fc").2;

        studio_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new("Room Speaker Map")
                            .size(14.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("Click any active pad to play a chime strictly on that physical speaker")
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    Frame::none()
                        .fill(BG_CONTROL)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::symmetric(9.0, 3.0))
                        .rounding(Rounding::same(99.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("{conn_count} active"))
                                    .size(10.8)
                                    .color(TEXT_MUTED),
                            );
                        });
                });
            });

            // Live Plain-English Test Guidance strip
            ui.add_space(8.0);
            Frame::none()
                .fill(BG_CARD_LOW)
                .stroke(Stroke::new(
                    1.0_f32,
                    if self.active_test_channel != "none" {
                        ACCENT_CYAN.linear_multiply(0.75)
                    } else {
                        BORDER_LINE
                    },
                ))
                .inner_margin(Margin::symmetric(12.0, 6.0))
                .rounding(Rounding::same(8.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let dot_col = if self.active_test_channel != "none" {
                            ACCENT_CYAN
                        } else if conn_count > 0 {
                            STATUS_SUCCESS
                        } else {
                            ACCENT_AMBER
                        };
                        let (dr, _) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dr.center(), 3.2_f32, dot_col);
                        let guide_txt = if self.active_test_channel != "none" {
                            format!(
                                "Playing {} test tone across your real connected hardware — click Stop Tone or tap the pad again when done.",
                                self.active_test_channel.to_uppercase()
                            )
                        } else if conn_count == 0 {
                            "No speakers connected yet — plug in headphones or turn on a speaker in Step 1.".to_string()
                        } else {
                            "Active pads highlight when playing; dashed pads are optional or not connected yet.".to_string()
                        };
                        ui.add(Label::new(RichText::new(guide_txt).size(11.3).color(TEXT_MUTED)).wrap());
                    });
                });
            ui.add_space(10.0);

            // 3x2 Room Spatial Grid: Row 1 (FL, FC Center, FR), Row 2 (SL Rear L, SR Rear R, LFE Sub)
            ui.columns(3, |cols| {
                let grid_pads = [
                    ("fl", ACCENT_CYAN),
                    ("fc", ACCENT_AMBER),
                    ("fr", ACCENT_CYAN),
                    ("sl", ACCENT_CYAN),
                    ("sr", ACCENT_CYAN),
                    ("lfe", ACCENT_CYAN),
                ];
                for (idx, &(ch, col)) in grid_pads.iter().enumerate() {
                    let (title, sub, enabled, full_tip) =
                        tester_pad_cardspec(&self.telemetry, &self.settings, conn_count, ch);
                    let active = enabled && self.active_test_channel == ch;
                    cols[idx % 3].vertical(|ui| {
                        if tester_speaker_pad(
                            ui,
                            ch,
                            &title,
                            &sub,
                            enabled,
                            active,
                            col,
                            time_s as f32,
                            self.device_setup.reduced_motion,
                            &full_tip,
                        ) {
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

            ui.add_space(4.0);
            // Bottom Sweeps, Sync Clap, Stop & Chime Level row inside Room Map
            Frame::none()
                .fill(BG_CARD_LOW)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .inner_margin(Margin::symmetric(12.0, 9.0))
                .rounding(Rounding::same(10.0))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let orbit_active = self.active_test_channel == "orbit";
                        let sync_active = self.active_test_channel == "sync";
                        ui.add_enabled_ui(conn_count > 0, |ui| {
                            if action_button(
                                ui,
                                Some(VectorIcon::Play),
                                "Play Surround Sweep",
                                orbit_active,
                                ACCENT_CYAN,
                                "Sweep chime clockwise around all connected speakers",
                            ) {
                                if orbit_active {
                                    self.active_test_channel = "none".to_string();
                                    self.router.set_tester(false, "none", 0.0, self.tester_vol);
                                } else {
                                    self.active_test_channel = "orbit".to_string();
                                    self.router.set_tester(true, "orbit", self.tester_pan, self.tester_vol);
                                }
                            }
                            if action_button(
                                ui,
                                Some(VectorIcon::Test),
                                "Sync Clap",
                                sync_active,
                                ACCENT_AMBER,
                                "Play simultaneous sync clap pulse across all active speakers",
                            ) {
                                if sync_active {
                                    self.active_test_channel = "none".to_string();
                                    self.router.set_tester(false, "none", 0.0, self.tester_vol);
                                } else {
                                    self.active_test_channel = "sync".to_string();
                                    self.router.set_tester(true, "sync", self.tester_pan, self.tester_vol);
                                }
                            }
                        });
                        if action_button(
                            ui,
                            Some(VectorIcon::Stop),
                            "Stop",
                            false,
                            TEXT_MUTED,
                            "Stop active test tone",
                        ) {
                            self.active_test_channel = "none".to_string();
                            self.router.set_tester(false, "none", 0.0, self.tester_vol);
                        }
                    });

                    ui.add_space(6.0);
                    ui.columns(2, |cols| {
                        let mut pan = self.tester_pan as f32;
                        let pan_tip = format!(
                            "Sweep smoothly across {} <-> {} <-> {}",
                            if self.telemetry.active_external_id.is_empty() {
                                "Front L (unassigned)".to_string()
                            } else {
                                short_device_label(&self.telemetry.external_device_name, "Front L")
                            },
                            if self.telemetry.active_center_id.is_empty() {
                                "Center (unassigned)".to_string()
                            } else {
                                short_device_label(&self.telemetry.center_device_name, "Center")
                            },
                            if self.telemetry.active_external_id.is_empty() {
                                "Front R (unassigned)".to_string()
                            } else {
                                short_device_label(&self.telemetry.external_device_name, "Front R")
                            },
                        );
                        let (mut c1, mut c2) = (false, false);
                        cols[0].add_enabled_ui(front_or_center_ok, |ui| {
                            let (chg, _) = studio_slider(
                                ui,
                                "tst_pan",
                                "Front Pan Sweep",
                                &mut pan,
                                -1.0..=1.0,
                                0.0,
                                ACCENT_AMBER,
                                &pan_tip,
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
                            c1 = chg;
                        });
                        if c1 {
                            self.tester_pan = pan as f64;
                            self.active_test_channel = "pan".to_string();
                            self.router
                                .set_tester(true, "pan", self.tester_pan, self.tester_vol);
                        }

                        let mut vol = (self.tester_vol * 100.0) as f32;
                        cols[1].add_enabled_ui(conn_count > 0, |ui| {
                            let (chg, _) = studio_slider(
                                ui,
                                "tst_vol",
                                "Chime Level",
                                &mut vol,
                                5.0..=100.0,
                                55.0,
                                ACCENT_CYAN,
                                "Loudness of the isolated test tones",
                                |v| format!("{:.0}%", v),
                            );
                            c2 = chg;
                        });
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
                    self.render_bt_fine_tune_bar(ui);
                });
        });
    }

    fn active_bluetooth_endpoints(&self) -> Vec<(String, String, bool)> {
        let mut out: Vec<(String, String, bool)> = Vec::new();
        let push_unique = |list: &mut Vec<(String, String, bool)>, id: &str, name: &str, def_id: &str| {
            if id.is_empty() || list.iter().any(|(x, _, _)| x.eq_ignore_ascii_case(id)) {
                return;
            }
            let is_def = !def_id.is_empty() && id.eq_ignore_ascii_case(def_id);
            list.push((id.to_string(), short_device_label(name, "Bluetooth"), is_def));
        };
        for sp in &self.telemetry.active_speakers {
            if sp.is_bluetooth {
                push_unique(&mut out, &sp.device_id, &sp.device_name, &self.telemetry.active_capture_id);
            }
        }
        if out.is_empty() {
            for d in &self.devices {
                if d.flow == "render" && d.is_bluetooth && d.is_active() {
                    let configured = self
                        .settings
                        .configured_speakers
                        .iter()
                        .any(|p| p.device_id.eq_ignore_ascii_case(&d.id));
                    if configured {
                        push_unique(&mut out, &d.id, &d.name, &self.telemetry.active_capture_id);
                    }
                }
            }
        }
        out
    }

    fn active_wireless_tune_endpoints(&self) -> Vec<(String, String, bool, bool)> {
        let mut out: Vec<(String, String, bool, bool)> = self
            .active_bluetooth_endpoints()
            .into_iter()
            .map(|(id, name, is_def)| (id, name, is_def, false))
            .collect();
        let push_mob = |list: &mut Vec<(String, String, bool, bool)>, id: &str, name: &str| {
            if id.is_empty()
                || !is_mobile_device_id(id)
                || list.iter().any(|(x, _, _, _)| x.eq_ignore_ascii_case(id))
            {
                return;
            }
            list.push((
                id.to_string(),
                short_device_label(name, "Mobile"),
                false,
                true,
            ));
        };
        for c in self.router.mobile_bridge().connected_clients() {
            push_mob(&mut out, &c.device_id, &c.name);
        }
        for sp in &self.telemetry.active_speakers {
            if is_mobile_device_id(&sp.device_id) {
                push_mob(&mut out, &sp.device_id, &sp.device_name);
            }
        }
        for d in &self.devices {
            if d.flow == "render" && is_mobile_device_id(&d.id) && d.is_active() {
                push_mob(&mut out, &d.id, &d.name);
            }
        }
        out
    }

    fn render_bt_fine_tune_bar(&mut self, ui: &mut Ui) {
        let tune_devs = self.active_wireless_tune_endpoints();
        if tune_devs.is_empty() {
            return;
        }
        if !tune_devs
            .iter()
            .any(|(id, _, _, _)| id.eq_ignore_ascii_case(&self.selected_bt_tune_id))
        {
            // Prefer secondary BT (earbuds) or an active Mobile phone first
            self.selected_bt_tune_id = tune_devs
                .iter()
                .find(|(_, _, is_def, is_mob)| !*is_def && !*is_mob)
                .or_else(|| tune_devs.iter().find(|(_, _, _, is_mob)| *is_mob))
                .or_else(|| tune_devs.first())
                .map(|(id, _, _, _)| id.clone())
                .unwrap_or_default();
        }
        let Some((sel_id, sel_name, sel_is_def, sel_is_mob)) = tune_devs
            .iter()
            .find(|(id, _, _, _)| id.eq_ignore_ascii_case(&self.selected_bt_tune_id))
            .cloned()
        else {
            return;
        };

        let has_bt = tune_devs.iter().any(|(_, _, _, m)| !*m);
        let has_mob = tune_devs.iter().any(|(_, _, _, m)| *m);
        let bar_title = match (has_bt, has_mob) {
            (true, true) => "BT & Mobile Sync Fine-Tune (Live Zero-Restart)",
            (false, true) => "Mobile Sync Fine-Tune (Wi-Fi & USB · All Devices)",
            _ => "BT Delay Fine-Tune (Earbuds & Multi-BT)",
        };

        ui.add_space(8.0);
        Frame::none()
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(12.0, 9.0))
            .rounding(Rounding::same(9.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(bar_title)
                            .size(11.8)
                            .strong()
                            .color(if sel_is_mob { STATUS_SUCCESS } else { ACCENT_AMBER }),
                    );
                    if tune_devs.len() >= 2 {
                        for (id, nm, is_def, is_mob) in &tune_devs {
                            let active = id.eq_ignore_ascii_case(&sel_id);
                            let lbl = if *is_mob {
                                format!("{nm} · Mobile")
                            } else if *is_def {
                                format!("{nm} · Slowest Default")
                            } else {
                                nm.clone()
                            };
                            let tint = if *is_mob {
                                STATUS_SUCCESS
                            } else if *is_def {
                                ACCENT_AMBER
                            } else {
                                ACCENT_CYAN
                            };
                            if action_button(
                                ui,
                                None,
                                &lbl,
                                active,
                                tint,
                                "Select wireless or mobile speaker to fine-tune sync live",
                            ) {
                                self.selected_bt_tune_id = id.clone();
                            }
                        }
                    } else if sel_is_mob {
                        ui.label(
                            RichText::new(format!("({sel_name} · Mobile Live Trim)"))
                                .size(10.8)
                                .color(TEXT_DIM),
                        );
                    } else if sel_is_def {
                        ui.label(
                            RichText::new(format!("({sel_name} · Slowest Default)"))
                                .size(10.8)
                                .color(TEXT_DIM),
                        );
                    }
                });

                if sel_is_mob {
                    let trim_key = format!("mobile_trim::{sel_id}");
                    let mut cur_trim = self
                        .settings
                        .calibrated_device_offsets_ms
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&trim_key))
                        .map(|(_, &v)| v)
                        .unwrap_or(0.0) as f32;
                    let live_client = self
                        .router
                        .mobile_bridge()
                        .connected_clients()
                        .into_iter()
                        .find(|c| c.device_id.eq_ignore_ascii_case(&sel_id));

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new((ui.available_width() - 215.0).max(160.0), 0.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                let (chg, _) = studio_slider(
                                    ui,
                                    &format!("mob_trim_{sel_id}"),
                                    &format!("{sel_name} Ear Sync Trim"),
                                    &mut cur_trim,
                                    -250.0..=250.0,
                                    0.0,
                                    STATUS_SUCCESS,
                                    "Zero-restart live trim! Slide Earlier (+ms) if phone lags behind your main speakers, or Later (-ms) if phone plays too early.",
                                    |v| format!("{:+.1} ms", v),
                                );
                                if chg {
                                    apply_calibrated_override_action(
                                        &mut self.settings,
                                        CalibratedOverrideAction::SetMobileTrim {
                                            mob_id: sel_id.clone(),
                                            trim_ms: (cur_trim as f64 * 10.0).round() / 10.0,
                                        },
                                        false,
                                    );
                                    self.commit_settings(false);
                                }
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if action_button(
                                ui,
                                None,
                                "Earlier +5",
                                false,
                                STATUS_SUCCESS,
                                "Play phone 5 ms earlier (+5 ms) to catch up if it lags behind",
                            ) {
                                apply_calibrated_override_action(
                                    &mut self.settings,
                                    CalibratedOverrideAction::NudgeMobileTrim {
                                        mob_id: sel_id.clone(),
                                        delta_ms: 5.0,
                                    },
                                    false,
                                );
                                self.commit_settings(true);
                            }
                            if cur_trim.abs() >= 0.4
                                && action_button(
                                    ui,
                                    None,
                                    "0",
                                    false,
                                    TEXT_MUTED,
                                    "Reset manual ear sync trim for this phone to 0 ms",
                                )
                            {
                                apply_calibrated_override_action(
                                    &mut self.settings,
                                    CalibratedOverrideAction::SetMobileTrim {
                                        mob_id: sel_id.clone(),
                                        trim_ms: 0.0,
                                    },
                                    false,
                                );
                                self.commit_settings(true);
                            }
                            if action_button(
                                ui,
                                None,
                                "Later -5",
                                false,
                                ACCENT_AMBER,
                                "Delay phone 5 ms later (-5 ms) on PC if it hits ahead of other speakers",
                            ) {
                                apply_calibrated_override_action(
                                    &mut self.settings,
                                    CalibratedOverrideAction::NudgeMobileTrim {
                                        mob_id: sel_id.clone(),
                                        delta_ms: -5.0,
                                    },
                                    false,
                                );
                                self.commit_settings(true);
                            }
                        });
                    });

                    ui.add_space(2.0);
                    let mob_note = if let Some(c) = live_client {
                        format!(
                            "Live path ~{:.0} ms (HAL {:.0} + buf {:.0} + RTT {:.0}) · PC wait +{:.0} ms · Changes apply instantaneously with zero restart.",
                            c.est_path_ms, c.output_lat_ms, c.phone_buf_ms, c.rtt_ms, c.applied_delay_ms
                        )
                    } else {
                        "Play Sync Clap and slide Earlier (+ms) or Later (-ms) until phone matches your other speakers cleanly (saved per device).".to_string()
                    };
                    ui.add(Label::new(RichText::new(mob_note).size(10.6).color(TEXT_DIM)).wrap());
                } else {
                    let existing_opt = self
                        .settings
                        .calibrated_device_offsets_ms
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&sel_id))
                        .map(|(_, &v)| v);
                    let mut cur_ms = existing_opt.unwrap_or(220.0) as f32;
                    let uncal = existing_opt.is_none();

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new((ui.available_width() - 130.0).max(160.0), 0.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                let (chg, _) = studio_slider(
                                    ui,
                                    &format!("bt_tune_{sel_id}"),
                                    &format!("{sel_name} Air Offset"),
                                    &mut cur_ms,
                                    0.0..=420.0,
                                    220.0,
                                    ACCENT_AMBER,
                                    "Play Sync Clap, wear earbuds/sit at listening spot, and slide until all speakers clap together. Slowest BT becomes Windows Default automatically.",
                                    |v| {
                                        if uncal && (v - 220.0).abs() < 0.1 {
                                            "Uncalibrated".to_string()
                                        } else {
                                            format!("{:.1} ms", v)
                                        }
                                    },
                                );
                                if chg {
                                    let act = CalibratedOverrideAction::SetBtOffsetExact {
                                        bt_id: sel_id.clone(),
                                        next_ms: (cur_ms as f64 * 10.0).round() / 10.0,
                                    };
                                    // Uncalibrated BT earbuds adjust immediately live without confirmation;
                                    // locked calibrated offsets unlock cleanly once on edit.
                                    if uncal || !self.settings.test_calibration_locked {
                                        apply_calibrated_override_action(&mut self.settings, act, false);
                                        self.commit_settings(false);
                                    } else if self.try_or_confirm_calibrated(
                                        &format!("{sel_name} Sync Offset"),
                                        format!("Adjust calibrated offset for {sel_name} to {:.1} ms?", cur_ms),
                                        act,
                                    ) {
                                        self.commit_settings(false);
                                    }
                                }
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let apply_nudge = |app: &mut Self, delta: f64| {
                                let act = CalibratedOverrideAction::NudgeBtOffset {
                                    bt_id: sel_id.clone(),
                                    delta_ms: delta,
                                };
                                if uncal || !app.settings.test_calibration_locked {
                                    apply_calibrated_override_action(&mut app.settings, act, false);
                                    app.commit_settings(true);
                                } else if app.try_or_confirm_calibrated(
                                    &format!("{sel_name} Sync Offset"),
                                    format!("Adjust {sel_name} sync offset by {delta:+.0} ms?"),
                                    act,
                                ) {
                                    app.commit_settings(true);
                                }
                            };
                            if action_button(ui, None, "+5", false, ACCENT_CYAN, "Increase BT offset +5 ms") {
                                apply_nudge(self, 5.0);
                            }
                            if action_button(ui, None, "-5", false, ACCENT_AMBER, "Decrease BT offset -5 ms") {
                                apply_nudge(self, -5.0);
                            }
                        });
                    });

                    ui.add_space(2.0);
                    ui.add(
                        Label::new(
                            RichText::new("Play Sync Clap and slide until speakers clap as one (for earbuds, either wear both/1+X1 and tune live, or hold 1 earbud near the laptop mic during Adaptive Test).")
                                .size(10.6)
                                .color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                }
            });
    }

    fn render_sync_and_calibration_card(&mut self, ui: &mut Ui) {
        let mut dirty = false;
        let conn_count = connected_physical_count(&self.telemetry, &self.settings);

        studio_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new("Auto-Sync Timing")
                            .size(14.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("Matches wired speakers to real Bluetooth delay")
                            .size(11.3)
                            .color(TEXT_MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let prev_align = self.settings.auto_sync_enabled;
                    let mut align_tmp = prev_align;
                    if toggle_switch(
                        ui,
                        "sw_auto_sync_align",
                        &mut align_tmp,
                        ACCENT_CYAN,
                        "Automatically align faster wired speakers to match the slowest active speaker",
                    ) {
                        if self.try_or_confirm_calibrated(
                            "Auto-Align Timing",
                            format!(
                                "{} automatic wired-to-Bluetooth time alignment?",
                                if align_tmp { "Enable" } else { "Disable" }
                            ),
                            CalibratedOverrideAction::SetAutoAlign(align_tmp),
                        ) {
                            dirty = true;
                        }
                    }
                    ui.label(RichText::new("Auto-Align").size(11.8).color(TEXT_PRIMARY));
                    if self.settings.test_calibration_locked {
                        ui.add_space(6.0);
                        if render_test_locked_pill(ui) {
                            self.request_unlock_all_calibrated();
                        }
                    }
                });
            });

            ui.add_space(10.0);
            // Real Bluetooth Delay Card + Full-Width Primary Auto-Sync Action
            Frame::none()
                .fill(BG_CARD_LOW)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .inner_margin(Margin::symmetric(12.0, 10.0))
                .rounding(Rounding::same(10.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let lbl = if self.telemetry.bt_bypass_active {
                            "Wired-only latency"
                        } else {
                            "Bluetooth software queue"
                        };
                        ui.label(RichText::new(lbl).size(11.5).color(TEXT_MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let val_txt = if self.telemetry.bt_bypass_active {
                                format!("{:.1} ms (Bypassed)", self.telemetry.buffer_fill_ms)
                            } else {
                                format!("{:.1} ms", self.telemetry.bt_software_delay_ms)
                            };
                            ui.label(
                                RichText::new(val_txt)
                                    .size(12.5)
                                    .strong()
                                    .family(FontFamily::Monospace)
                                    .color(if self.telemetry.bt_bypass_active {
                                        STATUS_SUCCESS
                                    } else {
                                        ACCENT_AMBER
                                    }),
                            );
                        });
                    });
                    ui.add_space(8.0);
                    let w_btn = ui.available_width().max(160.0);
                    ui.add_enabled_ui(conn_count > 0 && !self.telemetry.auto_sync.running, |ui| {
                        let lbl = if self.telemetry.auto_sync.running {
                            "Calibrating Speakers..."
                        } else {
                            "Auto-Sync Speakers"
                        };
                        if primary_button_wide(ui, w_btn, Some(VectorIcon::Test), lbl, ACCENT_CYAN) {
                            self.show_sync_steps = true;
                            self.dismissed_ear_guide = false;
                            self.router.start_auto_sync();
                            self.telemetry.auto_sync = self.router.get_auto_sync_status();
                        }
                    });
                });

            // Collapsible Plain-English Auto-Sync Timeline
            let sync_st = &self.telemetry.auto_sync;
            if sync_st.running || !sync_st.steps.is_empty() {
                ui.add_space(8.0);
                Frame::none()
                    .fill(BG_CARD_LOW)
                    .stroke(Stroke::new(
                        1.0_f32,
                        if sync_st.running {
                            ACCENT_CYAN.linear_multiply(0.65)
                        } else {
                            BORDER_LINE
                        },
                    ))
                    .inner_margin(Margin::symmetric(12.0, 8.0))
                    .rounding(Rounding::same(9.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let hdr = if sync_st.running {
                                format!("Sync Progress · {}", sync_st.current_step)
                            } else if !sync_st.error.is_empty() {
                                format!("Sync Check · {}", sync_st.error)
                            } else {
                                format!("Sync Status · {}", sync_st.summary_message)
                            };
                            ui.add(
                                Label::new(
                                    RichText::new(hdr)
                                        .size(11.8)
                                        .strong()
                                        .color(if sync_st.running { ACCENT_CYAN } else { TEXT_PRIMARY }),
                                )
                                .wrap(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let t_lbl = if self.show_sync_steps { "Hide" } else { "Steps" };
                                if action_button(ui, None, t_lbl, false, TEXT_MUTED, "Toggle step-by-step sync timeline") {
                                    self.show_sync_steps = !self.show_sync_steps;
                                }
                            });
                        });
                        if self.show_sync_steps {
                            ui.add_space(5.0);
                            for step in &sync_st.steps {
                                ui.horizontal(|ui| {
                                    let (dr, _) = ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                                    let dot_c = if step.done {
                                        STATUS_SUCCESS
                                    } else if step.active {
                                        ACCENT_CYAN
                                    } else {
                                        TEXT_DIM
                                    };
                                    ui.painter().circle_filled(dr.center(), 3.6_f32, dot_c);
                                    ui.label(
                                        RichText::new(&step.label)
                                            .size(11.2)
                                            .strong()
                                            .color(if step.done || step.active { TEXT_PRIMARY } else { TEXT_MUTED }),
                                    );
                                    if !step.detail.is_empty() {
                                        ui.add(Label::new(RichText::new(format!("— {}", step.detail)).size(10.8).color(TEXT_MUTED)).wrap());
                                    }
                                });
                            }
                        }
                    });
            }

            // Smart Sync Profiles
            ui.add_space(10.0);
            ui.label(RichText::new("Sync Stability").size(12.5).strong().color(TEXT_PRIMARY));
            ui.add_space(4.0);
            let cur_lat = match self.settings.latency_mode.as_str() {
                "low" | "ultra" => 0,
                "smooth" | "safe" => 2,
                _ => 1,
            };
            segmented_3(
                ui,
                ["Ultra-Low", "Balanced", "Smooth"],
                cur_lat,
                ACCENT_CYAN,
                |idx| {
                    dirty |= self.select_latency_mode_guarded(idx);
                },
            );
            ui.add_space(6.0);
            let prof_desc = match cur_lat {
                0 => "Ultra-Low keeps lip-sync tightest for movies and video.",
                1 => "Balanced (Recommended): tight lip-sync + rock-solid Bluetooth drift locking.",
                _ => "Smooth adds stability cushion if a weak Bluetooth link crackles.",
            };
            ui.add(Label::new(RichText::new(prof_desc).size(11.0).color(TEXT_MUTED)).wrap());

            // Ear-Guided SYNC CLAP Alignment Helper when Bluetooth is active
            let bt_dev_id = {
                let bts = self.active_bluetooth_endpoints();
                bts.iter()
                    .find(|(id, _, _)| id.eq_ignore_ascii_case(&self.selected_bt_tune_id))
                    .or_else(|| bts.first())
                    .map(|(id, _, _)| id.clone())
            };
            if let Some(ref bt_id) = bt_dev_id {
                let show_ear = !self.dismissed_ear_guide
                    && (self.active_test_channel == "sync" || self.telemetry.auto_sync.needs_ear_guide);
                if show_ear {
                    ui.add_space(8.0);
                    Frame::none()
                        .fill(BG_CARD_LOW)
                        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.7)))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .rounding(Rounding::same(9.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("Ear-Guided Alignment (SYNC CLAP)")
                                    .size(12.0)
                                    .strong()
                                    .color(ACCENT_AMBER),
                            );
                            ui.add(
                                Label::new(
                                    RichText::new("Tap Rear Early / Late while SYNC CLAP plays until both speakers clap together.")
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                )
                                .wrap(),
                            );
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                if action_button(ui, None, "Rear Late (-5 ms)", false, ACCENT_AMBER, "Increase Bluetooth offset by 5 ms if Rear echoes late") {
                                    if self.try_or_confirm_calibrated(
                                        "Bluetooth Sync Offset",
                                        "Adjust calibrated Bluetooth timing offset by +5.0 ms?".to_string(),
                                        CalibratedOverrideAction::NudgeBtOffset {
                                            bt_id: bt_id.clone(),
                                            delta_ms: 5.0,
                                        },
                                    ) {
                                        dirty = true;
                                    }
                                }
                                if action_button(ui, None, "Rear Early (+5 ms)", false, TEXT_PRIMARY, "Decrease Bluetooth offset by 5 ms if Rear hits early") {
                                    if self.try_or_confirm_calibrated(
                                        "Bluetooth Sync Offset",
                                        "Adjust calibrated Bluetooth timing offset by -5.0 ms?".to_string(),
                                        CalibratedOverrideAction::NudgeBtOffset {
                                            bt_id: bt_id.clone(),
                                            delta_ms: -5.0,
                                        },
                                    ) {
                                        dirty = true;
                                    }
                                }
                                if action_button(ui, None, "Tight Match", true, ACCENT_CYAN, "Save calibrated Bluetooth offset") {
                                    self.dismissed_ear_guide = true;
                                    dirty = true;
                                    self.show_toast("Saved calibrated Bluetooth offset", false);
                                }
                            });
                        });
                }
            }

            // Progressive Disclosure: Manual Delay Trim
            ui.add_space(8.0);
            Frame::none()
                .fill(BG_CARD_LOW)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .inner_margin(Margin::symmetric(12.0, 8.0))
                .rounding(Rounding::same(9.0))
                .show(ui, |ui| {
                    let hdr_resp = ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Fine-tune delay manually (ms)")
                                .size(11.8)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let arrow = if self.show_manual_trim { "Hide" } else { "Expand" };
                            ui.label(RichText::new(arrow).size(11.0).color(ACCENT_CYAN));
                        });
                    })
                    .response
                    .interact(Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if hdr_resp.clicked() {
                        self.show_manual_trim = !self.show_manual_trim;
                    }
                    if self.show_manual_trim {
                        ui.add_space(8.0);
                        dirty |= self.render_per_channel_timing_rows(ui);
                    }
                });

            if !self.telemetry.sync_note.is_empty() {
                ui.add_space(8.0);
                ui.add(Label::new(RichText::new(&self.telemetry.sync_note).size(11.0).color(TEXT_MUTED)).wrap());
            }

            if self.settings.show_technical_details {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "BT Path Floor {:.1} ms  |  Master Queue {:.1} ms  |  ASRC Drift {:+.1} ppm",
                        self.telemetry.min_floor_delay_ms,
                        self.telemetry.buffer_fill_ms,
                        self.telemetry.drift_ppm,
                    ))
                    .size(10.5)
                    .family(FontFamily::Monospace)
                    .color(TEXT_DIM),
                );
            }
        });

        if dirty {
            self.commit_settings(true);
        }
    }

    fn render_per_channel_timing_rows(&mut self, ui: &mut Ui) -> bool {
        let mut dirty = false;
        let front_auto = (self.telemetry.applied_delay_front_ms - self.settings.external_delay_ms).max(0.0);
        let center_auto = (self.telemetry.applied_delay_center_ms - self.settings.laptop_delay_ms).max(0.0);
        let rear_auto = (self.telemetry.applied_delay_rear_ms - self.settings.rear_delay_ms).max(0.0);
        let woofer_auto = (self.telemetry.applied_delay_woofer_ms - self.settings.woofer_delay_ms).max(0.0);

        if !self.telemetry.active_external_id.is_empty() {
            let prev = self.settings.external_delay_ms;
            let mut tmp = prev;
            if sync_nudge_row(
                ui,
                "Front L/R",
                self.telemetry.applied_delay_front_ms,
                self.telemetry.path_latency_front_ms,
                &mut tmp,
                front_auto,
                ACCENT_CYAN,
                self.settings.show_technical_details,
            ) && (tmp - prev).abs() > 0.01
            {
                dirty |= self.try_or_confirm_calibrated(
                    "Front L/R Sync Delay",
                    format!("Change manual delay trim from {:+.1} ms to {:+.1} ms?", prev, tmp),
                    CalibratedOverrideAction::SetChannelDelayTrim {
                        channel: DelayTrimChannel::External,
                        next_ms: tmp,
                    },
                );
            }
            ui.add_space(5.0);
        }
        if !self.telemetry.active_center_id.is_empty() {
            let prev = self.settings.laptop_delay_ms;
            let mut tmp = prev;
            if sync_nudge_row(
                ui,
                "Center",
                self.telemetry.applied_delay_center_ms,
                self.telemetry.path_latency_center_ms,
                &mut tmp,
                center_auto,
                ACCENT_AMBER,
                self.settings.show_technical_details,
            ) && (tmp - prev).abs() > 0.01
            {
                dirty |= self.try_or_confirm_calibrated(
                    "Center Sync Delay",
                    format!("Change manual delay trim from {:+.1} ms to {:+.1} ms?", prev, tmp),
                    CalibratedOverrideAction::SetChannelDelayTrim {
                        channel: DelayTrimChannel::Center,
                        next_ms: tmp,
                    },
                );
            }
            ui.add_space(5.0);
        }
        if self.settings.enable_rear
            && (!self.telemetry.active_rear_id.is_empty() || !self.telemetry.active_rear_right_id.is_empty())
        {
            let prev = self.settings.rear_delay_ms;
            let mut tmp = prev;
            if sync_nudge_row(
                ui,
                "Rear",
                self.telemetry.applied_delay_rear_ms,
                self.telemetry.path_latency_rear_ms.max(self.telemetry.path_latency_rear_right_ms),
                &mut tmp,
                rear_auto,
                ACCENT_CYAN,
                self.settings.show_technical_details,
            ) && (tmp - prev).abs() > 0.01
            {
                dirty |= self.try_or_confirm_calibrated(
                    "Rear Sync Delay",
                    format!("Change manual delay trim from {:+.1} ms to {:+.1} ms?", prev, tmp),
                    CalibratedOverrideAction::SetChannelDelayTrim {
                        channel: DelayTrimChannel::Rear,
                        next_ms: tmp,
                    },
                );
            }
            ui.add_space(5.0);
        }
        if self.settings.enable_woofer && !self.telemetry.active_woofer_id.is_empty() {
            let prev = self.settings.woofer_delay_ms;
            let mut tmp = prev;
            if sync_nudge_row(
                ui,
                "Subwoofer",
                self.telemetry.applied_delay_woofer_ms,
                self.telemetry.path_latency_woofer_ms,
                &mut tmp,
                woofer_auto,
                ACCENT_CYAN,
                self.settings.show_technical_details,
            ) && (tmp - prev).abs() > 0.01
            {
                dirty |= self.try_or_confirm_calibrated(
                    "Subwoofer Sync Delay",
                    format!("Change manual delay trim from {:+.1} ms to {:+.1} ms?", prev, tmp),
                    CalibratedOverrideAction::SetChannelDelayTrim {
                        channel: DelayTrimChannel::Woofer,
                        next_ms: tmp,
                    },
                );
            }
        }
        let extra_spks = extra_active_speakers(&self.telemetry);
        for sp in extra_spks {
            ui.add_space(4.0);
            Frame::none()
                .fill(BG_WELL)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .inner_margin(Margin::symmetric(10.0, 6.0))
                .rounding(Rounding::same(8.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} · {}",
                                sp.role.short_label(),
                                short_device_label(&sp.device_name, "Extra Speaker")
                            ))
                            .size(12.0)
                            .strong()
                            .color(ACCENT_CYAN),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let detail = if self.settings.show_technical_details {
                                if sp.is_bluetooth {
                                    format!(
                                        "+{:.1} ms sync · path {:.1} ms · drift {:+.0} ppm",
                                        sp.applied_delay_ms, sp.path_latency_ms, sp.drift_ppm
                                    )
                                } else {
                                    format!(
                                        "+{:.1} ms sync · path {:.1} ms",
                                        sp.applied_delay_ms, sp.path_latency_ms
                                    )
                                }
                            } else {
                                format!("+{:.1} ms auto-synced", sp.applied_delay_ms)
                            };
                            ui.label(RichText::new(detail).size(11.0).color(TEXT_MUTED));
                        });
                    });
                });
        }
        dirty
    }

    fn render_media_helper_checkpoint(&mut self, ui: &mut Ui, file_path: &str) {
        Frame::none()
            .fill(Color32::from_rgb(28, 23, 19))
            .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.75)))
            .inner_margin(Margin::same(14.0))
            .rounding(Rounding::same(11.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    paint_icon(ui, VectorIcon::Info, Vec2::new(18.0, 18.0), ACCENT_AMBER);
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Media Helper Needed for Movie Files")
                                .size(13.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.add(
                            Label::new(
                                RichText::new(
                                    "Playing .mp4, .mkv, or 5.1 surround cinema files needs FFmpeg so multi-channel audio tracks can be decoded cleanly across your speakers. Live audio from browsers and apps already works without it.",
                                )
                                .size(12.0)
                                .color(TEXT_MUTED),
                            )
                            .wrap(),
                        );
                    });
                });

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if action_button(
                        ui,
                        Some(VectorIcon::Info),
                        if self.show_ffmpeg_help { "Hide Instructions" } else { "See How to Fix" },
                        self.show_ffmpeg_help,
                        ACCENT_AMBER,
                        "Show step-by-step instructions to install FFmpeg",
                    ) {
                        self.show_ffmpeg_help = !self.show_ffmpeg_help;
                    }
                    if action_button(
                        ui,
                        Some(VectorIcon::Refresh),
                        "Retry Check",
                        false,
                        ACCENT_CYAN,
                        "Re-scan your PC for ffmpeg.exe",
                    ) {
                        if refresh_ffmpeg_paths() {
                            self.show_ffmpeg_help = false;
                            if !file_path.is_empty() {
                                let ms = self.router.load_media(file_path);
                                if ms.loaded {
                                    self.show_toast("FFmpeg detected — media loaded!", false);
                                }
                            } else {
                                self.show_toast("FFmpeg media helper is now ready!", false);
                            }
                        } else {
                            self.show_toast("FFmpeg still not found on PATH or WinGet Packages", true);
                        }
                    }
                    if action_button(
                        ui,
                        Some(VectorIcon::Test),
                        "Use Built-in Test Tone",
                        false,
                        ACCENT_CYAN,
                        "Switch to Test & Sync to check your real speakers right away",
                    ) {
                        self.switch_tab(NavTab::TestSync, ui.ctx());
                    }
                });

                if self.show_ffmpeg_help {
                    ui.add_space(10.0);
                    Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(10.0))
                        .rounding(Rounding::same(8.0))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(
                                RichText::new("Quick Fix (choose either option):")
                                    .size(11.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("1. Open PowerShell and run:  winget install Gyan.FFmpeg")
                                    .size(11.5)
                                    .family(FontFamily::Monospace)
                                    .color(ACCENT_CYAN),
                            );
                            ui.label(
                                RichText::new("2. Or place ffmpeg.exe and ffprobe.exe in the same folder as CenterStageAudio.exe, then click Retry Check.")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });
                }
            });
    }

    fn select_latency_mode_guarded(&mut self, idx: usize) -> bool {
        let cur_idx = match self.settings.latency_mode.as_str() {
            "low" | "ultra" => 0,
            "smooth" | "safe" => 2,
            _ => 1,
        };
        if idx == cur_idx {
            return false;
        }
        let next = match idx {
            0 => "ultra",
            2 => "smooth",
            _ => "balanced",
        };
        self.try_or_confirm_calibrated(
            "Sync Buffer Preset",
            format!(
                "Change buffer preset from {} to {}?",
                latency_mode_name(&self.settings.latency_mode),
                latency_mode_name(next)
            ),
            CalibratedOverrideAction::SetLatencyMode(next.to_string()),
        )
    }

    fn request_unlock_all_calibrated(&mut self) {
        self.pending_action = Some(PendingReviewAction::OverrideCalibratedSetting {
            setting_label: "Calibrated 30s Test Settings".to_string(),
            change_desc: "Unlock calibrated Sync, Routing, Delays, and Subwoofer settings for manual editing?".to_string(),
            action: CalibratedOverrideAction::UnlockOnly,
        });
    }

    fn try_or_confirm_calibrated(
        &mut self,
        setting_label: &str,
        change_desc: String,
        action: CalibratedOverrideAction,
    ) -> bool {
        if !self.settings.test_calibration_locked {
            apply_calibrated_override_action(&mut self.settings, action, false);
            return true;
        }
        self.pending_action = Some(PendingReviewAction::OverrideCalibratedSetting {
            setting_label: setting_label.to_string(),
            change_desc,
            action,
        });
        false
    }

    fn render_pending_action_modal(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_action.clone() else {
            return;
        };
        let (title, summary, sub_detail, approve_lbl, cancel_lbl, accent, is_lock_warn) = match &pending {
            PendingReviewAction::SwapFrontCenter => (
                "Confirm Speaker Role Swap",
                format!(
                    "Swap Front L/R ({}) and Center ({}) outputs?",
                    short_device_label(&self.telemetry.external_device_name, "Front L/R"),
                    short_device_label(&self.telemetry.center_device_name, "Center"),
                ),
                None,
                "Approve Swap",
                "Cancel",
                ACCENT_CYAN,
                false,
            ),
            PendingReviewAction::ApplyRoutingPreset(preset) => (
                "Confirm Channel Routing Change",
                format!(
                    "Apply \"{}\" speaker routing across your connected outputs?",
                    preset.label()
                ),
                None,
                "Approve",
                "Cancel",
                ACCENT_AMBER,
                false,
            ),
            PendingReviewAction::OverrideCalibratedSetting {
                setting_label,
                change_desc,
                ..
            } => (
                "Calibrated Setting Locked",
                format!(
                    "If you change {setting_label}, it may affect your sound sync, channel separation, or listening experience."
                ),
                Some(format!(
                    "Locked by 30s Test calibration  ·  Requested: {change_desc}"
                )),
                "Change Anyway",
                "Keep Tested Value",
                ACCENT_AMBER,
                true,
            ),
            PendingReviewAction::ResetDefaults => (
                "Confirm Reset to Defaults",
                "Restore speaker volumes, clarity EQ, sync delays (0.0 ms), and routing matrix to clean factory defaults?".to_string(),
                None,
                "Approve Reset",
                "Cancel",
                STATUS_RED,
                false,
            ),
        };

        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("pending_review_scrim"))
            .fixed_pos(screen.min)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(screen, Rounding::ZERO, Color32::from_black_alpha(165));
                if resp.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.pending_action = None;
                }
            });

        egui::Area::new(Id::new("pending_review_modal"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::none()
                    .fill(Color32::from_rgb(24, 20, 17))
                    .stroke(Stroke::new(1.5_f32, accent.linear_multiply(0.88)))
                    .inner_margin(Margin::same(22.0))
                    .rounding(Rounding::same(14.0))
                    .shadow(Shadow {
                        offset: [0.0, 10.0].into(),
                        blur: 28.0,
                        spread: 2.0,
                        color: Color32::from_black_alpha(170),
                    })
                    .show(ui, |ui| {
                        ui.set_width(470.0_f32.min((screen.width() - 40.0).max(280.0)));
                        ui.horizontal(|ui| {
                            paint_icon(
                                ui,
                                if is_lock_warn || matches!(pending, PendingReviewAction::ResetDefaults) {
                                    VectorIcon::Warning
                                } else {
                                    VectorIcon::Info
                                },
                                Vec2::new(20.0, 20.0),
                                accent,
                            );
                            ui.add_space(8.0);
                            ui.label(RichText::new(title).size(15.5).strong().color(TEXT_PRIMARY));
                        });
                        ui.add_space(10.0);
                        ui.add(Label::new(RichText::new(summary).size(13.0).color(TEXT_PRIMARY)).wrap());
                        if let Some(detail) = sub_detail {
                            ui.add_space(10.0);
                            Frame::none()
                                .fill(BG_WELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                .inner_margin(Margin::symmetric(12.0, 8.0))
                                .rounding(Rounding::same(8.0))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.add(Label::new(RichText::new(detail).size(11.6).color(TEXT_MUTED)).wrap());
                                });
                        }
                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            if !is_lock_warn {
                                if action_button(
                                    ui,
                                    None,
                                    "Edit / Adjust",
                                    false,
                                    TEXT_MUTED,
                                    "Open Speakers & Sync to adjust device roles manually",
                                ) {
                                    self.pending_action = None;
                                    self.show_advanced = true;
                                    self.switch_tab(NavTab::SpeakersSync, ctx);
                                }
                            } else {
                                ui.label(
                                    RichText::new("Run 30s Test anytime to re-calibrate & lock.")
                                        .size(11.0)
                                        .color(TEXT_DIM),
                                );
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if primary_button(ui, None, approve_lbl, accent) {
                                    self.pending_action = None;
                                    match pending {
                                        PendingReviewAction::SwapFrontCenter => {
                                            std::mem::swap(
                                                &mut self.settings.external_device_id,
                                                &mut self.settings.center_device_id,
                                            );
                                            self.commit_settings(true);
                                            self.show_toast("Swapped Front and Center speaker roles", false);
                                        }
                                        PendingReviewAction::ApplyRoutingPreset(choice) => {
                                            apply_routing_preset_to_settings(&mut self.settings, choice);
                                            self.show_toast(format!("Applied {} routing", choice.label()), false);
                                            self.commit_settings(true);
                                        }
                                        PendingReviewAction::OverrideCalibratedSetting {
                                            setting_label,
                                            action,
                                            ..
                                        } => {
                                            apply_calibrated_override_action(&mut self.settings, action, true);
                                            self.commit_settings(true);
                                            self.show_toast(
                                                format!("Unlocked & updated {setting_label} — run 30s Test anytime to re-lock"),
                                                false,
                                            );
                                        }
                                        PendingReviewAction::ResetDefaults => {
                                            self.settings = self.store.reset_defaults();
                                            self.router.update_settings(self.settings.clone());
                                            self.save_dirty_at = None;
                                            self.save_status = "All changes saved".to_string();
                                            self.show_toast("Restored clean defaults (0.0 ms delays)", false);
                                        }
                                    }
                                }
                                ui.add_space(8.0);
                                if action_button(ui, None, cancel_lbl, false, TEXT_PRIMARY, "Keep current setting unchanged") {
                                    self.pending_action = None;
                                }
                            });
                        });
                    });
            });
    }

    fn render_welcome_onboarding_screen(&mut self, ctx: &egui::Context) {
        let reduced = self.device_setup.reduced_motion;
        let (alpha, y_slide) = if reduced {
            (1.0_f32, 0.0_f32)
        } else {
            let raw = (self.onboarding_opened_at.elapsed().as_secs_f32() / 0.28).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - raw).powi(3);
            (ease, (1.0 - ease) * 10.0)
        };

        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(28.0, 18.0)))
            .show(ctx, |ui| {
                let r = ui.max_rect();
                paint_ambient_silk_waves(ui.painter_at(r), r, true);
                paint_ambient_silk_waves(ui.painter_at(r), r, false);
                let avail = ui.available_size();
                let container_w = avail.x.min(1060.0).max(360.0);
                let top_pad = ((avail.y - 525.0) * 0.36).max(6.0);
                ui.horizontal(|ui| {
                    let side_pad = ((avail.x - container_w) * 0.5).max(0.0);
                    if side_pad > 0.0 {
                        ui.add_space(side_pad);
                    }
                    ui.allocate_ui_with_layout(
                        Vec2::new(container_w, avail.y),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.add_space(top_pad + y_slide);
                            ui.multiply_opacity(alpha);
                            self.render_first_time_instruction_card(ui);
                        },
                    );
                });
            });
    }

    fn render_first_time_instruction_card(&mut self, ui: &mut Ui) {
        let conn_count = connected_physical_count(&self.telemetry, &self.settings);
        let render_cnt = self.devices.iter().filter(|d| d.flow == "render").count();
        let avail_w = ui.available_width().max(360.0);

        // 1. Centered Top Stepper Bar: [01] Choose Speakers -- [02] Adaptive Test & Sync -- [03] Open Mixer
        let (step_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, 42.0), Sense::hover());
        {
            let p = ui.painter();
            let steps = [
                ("01", "Choose Speakers", true),
                ("02", "Adaptive Test & Sync", false),
                ("03", "Open Mixer", false),
            ];
            let badge_w = 26.0_f32;
            let badge_h = 20.0_f32;
            let badge_gap = 8.0_f32;
            let conn_gap = 12.0_f32;
            let conn_w = 36.0_f32;

            let mut item_widths = [0.0_f32; 3];
            let mut total_w = 0.0_f32;
            let mut galleys = Vec::with_capacity(3);
            for (i, &(num, lbl, active)) in steps.iter().enumerate() {
                let _ = num;
                let col = if active { TEXT_PRIMARY } else { TEXT_DIM };
                let g = p.layout_no_wrap(lbl.to_string(), FontId::proportional(12.2), col);
                item_widths[i] = badge_w + badge_gap + g.size().x;
                total_w += item_widths[i];
                if i < 2 {
                    total_w += conn_gap * 2.0 + conn_w;
                }
                galleys.push(g);
            }

            let mut cx = step_rect.center().x - total_w * 0.5;
            let row_y = step_rect.center().y - 4.0;
            let sep_y = step_rect.bottom();

            // Full-width base divider hairline at bottom of stepper row
            p.line_segment(
                [Pos2::new(step_rect.left(), sep_y), Pos2::new(step_rect.right(), sep_y)],
                Stroke::new(1.0_f32, BORDER_LINE.linear_multiply(0.75)),
            );

            for (i, (num, _, active)) in steps.iter().enumerate() {
                let pill_bg = if *active { ACCENT_AMBER } else { BG_CONTROL };
                let pill_fg = if *active { ON_PRIMARY } else { TEXT_MUTED };
                let badge_r = Rect::from_min_size(
                    Pos2::new(cx, row_y - badge_h * 0.5),
                    Vec2::new(badge_w, badge_h),
                );
                p.rect_filled(badge_r, Rounding::same(5.0), pill_bg);
                p.rect_stroke(
                    badge_r,
                    Rounding::same(5.0),
                    Stroke::new(1.0_f32, if *active { ACCENT_AMBER } else { BORDER_LINE }),
                );
                p.text(
                    badge_r.center(),
                    Align2::CENTER_CENTER,
                    *num,
                    FontId::proportional(10.8),
                    pill_fg,
                );

                let lbl_x = badge_r.right() + badge_gap;
                let g = galleys[i].clone();
                let lbl_y = row_y - g.size().y * 0.5;
                let item_right = lbl_x + g.size().x;
                p.galley(
                    Pos2::new(lbl_x, lbl_y),
                    g,
                    if *active { TEXT_PRIMARY } else { TEXT_DIM },
                );

                if *active {
                    // Active gold underline sits cleanly flush on the bottom separator line
                    p.line_segment(
                        [Pos2::new(cx - 4.0, sep_y), Pos2::new(item_right + 6.0, sep_y)],
                        Stroke::new(2.5_f32, ACCENT_AMBER),
                    );
                }

                cx = item_right;
                if i < 2 {
                    let l_start = cx + conn_gap;
                    let l_end = l_start + conn_w;
                    p.line_segment(
                        [Pos2::new(l_start, row_y), Pos2::new(l_end, row_y)],
                        Stroke::new(1.0_f32, BORDER_LINE),
                    );
                    cx = l_end + conn_gap;
                }
            }
        }
        ui.add_space(20.0);

        // 2. Hero Header: Local Brand Tile + Title & Live Speaker Count
        ui.horizontal(|ui| {
            let t_now = ui.ctx().input(|i| i.time) as f32;
            crate::brand_icon::paint_studio_brand_mark(
                ui,
                "onboard_instr_logo",
                Vec2::new(50.0, 50.0),
                false,
                t_now,
                self.device_setup.reduced_motion,
            );
            ui.add_space(14.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.label(
                    RichText::new("Welcome to CenterStage Audio")
                        .size(22.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                let sub = if conn_count > 0 {
                    format!(
                        "Detected {} active speaker output{} on your PC. Follow these 3 quick steps to calibrate and unlock the Mixer:",
                        conn_count,
                        if conn_count == 1 { "" } else { "s" }
                    )
                } else if render_cnt > 0 {
                    format!(
                        "Found {} Windows audio device{}. Follow these 3 quick steps to set up and test your speakers:",
                        render_cnt,
                        if render_cnt == 1 { "" } else { "s" }
                    )
                } else {
                    "Plug in wired headphones, turn on Bluetooth speakers, or continue to choose your laptop speakers:".to_string()
                };
                ui.add(Label::new(RichText::new(sub).size(12.8).color(TEXT_MUTED)).wrap());
            });
        });

        ui.add_space(24.0);

        // 3. Three Vertical Cards with Centered Custom Illustrations + Arrow Connectors
        let gap_w = 26.0_f32;
        let card_w = ((avail_w - gap_w * 2.0) / 3.0).max(190.0);
        let card_h = 286.0_f32;
        let step_cards = [
            (
                1u8,
                "STEP 1",
                "Choose Speakers & Layout",
                "Pick Combine All (Mono), Stereo (L/R), 5.1, or 7.1 and assign your laptop, wired, Bluetooth, and subwoofer speakers.",
            ),
            (
                2u8,
                "STEP 2",
                "Adaptive Test & Sync",
                "Tests each active channel and locks Bluetooth timing within ±2 ms (finishes quickly on 2 speakers or takes up to ~45s for 5.1/7.1 multi-BT).",
            ),
            (
                3u8,
                "STEP 3",
                "Click Next: Open Mixer",
                "When testing completes, click Next: Open Mixer -> to reveal the live stage Mixer, Cinema 5.1 surround player, Dialogue EQ, and Settings.",
            ),
        ];

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (idx, &(kind, badge, title, desc)) in step_cards.iter().enumerate() {
                ui.allocate_ui_with_layout(
                    Vec2::new(card_w, card_h),
                    Layout::top_down(Align::Center),
                    |ui| {
                        Frame::none()
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                            .inner_margin(Margin::symmetric(20.0, 22.0))
                            .rounding(Rounding::same(13.0))
                            .show(ui, |ui| {
                                ui.set_min_width(card_w - 42.0);
                                ui.set_min_height(card_h - 46.0);
                                ui.vertical_centered(|ui| {
                                    // Centered Amber STEP Pill
                                    Frame::none()
                                        .fill(ACCENT_AMBER)
                                        .inner_margin(Margin::symmetric(10.0, 3.0))
                                        .rounding(Rounding::same(5.0))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(badge)
                                                    .size(10.5)
                                                    .strong()
                                                    .color(ON_PRIMARY),
                                            );
                                        });
                                    ui.add_space(18.0);

                                    // Crisp Vector Artwork Canvas matching Reference Image 1
                                    let (art_r, _) = ui.allocate_exact_size(Vec2::new(92.0, 74.0), Sense::hover());
                                    paint_instruction_step_artwork(ui.painter(), art_r, kind);

                                    ui.add_space(16.0);
                                    ui.label(
                                        RichText::new(title)
                                            .size(15.2)
                                            .strong()
                                            .color(TEXT_PRIMARY),
                                    );
                                    ui.add_space(8.0);
                                    let desc_w = (card_w - 44.0).max(120.0);
                                    let galley = ui.painter().layout(
                                        desc.to_string(),
                                        FontId::proportional(11.6),
                                        TEXT_MUTED,
                                        desc_w,
                                    );
                                    let (g_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(desc_w, galley.size().y.max(44.0)),
                                        Sense::hover(),
                                    );
                                    let gx = g_rect.center().x - galley.size().x * 0.5;
                                    ui.painter().galley(Pos2::new(gx.max(g_rect.left()), g_rect.top()), galley, TEXT_MUTED);
                                });
                            });
                    },
                );
                if idx < 2 {
                    let (ar, _) = ui.allocate_exact_size(Vec2::new(gap_w, card_h), Sense::hover());
                    let ac = ar.center();
                    let p = ui.painter();
                    let arrow_col = TEXT_MUTED.linear_multiply(0.75);
                    p.line_segment(
                        [Pos2::new(ac.x - 6.0, ac.y), Pos2::new(ac.x + 5.0, ac.y)],
                        Stroke::new(1.4_f32, arrow_col),
                    );
                    p.line_segment(
                        [Pos2::new(ac.x + 1.5, ac.y - 4.0), Pos2::new(ac.x + 5.5, ac.y)],
                        Stroke::new(1.4_f32, arrow_col),
                    );
                    p.line_segment(
                        [Pos2::new(ac.x + 1.5, ac.y + 4.0), Pos2::new(ac.x + 5.5, ac.y)],
                        Stroke::new(1.4_f32, arrow_col),
                    );
                }
            }
        });

        ui.add_space(26.0);
        let (sep2, _) = ui.allocate_exact_size(Vec2::new(avail_w, 1.0), Sense::hover());
        ui.painter().line_segment(
            [Pos2::new(sep2.left(), sep2.center().y), Pos2::new(sep2.right(), sep2.center().y)],
            Stroke::new(1.0_f32, BORDER_LINE.linear_multiply(0.6)),
        );
        ui.add_space(16.0);

        // 4. Clean Airy Footer Row: Info Note Left + Skip & Warm Gold CTA Right
        ui.horizontal(|ui| {
            let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
            draw_vector_icon(ui.painter(), VectorIcon::Info, ir, TEXT_MUTED);
            ui.add_space(4.0);
            ui.add(
                Label::new(
                    RichText::new("Zero Windows drivers required for normal mode. Everything saves automatically.")
                        .size(11.8)
                        .color(TEXT_MUTED),
                )
                .wrap(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let ctx = ui.ctx().clone();
                let go_btn = egui::Button::new(
                    RichText::new("Continue: Choose Speakers ->")
                        .size(12.6)
                        .strong()
                        .color(ON_PRIMARY),
                )
                .fill(ACCENT_AMBER)
                .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
                .rounding(Rounding::same(9.0))
                .min_size(Vec2::new(0.0, 36.0));
                if ui.add(go_btn).clicked() {
                    self.show_welcome_onboarding = false;
                    self.settings.seen_instruction_screen = true;
                    self.commit_settings(true);
                    self.devices = self.router.cached_devices();
                    self.router.refresh_devices_async();
                    self.profile_picker.open(&self.settings, &self.devices);
                }

                let skip_btn = egui::Button::new(
                    RichText::new("Skip to Mixer")
                        .size(12.4)
                        .strong()
                        .color(TEXT_PRIMARY),
                )
                .fill(BG_CONTROL)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .rounding(Rounding::same(9.0))
                .min_size(Vec2::new(0.0, 36.0));
                if ui.add(skip_btn).clicked() {
                    self.show_welcome_onboarding = false;
                    self.profile_picker.visible = false;
                    self.settings.seen_instruction_screen = true;
                    self.settings.device_configured = true;
                    self.commit_settings(true);
                    self.main_transition_start = Some(Instant::now());
                    self.switch_tab(NavTab::Listen, &ctx);
                }
            });
        });
    }

    fn render_focused_test_header(&mut self, ui: &mut Ui) {
        let bar_rect = ui.max_rect();
        paint_ambient_silk_waves(ui.painter_at(bar_rect), bar_rect, false);

        ui.horizontal(|ui| {
            let active_sig = self.telemetry.running && self.telemetry.signal_detected;
            let t_now = ui.ctx().input(|i| i.time) as f32;
            crate::brand_icon::paint_studio_brand_mark(
                ui,
                "focused_test_hdr_logo",
                Vec2::new(26.0, 26.0),
                active_sig,
                t_now,
                self.device_setup.reduced_motion,
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("CenterStage Audio")
                    .size(15.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(8.0);
            Frame::none()
                .fill(BG_CARD_LOW)
                .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.60)))
                .inner_margin(Margin::symmetric(10.0, 4.0))
                .rounding(Rounding::same(99.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(if self.test30_status.running {
                            "Testing & Auto-Sync In Progress"
                        } else {
                            "Speaker Test Results"
                        })
                        .size(11.3)
                        .strong()
                        .color(ACCENT_AMBER),
                    );
                });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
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
                    "Mute or unmute all speakers",
                ) {
                    self.router.set_master_mute(!self.master_mute);
                }

                let mut m_pct = (self.settings.master_volume.clamp(0.0, 1.0) * 100.0) as f32;
                let (kv_chg, kv_stop) = master_volume_knob(ui, &mut m_pct, self.master_mute);
                if kv_chg {
                    self.settings.master_volume = (m_pct / 100.0) as f64;
                    self.commit_settings(false);
                }
                if kv_stop {
                    self.commit_settings(true);
                }

                let conn_count = connected_physical_count(&self.telemetry, &self.settings);
                Frame::none()
                    .fill(BG_CARD_LOW)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::symmetric(11.0, 5.0))
                    .rounding(Rounding::same(99.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("{conn_count} active"))
                                    .size(11.5)
                                    .family(FontFamily::Monospace)
                                    .color(TEXT_PRIMARY),
                            );
                            let (dot_r, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter().circle_filled(
                                dot_r.center(),
                                3.8_f32,
                                if conn_count > 0 { STATUS_SUCCESS } else { TEXT_DIM },
                            );
                        });
                    });
            });
        });
    }

    fn render_focused_testing_view(&mut self, ui: &mut Ui) {
        let avail_w = ui.available_width();
        let container_w = avail_w.min(1040.0).max(360.0);
        let side_pad = ((avail_w - container_w) * 0.5).max(0.0);

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if side_pad > 0.0 {
                ui.add_space(side_pad);
            }
            ui.allocate_ui_with_layout(
                Vec2::new(container_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_min_width(container_w);
                    if !self.test30_status.running {
                        self.render_system_audio_monitor_strip(ui);
                        ui.add_space(10.0);
                    }
                    self.render_30s_test_card(ui);

                    // Show Quick Speaker Pads & "Next: Open Mixer ->" when 30s Test is idle/done (hidden while testing runs)
                    if !self.test30_status.running {
                        ui.add_space(10.0);
                        self.render_room_speaker_test_grid(ui);
                        ui.add_space(12.0);
                        let msg = if self.test30_status.completed {
                            "Testing finished! Click Next: Open Mixer to reveal all mixer, Cinema 5.1, EQ, and Settings controls."
                        } else if self.test30_status.cancelled {
                            "Test stopped. Re-run the test or click Next: Open Mixer to reveal all controls."
                        } else {
                            "Run the Adaptive Test above (or tune BT offsets live with Sync Clap) then click Next: Open Mixer."
                        };
                        Frame::none()
                            .fill(BG_CARD_LOW)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if self.test30_status.completed {
                                    STATUS_SUCCESS.linear_multiply(0.55)
                                } else {
                                    BORDER_LINE
                                },
                            ))
                            .inner_margin(Margin::symmetric(16.0, 12.0))
                            .rounding(Rounding::same(11.0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.add(
                                        Label::new(
                                            RichText::new(msg)
                                                .size(12.2)
                                                .color(if self.test30_status.completed {
                                                    STATUS_SUCCESS
                                                } else {
                                                    TEXT_PRIMARY
                                                }),
                                        )
                                        .wrap(),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if primary_button(
                                            ui,
                                            Some(VectorIcon::Listen),
                                            "Next: Open Mixer ->",
                                            ACCENT_CYAN,
                                        ) {
                                            self.focused_test_flow = false;
                                            self.switch_tab(NavTab::Listen, ui.ctx());
                                        }
                                        if action_button(
                                            ui,
                                            Some(VectorIcon::Refresh),
                                            "Run Test Again",
                                            false,
                                            ACCENT_AMBER,
                                            "Run another 30-second frequency & latency sweep",
                                        ) {
                                            self.focused_test_flow = true;
                                            self.active_test_channel = "none".to_string();
                                            self.router.set_tester(false, "none", 0.0, self.tester_vol);
                                            self.router.start_30s_test();
                                            self.test30_status = self.router.get_30s_test_status();
                                        }
                                        if action_button(
                                            ui,
                                            Some(VectorIcon::Speakers),
                                            "<- Choose Speakers",
                                            false,
                                            TEXT_MUTED,
                                            "Go back and change speaker profile or channel layout",
                                        ) {
                                            self.focused_test_flow = false;
                                            self.devices = self.router.cached_devices();
                                            self.router.refresh_devices_async();
                                            self.profile_picker.open(&self.settings, &self.devices);
                                        }
                                    });
                                });
                            });
                    }
                },
            );
        });
    }

    fn render_starter_cards_panel(&mut self, ui: &mut Ui, is_full_onboarding: bool) {
        let render_cnt = self.devices.iter().filter(|d| d.flow == "render").count();
        let conn_count = connected_physical_count(&self.telemetry, &self.settings);

        Frame::none()
            .fill(Color32::from_rgb(24, 21, 18))
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::same(if is_full_onboarding { 24.0 } else { 14.0 }))
            .rounding(Rounding::same(14.0))
            .shadow(Shadow {
                offset: Vec2::new(0.0, 10.0),
                blur: 24.0,
                spread: 0.0,
                color: Color32::from_black_alpha(95),
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let t_now = ui.ctx().input(|i| i.time) as f32;
                    crate::brand_icon::paint_brand_logo(
                        ui,
                        "onboard_logo",
                        Vec2::new(26.0, 26.0),
                        false,
                        t_now,
                        self.device_setup.reduced_motion,
                    );
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Let's tune your real speakers in seconds")
                                .size(if is_full_onboarding { 20.0 } else { 15.5 })
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        let sub = if conn_count > 0 {
                            format!(
                                "Detected {} active audio output{} on your PC. Choose how you'd like to start:",
                                conn_count,
                                if conn_count == 1 { "" } else { "s" }
                            )
                        } else if render_cnt > 0 {
                            format!(
                                "Found {} Windows audio device{}. Let's verify your speakers or start listening right away:",
                                render_cnt,
                                if render_cnt == 1 { "" } else { "s" }
                            )
                        } else {
                            "No speakers detected yet — connect headphones or Bluetooth audio, or explore a starter option below:".to_string()
                        };
                        ui.add(Label::new(RichText::new(sub).size(12.5).color(TEXT_MUTED)).wrap());
                    });
                });

                ui.add_space(if is_full_onboarding { 18.0 } else { 12.0 });

                let ctx = ui.ctx().clone();
                ui.columns(3, |cols| {
                    if onboarding_starter_card(
                        &mut cols[0],
                        "starter_setup",
                        VectorIcon::Speakers,
                        "1. Set Up My Speakers",
                        "Scan your PC, wired headphones, and Bluetooth speakers cleanly before starting.",
                        "Open Configure Device",
                        ACCENT_CYAN,
                    ) {
                        self.show_welcome_onboarding = false;
                        self.devices = self.router.cached_devices();
                        self.router.refresh_devices_async();
                        self.device_setup.open_reconfigure(&self.settings, &self.devices);
                    }

                    if onboarding_starter_card(
                        &mut cols[1],
                        "starter_dialogue",
                        VectorIcon::Listen,
                        "2. Make Dialogue Clearer",
                        "Focus voices cleanly onto your center speaker while keeping music wide on Front L/R.",
                        "Open Listen Console",
                        ACCENT_AMBER,
                    ) {
                        self.show_welcome_onboarding = false;
                        self.settings.device_configured = true;
                        self.settings.center_focus = 0.70;
                        self.settings.laptop_eq.enabled = true;
                        self.commit_settings(true);
                        self.main_transition_start = Some(Instant::now());
                        self.switch_tab(NavTab::Listen, &ctx);
                    }

                    if onboarding_starter_card(
                        &mut cols[2],
                        "starter_test",
                        VectorIcon::Test,
                        "3. Test & Sync Audio",
                        "Play real speaker test chimes and align timing across your connected outputs.",
                        "Open Test & Sync",
                        STATUS_SUCCESS,
                    ) {
                        self.show_welcome_onboarding = false;
                        self.settings.device_configured = true;
                        self.commit_settings(true);
                        self.main_transition_start = Some(Instant::now());
                        self.switch_tab(NavTab::TestSync, &ctx);
                    }
                });
            });
    }

    fn render_footer(&mut self, ui: &mut Ui) {
        Frame::none()
            .fill(BG_CARD_LOW)
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(16.0, 8.0))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let saved_col = if self.save_status == "All changes saved" {
                        ACCENT_CYAN
                    } else {
                        ACCENT_AMBER
                    };
                    paint_icon(ui, VectorIcon::Check, Vec2::new(14.0, 14.0), saved_col);
                    ui.add_space(2.0);
                    ui.label(RichText::new(&self.save_status).size(11.5).color(TEXT_PRIMARY));

                    if !self.device_setup.laptop.manufacturer.is_empty()
                        || !self.device_setup.laptop.os_name.is_empty()
                    {
                        ui.label(RichText::new("|").size(11.5).color(TEXT_DIM));
                        let sys_str = if self.device_setup.laptop.manufacturer.is_empty() {
                            self.device_setup.laptop.os_name.clone()
                        } else {
                            format!(
                                "{} · {}",
                                self.device_setup.laptop.manufacturer,
                                self.device_setup.laptop.os_name
                            )
                        };
                        ui.label(RichText::new(sys_str).size(11.5).color(TEXT_MUTED));
                    }
                    ui.add_space(4.0);

                    if info_icon_button(ui, self.show_about, "About CenterStage Audio & settings file location") {
                        self.show_about = !self.show_about;
                    }
                    if self.show_about {
                        let info_txt = if self.settings.show_technical_details {
                            format!(
                                "Saved in {} | 100% Native Rust | User-mode WASAPI audio routing",
                                self.store.file_path_str()
                            )
                        } else {
                            "Settings saved automatically on your PC.".to_string()
                        };
                        ui.label(RichText::new(info_txt).size(11.0).color(TEXT_MUTED));
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Reset Defaults",
                            matches!(self.pending_action, Some(PendingReviewAction::ResetDefaults)),
                            ACCENT_AMBER,
                            "Review and restore all audio tuning back to clean defaults",
                        ) {
                            self.pending_action = Some(PendingReviewAction::ResetDefaults);
                        }

                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Reconfigure Speakers",
                            false,
                            ACCENT_CYAN,
                            "Return to Step 1 (Connect & Assign Speakers)",
                        ) {
                            self.active_test_channel = "none".to_string();
                            self.router.set_tester(false, "none", 0.0, self.tester_vol);
                            self.devices = self.router.cached_devices();
                            self.router.refresh_devices_async();
                            self.device_setup.open_reconfigure(&self.settings, &self.devices);
                        }

                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::User),
                            &format!("Profile: {}", self.settings.layout_profile.short_label()),
                            false,
                            ACCENT_AMBER,
                            "Switch between Auto, Combine All (Mono), Stereo 2.0, 5.1, 7.1, or Custom speaker layouts",
                        ) {
                            self.active_test_channel = "none".to_string();
                            self.router.set_tester(false, "none", 0.0, self.tester_vol);
                            self.devices = self.router.cached_devices();
                            self.router.refresh_devices_async();
                            self.profile_picker.open(&self.settings, &self.devices);
                        }

                        if pill_chrome_button(
                            ui,
                            Some(VectorIcon::Gear),
                            if self.settings.show_technical_details {
                                "Hide Technical"
                            } else {
                                "Technical Details"
                            },
                            self.settings.show_technical_details,
                            ACCENT_CYAN,
                            "Show or hide engineering telemetry (Buffer, Drift ppm, Sample Rate, Matrix)",
                        ) {
                            self.settings.show_technical_details = !self.settings.show_technical_details;
                            self.commit_settings(true);
                        }
                    });
                });
            });
    }
}

impl eframe::App for CenterStageApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_async();
        self.poll_hotkey_recorder(ctx);
        if !self.recording_overlay_hotkey
            && !self.device_setup.visible
            && !self.profile_picker.visible
            && !self.show_welcome_onboarding
        {
            self.handle_shortcuts(ctx);
        }

        let main_animating = !self.device_setup.visible
            && !self.device_setup.reduced_motion
            && (self
                .main_transition_start
                .map_or(false, |t| t.elapsed() < Duration::from_millis(260))
                || (self.active_tab == NavTab::Listen && self.telemetry.signal_detected)
                || (self.active_tab == NavTab::TestSync && self.active_test_channel != "none")
                || self.telemetry.auto_sync.running
                || self.test30_status.running);
        let onboarding_animating = self.show_welcome_onboarding
            && !self.device_setup.reduced_motion
            && self.onboarding_opened_at.elapsed() < Duration::from_millis(320);
        let setup_animating = self.device_setup.visible && self.device_setup.is_animating();
        let repaint_ms = if (self.active_tab == NavTab::RoutingMedia && self.telemetry.media.playing)
            || setup_animating
            || onboarding_animating
            || main_animating
        {
            33
        } else {
            160
        };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));

        if self.device_setup.visible {
            let setup_act = self.device_setup.render(
                ctx,
                &self.settings,
                &self.telemetry.warning,
                &self.telemetry.adapter_blocked_bt_ids,
            );
            let want_test_tab = matches!(setup_act, SetupAction::SaveAndGoToTestSync);
            match setup_act {
                SetupAction::PlayDeviceTone(dev_id, role) => {
                    self.router.set_solo_device_test(true, &dev_id, role, 0.55);
                }
                SetupAction::StopTone => {
                    self.stop_setup_test_tone();
                }
                SetupAction::SaveAndContinue | SetupAction::SaveAndGoToTestSync => {
                    let goto_test_sync = matches!(self.active_tab, NavTab::TestSync)
                        || matches!(
                            self.device_setup.visible,
                            true
                        );
                    let _ = goto_test_sync;
                    self.router.set_solo_device_test(false, "", SpeakerRole::FrontLR, 0.0);
                    self.router.set_tester(false, "none", 0.0, self.tester_vol);
                    self.settings.device_configured = true;
                    self.settings.seen_instruction_screen = true;
                    self.show_welcome_onboarding = false;
                    self.settings.laptop_manufacturer =
                        self.device_setup.laptop.manufacturer.clone();
                    self.settings.laptop_os_info =
                        self.device_setup.laptop.os_version.clone();

                    // Save Built-in Laptop Speaker toggle, role (respecting Advanced lock), mute & gain
                    self.settings.enable_laptop_speaker = self.device_setup.laptop_speaker_enabled;
                    self.settings.laptop_speaker_role = if self.settings.laptop_role_unlocked {
                        self.device_setup.laptop_speaker_role
                    } else {
                        SpeakerRole::Center
                    };
                    self.settings.mute_laptop = self.device_setup.laptop_speaker_muted;
                    self.settings.center_gain_db = self.device_setup.laptop_speaker_gain_db;
                    self.settings.device_gains_db = self.device_setup.device_gains_db.clone();
                    if let Some(ref lap) = self.device_setup.builtin_laptop {
                        persist_device_gain_in_map(
                            &mut self.settings.device_gains_db,
                            &lap.device_id,
                            self.device_setup.laptop_speaker_gain_db,
                        );
                    }

                    let picks = self.device_setup.build_configured_picks();
                    if picks.iter().filter(|p| p.is_bluetooth).count() > 1 {
                        self.settings.allow_multi_bt = true;
                        self.adv_draft_multi_bt = true;
                    }
                    self.settings.configured_speakers = picks.clone();

                    // Restore per-device saved gains onto matching role gains cleanly
                    let split_fr = picks.iter().any(|p| p.role == SpeakerRole::FrontLeft)
                        && picks.iter().any(|p| p.role == SpeakerRole::FrontRight);
                    for p in &picks {
                        if let Some(saved_db) = lookup_saved_device_gain(&self.settings.device_gains_db, &p.device_id) {
                            match p.role {
                                SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::MonoAll | SpeakerRole::MirrorAll => {
                                    self.settings.external_gain_db = saved_db;
                                }
                                SpeakerRole::FrontRight => {
                                    if split_fr {
                                        self.settings.front_right_gain_db = saved_db;
                                    } else {
                                        self.settings.external_gain_db = saved_db;
                                    }
                                }
                                SpeakerRole::Center => self.settings.center_gain_db = saved_db,
                                SpeakerRole::SideLeft | SpeakerRole::RearLeft => self.settings.rear_gain_db = saved_db,
                                SpeakerRole::SideRight | SpeakerRole::RearRight => self.settings.rear_right_gain_db = saved_db,
                                SpeakerRole::Subwoofer => self.settings.woofer_gain_db = saved_db,
                            }
                        }
                    }

                    // Sync legacy summary & channel IDs consistently with multi-select picks
                    let first_wired = picks.iter().find(|p| !p.is_bluetooth);
                    if let Some(w) = first_wired {
                        self.settings.selected_wired_output_id = w.device_id.clone();
                        self.settings.selected_wired_output_name = w.device_name.clone();
                    } else {
                        self.settings.selected_wired_output_id.clear();
                        self.settings.selected_wired_output_name.clear();
                    }
                    self.settings.selected_bluetooth_device = picks
                        .iter()
                        .find(|p| p.is_bluetooth)
                        .map(|p| p.device_name.clone())
                        .unwrap_or_default();

                    let pick_id_for = |role: SpeakerRole| -> Option<String> {
                        picks
                            .iter()
                            .find(|p| p.role == role && !p.device_id.is_empty())
                            .map(|p| p.device_id.clone())
                    };
                    if !picks.is_empty() {
                        self.settings.external_device_id = pick_id_for(SpeakerRole::FrontLR)
                            .or_else(|| pick_id_for(SpeakerRole::FrontLeft))
                            .or_else(|| pick_id_for(SpeakerRole::FrontRight))
                            .or_else(|| first_wired.map(|w| w.device_id.clone()))
                            .unwrap_or_default();

                        if let Some(cid) = pick_id_for(SpeakerRole::Center) {
                            self.settings.center_device_id = cid;
                        } else if self.settings.enable_laptop_speaker
                            && self.settings.laptop_speaker_role == SpeakerRole::Center
                        {
                            if let Some(ref lap) = self.device_setup.builtin_laptop {
                                self.settings.center_device_id = lap.device_id.clone();
                            }
                        } else {
                            self.settings.center_device_id.clear();
                        }

                        if let Some(rl) = pick_id_for(SpeakerRole::RearLeft) {
                            self.settings.rear_device_id = rl;
                            self.settings.enable_rear = true;
                        } else {
                            self.settings.rear_device_id.clear();
                        }

                        if let Some(rr) = pick_id_for(SpeakerRole::RearRight) {
                            self.settings.rear_right_device_id = rr;
                            self.settings.enable_rear = true;
                        } else {
                            self.settings.rear_right_device_id.clear();
                        }

                        if let Some(wf) = pick_id_for(SpeakerRole::Subwoofer) {
                            self.settings.woofer_device_id = wf;
                            self.settings.enable_woofer = true;
                        } else {
                            self.settings.woofer_device_id.clear();
                        }
                    } else {
                        self.settings.external_device_id.clear();
                        self.settings.rear_device_id.clear();
                        self.settings.rear_right_device_id.clear();
                        self.settings.woofer_device_id.clear();
                        if self.settings.enable_laptop_speaker
                            && self.settings.laptop_speaker_role == SpeakerRole::Center
                        {
                            if let Some(ref lap) = self.device_setup.builtin_laptop {
                                self.settings.center_device_id = lap.device_id.clone();
                            }
                        } else {
                            self.settings.center_device_id.clear();
                        }
                    }

                    let rec_preset = recommended_routing_preset_for_setup(&self.settings);
                    apply_routing_preset_to_settings(&mut self.settings, rec_preset);
                    self.settings.test_calibration_locked = false;
                    self.settings.test_calibrated_summary.clear();

                    self.commit_settings(true);
                    self.device_setup.visible = false;
                    self.device_setup.allow_cancel = true;
                    if want_test_tab {
                        self.return_to_profile_picker = false;
                        self.main_transition_start = Some(Instant::now());
                        self.focused_test_flow = true;
                        self.switch_tab(NavTab::TestSync, ctx);
                        self.show_toast("Speaker setup saved — ready to test & sync", false);
                    } else if self.return_to_profile_picker {
                        self.return_to_profile_picker = false;
                        self.devices = self.router.cached_devices();
                        self.router.refresh_devices_async();
                        self.profile_picker.open(&self.settings, &self.devices);
                        self.show_toast("Devices updated — pick your speaker profile", false);
                    } else {
                        self.main_transition_start = Some(Instant::now());
                        self.restore_active_tab_mode();
                        self.show_toast("Device configuration saved", false);
                    }
                }
                SetupAction::CancelReconfigure => {
                    self.router.set_solo_device_test(false, "", SpeakerRole::FrontLR, 0.0);
                    self.stop_setup_test_tone();
                    self.device_setup.visible = false;
                    if self.return_to_profile_picker {
                        self.return_to_profile_picker = false;
                        self.devices = self.router.cached_devices();
                        self.router.refresh_devices_async();
                        self.profile_picker.sync_with_devices(&self.devices);
                        self.profile_picker.visible = true;
                    } else {
                        self.main_transition_start = Some(Instant::now());
                    }
                }
                SetupAction::OpenAdvancedSettings => {
                    self.router.set_solo_device_test(false, "", SpeakerRole::FrontLR, 0.0);
                    self.stop_setup_test_tone();
                    self.device_setup.visible = false;
                    self.show_welcome_onboarding = false;
                    self.show_advanced = true;
                    self.adv_draft_laptop_role = if self.settings.laptop_role_unlocked {
                        self.settings.laptop_speaker_role
                    } else {
                        SpeakerRole::Center
                    };
                    self.adv_draft_multi_bt = self.settings.allow_multi_bt;
                    self.main_transition_start = Some(Instant::now());
                    self.switch_tab(NavTab::AdvancedSettings, ctx);
                }
                SetupAction::OpenMobileConnect => {
                    self.open_mobile_connect_modal();
                }
                SetupAction::None => {}
            }
            self.render_mobile_connect_modal(ctx);
            return;
        }

        if self.profile_picker.visible {
            let act = self.profile_picker.render(
                ctx,
                &self.settings,
                &self.devices,
                self.device_setup.reduced_motion,
            );
            match act {
                ProfilePickerAction::RefreshDevices => {
                    self.devices = self.router.cached_devices();
                    self.profile_picker.sync_with_devices(&self.devices);
                    self.router.refresh_devices_async();
                    self.refresh_mobile_urls();
                    self.show_toast("Refreshing connected speakers…", false);
                }
                ProfilePickerAction::SetDeviceChannels {
                    device_id,
                    bt_mac,
                    channels,
                } => {
                    let probe = AudioDeviceInfo {
                        id: device_id.clone(),
                        bt_mac,
                        ..Default::default()
                    };
                    let key = device_channel_override_key(&probe);
                    let ch = channels.clamp(1, 2);
                    self.settings.scanned_device_channels.insert(key, ch);
                    apply_scanned_device_channels(
                        &mut self.devices,
                        &self.settings.scanned_device_channels,
                    );
                    self.profile_picker.sync_with_devices(&self.devices);
                    self.commit_settings(true);
                    self.show_toast(
                        if ch == 1 {
                            "Set speaker mode to 1-ch (Mono)".to_string()
                        } else {
                            "Set speaker mode to 2-ch (L, R)".to_string()
                        },
                        false,
                    );
                }
                ProfilePickerAction::OpenInstructions => {
                    self.stop_setup_test_tone();
                    self.profile_picker.visible = false;
                    self.show_welcome_onboarding = true;
                    self.onboarding_opened_at = Instant::now();
                }
                ProfilePickerAction::OpenDeviceSetup => {
                    self.stop_setup_test_tone();
                    self.return_to_profile_picker = true;
                    self.profile_picker.visible = false;
                    self.devices = self.router.cached_devices();
                    self.router.refresh_devices_async();
                    self.device_setup.open_reconfigure(&self.settings, &self.devices);
                }
                ProfilePickerAction::OpenMobileConnect => {
                    self.open_mobile_connect_modal();
                }
                ProfilePickerAction::TestDeviceTone(dev_id, role, bus) => {
                    self.router.set_solo_device_test_bus(true, &dev_id, role, bus, 0.55);
                }
                ProfilePickerAction::StopTone => {
                    self.stop_setup_test_tone();
                }
                ProfilePickerAction::ToggleSyncClap(on) => {
                    if on {
                        self.router.set_tester(true, "sync", 0.0, 0.55);
                    } else {
                        self.stop_setup_test_tone();
                    }
                }
                ProfilePickerAction::ApplyAndOpenDashboard {
                    profile,
                    picks,
                    preferred_count,
                    strict_sub_only,
                    sub_crossover_hz,
                    ask_on_launch,
                } => {
                    self.router.set_solo_device_test(false, "", SpeakerRole::FrontLR, 0.0);
                    self.router.set_tester(false, "none", 0.0, self.tester_vol);
                    self.settings.device_configured = true;
                    self.settings.seen_instruction_screen = true;
                    self.settings.layout_profile = profile;
                    self.settings.ask_profile_on_launch = ask_on_launch;
                    self.settings.preferred_speaker_count = preferred_count;
                    self.settings.strict_sub_only = strict_sub_only;
                    self.settings.woofer_crossover_hz = sub_crossover_hz;
                    self.settings.configured_speakers = picks.clone();
                    if picks.iter().filter(|p| p.is_bluetooth).count() > 1 {
                        self.settings.allow_multi_bt = true;
                        self.adv_draft_multi_bt = true;
                    }

                    let pick_id_for = |role: SpeakerRole| -> Option<String> {
                        picks
                            .iter()
                            .find(|p| p.role == role && !p.device_id.is_empty())
                            .map(|p| p.device_id.clone())
                    };
                    self.settings.external_device_id = pick_id_for(SpeakerRole::FrontLR)
                        .or_else(|| pick_id_for(SpeakerRole::FrontLeft))
                        .or_else(|| pick_id_for(SpeakerRole::FrontRight))
                        .or_else(|| pick_id_for(SpeakerRole::MonoAll))
                        .unwrap_or_default();
                    self.settings.center_device_id =
                        pick_id_for(SpeakerRole::Center).unwrap_or_default();
                    let lap_p = picks.iter().find(|p| {
                        !p.is_bluetooth
                            && self.devices.iter().any(|d| {
                                d.id.eq_ignore_ascii_case(&p.device_id) && d.is_laptop_hint
                            })
                    });
                    self.settings.enable_laptop_speaker = lap_p.is_some();
                    self.settings.laptop_speaker_role = lap_p.map(|p| p.role).unwrap_or(
                        if profile == LayoutProfile::CombineAllMono {
                            SpeakerRole::MonoAll
                        } else {
                            SpeakerRole::Center
                        },
                    );
                    self.device_setup.laptop_speaker_enabled =
                        self.settings.enable_laptop_speaker;
                    self.device_setup.laptop_speaker_role = self.settings.laptop_speaker_role;
                    // When built-in laptop speakers pair alongside external/BT speakers, ensure a clean loudness balance
                    if picks.len() >= 2 {
                        if let Some(lap_pick) = picks.iter().find(|p| {
                            !p.is_bluetooth
                                && self.devices.iter().any(|d| {
                                    d.id.eq_ignore_ascii_case(&p.device_id) && d.is_laptop_hint
                                })
                        }) {
                            let has_other_ext = picks
                                .iter()
                                .any(|p| !p.device_id.eq_ignore_ascii_case(&lap_pick.device_id));
                            if has_other_ext {
                                let saved = lookup_saved_device_gain(&self.settings.device_gains_db, &lap_pick.device_id);
                                let boost = saved.filter(|&v| v >= 2.0).unwrap_or(4.5);
                                let split_fr = picks.iter().any(|p| p.role == SpeakerRole::FrontLeft)
                                    && picks.iter().any(|p| p.role == SpeakerRole::FrontRight);
                                apply_laptop_makeup_to_settings(
                                    &mut self.settings,
                                    &lap_pick.device_id,
                                    lap_pick.role,
                                    boost,
                                    split_fr,
                                );
                            }
                        }
                    }
                    self.settings.rear_device_id = pick_id_for(SpeakerRole::RearLeft)
                        .or_else(|| pick_id_for(SpeakerRole::SideLeft))
                        .unwrap_or_default();
                    self.settings.rear_right_device_id = pick_id_for(SpeakerRole::RearRight)
                        .or_else(|| pick_id_for(SpeakerRole::SideRight))
                        .unwrap_or_default();
                    self.settings.woofer_device_id = pick_id_for(SpeakerRole::Subwoofer).unwrap_or_default();
                    self.settings.enable_rear = picks.iter().any(|p| {
                        matches!(
                            p.role,
                            SpeakerRole::RearLeft | SpeakerRole::RearRight | SpeakerRole::SideLeft | SpeakerRole::SideRight
                        )
                    }) || profile == LayoutProfile::Auto;
                    self.settings.enable_woofer = picks.iter().any(|p| p.role == SpeakerRole::Subwoofer)
                        || profile == LayoutProfile::Auto;
                    self.settings.mute_external = false;
                    self.settings.mute_front_right = false;
                    self.settings.mute_laptop = false;
                    self.settings.mute_rear = false;
                    self.settings.mute_rear_right = false;
                    self.settings.mute_woofer = false;

                    let rec_preset = recommended_routing_preset_for_setup(&self.settings);
                    apply_routing_preset_to_settings(&mut self.settings, rec_preset);
                    self.settings.test_calibration_locked = false;
                    self.settings.test_calibrated_summary.clear();

                    self.commit_settings(true);
                    self.profile_picker.visible = false;
                    self.show_welcome_onboarding = false;
                    self.main_transition_start = Some(Instant::now());
                    // Show focused Testing & Sync screen with all extra options hidden until user clicks Next: Open Mixer
                    self.focused_test_flow = true;
                    self.active_test_channel = "none".to_string();
                    self.switch_tab(NavTab::TestSync, ctx);
                    if !picks.is_empty() {
                        self.show_sync_steps = true;
                        self.dismissed_ear_guide = false;
                        self.router.start_30s_test();
                        self.test30_status = self.router.get_30s_test_status();
                        self.show_toast(
                            format!(
                                "{} selected — running 30s channel, frequency & latency test across {} speaker{}...",
                                profile.label(),
                                picks.len(),
                                if picks.len() == 1 { "" } else { "s" }
                            ),
                            false,
                        );
                    } else {
                        self.show_toast("Pick at least one speaker to test", false);
                    }
                }
                ProfilePickerAction::SkipToDashboard { ask_on_launch } => {
                    self.stop_setup_test_tone();
                    self.settings.ask_profile_on_launch = ask_on_launch;
                    self.settings.seen_instruction_screen = true;
                    self.commit_settings(true);
                    self.profile_picker.visible = false;
                    self.show_welcome_onboarding = false;
                    self.main_transition_start = Some(Instant::now());
                    self.restore_active_tab_mode();
                }
                ProfilePickerAction::None => {}
            }
            self.render_mobile_connect_modal(ctx);
            return;
        }

        if self.show_welcome_onboarding {
            self.render_welcome_onboarding_screen(ctx);
            return;
        }

        let (main_alpha, main_slide) = if let Some(start) = self.main_transition_start {
            if self.device_setup.reduced_motion {
                self.main_transition_start = None;
                (1.0_f32, 0.0_f32)
            } else {
                let raw = (start.elapsed().as_secs_f32() / 0.24).clamp(0.0, 1.0);
                if raw >= 1.0 {
                    self.main_transition_start = None;
                    (1.0, 0.0)
                } else {
                    let ease = 1.0 - (1.0 - raw).powi(3);
                    (ease, (1.0 - ease) * 10.0)
                }
            }
        } else {
            (1.0, 0.0)
        };

        if self.fullscreen && self.active_tab == NavTab::RoutingMedia && self.telemetry.media.has_video {
            egui::CentralPanel::default()
                .frame(Frame::none().fill(BG_APP).inner_margin(Margin::same(12.0)))
                .show(ctx, |ui| {
                    ui.multiply_opacity(main_alpha);
                    self.render_media_panel(ui);
                });
            return;
        }

        let focused_testing = is_focused_testing_active(
            self.active_tab == NavTab::TestSync,
            self.focused_test_flow,
            self.test30_status.running,
        );

        let show_sidebar = !focused_testing && ctx.screen_rect().width() >= 920.0;
        if show_sidebar {
            egui::SidePanel::left("studio_nav_sidebar")
                .resizable(false)
                .exact_width(164.0)
                .frame(
                    Frame::none()
                        .fill(BG_SIDEBAR)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::symmetric(12.0, 12.0)),
                )
                .show_separator_line(false)
                .show(ctx, |ui| {
                    ui.multiply_opacity(main_alpha);
                    self.render_sidebar(ui);
                });
        }

        egui::TopBottomPanel::top("main_top_panel")
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(14.0, 9.0)))
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.multiply_opacity(main_alpha);
                if focused_testing {
                    self.render_focused_test_header(ui);
                } else {
                    self.render_top_bar(ui, !show_sidebar);
                }
            });

        if !focused_testing {
            egui::TopBottomPanel::bottom("main_bottom_panel")
                .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(14.0, 7.0)))
                .show_separator_line(false)
                .show(ctx, |ui| {
                    ui.multiply_opacity(main_alpha);
                    self.render_footer(ui);
                });
        }

        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG_APP).inner_margin(Margin::symmetric(14.0, 6.0)))
            .show(ctx, |ui| {
                if main_slide > 0.1 {
                    ui.add_space(main_slide);
                }
                ui.multiply_opacity(main_alpha);
                ScrollArea::vertical()
                    .id_salt(if focused_testing { "focused_test_scroll" } else { "main_tab_scroll" })
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.render_warning_banner(ui);
                        if focused_testing {
                            self.render_focused_testing_view(ui);
                        } else {
                            match self.active_tab {
                                NavTab::Listen => self.render_listen_tab(ui),
                                NavTab::Channels => self.render_channels_tab(ui),
                                NavTab::AdvancedSettings => self.render_advanced_settings_tab(ui),
                                NavTab::SpeakersSync => self.render_speakers_sync_tab(ui),
                                NavTab::TuningEq => self.render_tuning_eq_tab(ui),
                                NavTab::RoutingMedia => self.render_routing_media_tab(ui),
                                NavTab::TestSync => self.render_tester_tab(ui),
                            }
                        }
                        ui.add_space(10.0);
                    });
            });

        if !focused_testing && self.pending_action.is_some() {
            self.render_pending_action_modal(ctx);
        }
        self.render_mobile_connect_modal(ctx);

        if let Some((ref msg, is_err, _)) = self.toast_msg {
            egui::Area::new(Id::new("toast_overlay_v2"))
                .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-20.0, -48.0))
                .show(ctx, |ui| {
                    Frame::none()
                        .fill(if is_err {
                            Color32::from_rgb(44, 21, 20)
                        } else {
                            Color32::from_rgb(28, 23, 19)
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
        self.router.stop_30s_test();
        self.router.stop();
        if !self.settings.virtual_master_prev_default_id.is_empty() {
            self.settings.virtual_master_prev_default_id.clear();
            self.store.save(self.settings.clone(), true);
        }
    }
}

impl CenterStageApp {
    fn activate_virtual_master_bridge(&mut self, c: &crate::models::VirtualBridgeCableInfo) {
        let cur_def = self.router.cached_default_render_id();
        if !cur_def.is_empty()
            && !cur_def.eq_ignore_ascii_case(&c.render_id)
            && !self.devices.iter().any(|d| {
                d.id.eq_ignore_ascii_case(&cur_def)
                    && is_virtual_audio_name(&d.name.to_lowercase())
            })
        {
            self.settings.virtual_master_prev_default_id = cur_def;
        }
        self.settings.virtual_master_output = true;
        self.show_toast(
            format!(
                "Virtual Master Bridge ON ({}) — auto-restores real speakers on Pause/Exit",
                c.driver_label
            ),
            false,
        );
    }

    fn render_virtual_master_bridge_box(&mut self, ui: &mut Ui, salt: &str) -> bool {
        let mut changed = false;
        let cable = detect_virtual_bridge_cable(&self.devices);
        Frame::none()
            .fill(BG_WELL)
            .stroke(Stroke::new(
                1.0_f32,
                if self.settings.virtual_master_output && cable.is_some() {
                    STATUS_SUCCESS.linear_multiply(0.55)
                } else {
                    BORDER_LINE
                },
            ))
            .inner_margin(Margin::symmetric(12.0, 9.0))
            .rounding(Rounding::same(9.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Virtual Master Output Bridge (Optional)")
                            .size(12.6)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (badge_txt, badge_col) = match cable {
                            Some(ref c) if self.settings.virtual_master_output => {
                                (format!("Active: {}", c.driver_label), STATUS_SUCCESS)
                            }
                            Some(ref c) => (format!("Driver Ready: {}", c.driver_label), ACCENT_CYAN),
                            None => ("Optional Driver Not Installed".to_string(), TEXT_DIM),
                        };
                        Frame::none()
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0_f32, badge_col.linear_multiply(0.65)))
                            .inner_margin(Margin::symmetric(8.0, 3.0))
                            .rounding(Rounding::same(99.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new(badge_txt).size(10.6).color(badge_col));
                            });
                    });
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    let mut vm_on = self.settings.virtual_master_output;
                    if toggle_switch(
                        ui,
                        salt,
                        &mut vm_on,
                        ACCENT_CYAN,
                        "Optional: route Windows default output through a signed virtual cable (e.g. VB-Audio Virtual Cable) so CenterStage synchronizes multiple Bluetooth speakers & Subwoofer isolation simultaneously. Restores normal speakers on Pause/Exit.",
                    ) {
                        if vm_on {
                            if let Some(ref c) = cable {
                                self.activate_virtual_master_bridge(c);
                                changed = true;
                            } else {
                                self.settings.virtual_master_output = false;
                                self.show_toast(
                                    "No signed virtual cable detected — install VB-Audio Virtual Cable to use Virtual Master Mode",
                                    true,
                                );
                            }
                        } else {
                            self.settings.virtual_master_output = false;
                            changed = true;
                            self.show_toast(
                                "Virtual Master Bridge OFF — restored standard zero-driver Live mode",
                                false,
                            );
                        }
                    }
                    ui.label(
                        RichText::new("Act as Windows Master Output Device (Sync Multi-BT)")
                            .size(12.0)
                            .color(if cable.is_some() || self.settings.virtual_master_output {
                                TEXT_PRIMARY
                            } else {
                                TEXT_MUTED
                            }),
                    );
                    if cable.is_none() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if action_button(
                                ui,
                                Some(VectorIcon::Refresh),
                                "Scan Drivers",
                                false,
                                ACCENT_CYAN,
                                "Rescan Windows audio devices for VB-Audio Virtual Cable or Voicemeeter",
                            ) {
                                self.router.refresh_devices_async();
                                self.show_toast("Scanning Windows audio devices for virtual cable drivers…", false);
                            }
                        });
                    }
                });

                ui.add_space(4.0);
                let hint = if let Some(ref c) = cable {
                    format!(
                        "Sink: {} ({} ch). Zero effect when OFF; when ON, Windows audio routes safely to CenterStage and auto-restores on Pause or Exit.",
                        c.render_name, c.render_channels
                    )
                } else {
                    "Requires an optional signed virtual cable (such as free VB-Audio Virtual Cable) only when syncing 2-3 Bluetooth speakers together. Zero effect on default mode.".to_string()
                };
                ui.add(Label::new(RichText::new(hint).size(10.8).color(TEXT_MUTED)).wrap());
            });
        changed
    }

    fn refresh_mobile_urls(&mut self) {
        let bridge = Arc::clone(self.router.mobile_bridge());
        let port = bridge.bound_port();
        let pin = bridge.pin();
        if self.mobile_pin_draft.trim().is_empty() {
            self.mobile_pin_draft = pin.clone();
        }
        self.mobile_lan_urls =
            crate::mobile_bridge::discover_lan_urls_with_adb(port, &pin, bridge.adb_reverse_active());
        if self.mobile_lan_selected_idx >= self.mobile_lan_urls.len() {
            self.mobile_lan_selected_idx = 0;
        }
        if self.mobile_usb_scan_rx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.mobile_usb_scan_rx = Some(rx);
            std::thread::spawn(move || {
                let mut st = crate::mobile_bridge::detect_usb_phone_status(port, &pin);
                let mut fb = None;
                if !st.adb_device_models.is_empty() && !bridge.adb_reverse_active() {
                    if st.has_authorized_adb() {
                        let (ok, msg) = bridge.try_enable_adb_usb_reverse();
                        fb = Some((msg, !ok && st.usb_tether_ips.is_empty()));
                        st = crate::mobile_bridge::detect_usb_phone_status(port, &pin);
                    } else if st.usb_tether_ips.is_empty() {
                        fb = Some((
                            "USB phone connected — tap 'Allow USB debugging' on your phone screen (or turn ON USB Tethering).".to_string(),
                            true,
                        ));
                    }
                }
                let urls = crate::mobile_bridge::discover_lan_urls_with_adb(
                    port,
                    &pin,
                    bridge.adb_reverse_active(),
                );
                let _ = tx.send((st, urls, fb));
            });
        }
    }

    fn open_mobile_connect_modal(&mut self) {
        self.mobile_modal_feedback = None;
        if !self.settings.mobile_bridge_enabled {
            self.settings.mobile_bridge_enabled = true;
            if self.settings.mobile_bridge_pin.trim().is_empty() {
                self.settings.mobile_bridge_pin = self.router.mobile_bridge().pin();
            }
            self.commit_settings(true);
        }
        self.refresh_mobile_urls();
        self.show_mobile_modal = true;
    }

    fn render_mobile_connect_modal(&mut self, ctx: &egui::Context) {
        if !self.show_mobile_modal {
            return;
        }
        let mut keep_open = true;
        let bridge = Arc::clone(self.router.mobile_bridge());
        let is_live = bridge.is_running();
        let port = bridge.bound_port();
        let pin = bridge.pin();
        let bridge_err = bridge.last_error();
        let adb_on = bridge.adb_reverse_active();
        let clients = bridge.connected_clients();
        if self.mobile_lan_urls.is_empty() {
            self.mobile_lan_urls = crate::mobile_bridge::discover_lan_urls(port, &pin);
        }

        egui::Window::new("Connect Mobile Speaker (Wi-Fi / USB)")
            .open(&mut keep_open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(670.0, 515.0))
            .frame(
                Frame::window(&ctx.style())
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.2_f32, ACCENT_CYAN.linear_multiply(0.85)))
                    .rounding(Rounding::same(14.0))
                    .inner_margin(Margin::same(16.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let mut mob_en = self.settings.mobile_bridge_enabled;
                    if toggle_switch(
                        ui,
                        "mob_bridge_sw",
                        &mut mob_en,
                        STATUS_SUCCESS,
                        "Start or stop the local Wi-Fi/USB audio host for mobile phones (leaves all PC/BT settings untouched)",
                    ) {
                        self.settings.mobile_bridge_enabled = mob_en;
                        if mob_en && self.settings.mobile_bridge_pin.trim().is_empty() {
                            self.settings.mobile_bridge_pin = pin.clone();
                        }
                        self.commit_settings(true);
                        self.refresh_mobile_urls();
                    }
                    ui.label(
                        RichText::new("Mobile Speaker Host")
                            .size(13.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (st_txt, st_col) = if is_live {
                            (format!("Listening :{port} · {} Connected", clients.len()), STATUS_SUCCESS)
                        } else if !bridge_err.is_empty() {
                            ("Port Error".to_string(), STATUS_RED)
                        } else {
                            ("Off (Zero Socket Overhead)".to_string(), TEXT_MUTED)
                        };
                        Frame::none()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(0.9_f32, st_col.linear_multiply(0.65)))
                            .inner_margin(Margin::symmetric(9.0, 3.0))
                            .rounding(Rounding::same(99.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new(st_txt).size(10.8).color(st_col));
                            });
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Your current Laptop, Bluetooth, and VB-Cable setup is untouched. Paired phones simply appear as assignable wireless speakers.")
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
                if !bridge_err.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&bridge_err).size(11.0).color(STATUS_RED));
                }
                ui.add_space(10.0);

                ui.columns(2, |cols| {
                    // Left: Scannable QR code + LAN URL + Pairing PIN
                    Frame::none()
                        .fill(BG_CARD_LOW)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(12.0))
                        .rounding(Rounding::same(11.0))
                        .show(&mut cols[0], |ui| {
                            ui.set_min_height(295.0);
                            let selected_url = self
                                .mobile_lan_urls
                                .get(self.mobile_lan_selected_idx)
                                .map(|u| u.url.clone())
                                .unwrap_or_else(|| {
                                    if adb_on {
                                        format!("http://127.0.0.1:{port}/?pin={pin}")
                                    } else {
                                        format!("http://<PC-LAN-IP>:{port}/?pin={pin}")
                                    }
                                });

                            ui.horizontal(|ui| {
                                ui.label(RichText::new("1. Scan QR in Phone Camera").size(12.2).strong().color(ACCENT_CYAN));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if action_button(ui, Some(VectorIcon::Refresh), "Refresh IP", false, TEXT_MUTED, "Rescan PC Wi-Fi / Hotspot / USB IP addresses") {
                                        self.refresh_mobile_urls();
                                    }
                                });
                            });
                            ui.add_space(6.0);

                            // Render crisp scannable ISO/IEC 18004 QR code centered cleanly on white card
                            ui.horizontal(|ui| {
                                ui.add_space(((ui.available_width() - 164.0) * 0.5).max(0.0));
                                if let Some((n, mods)) = crate::mobile_bridge::generate_qr_matrix(&selected_url) {
                                    let total_px = 164.0_f32;
                                    let quiet = 3usize;
                                    let cell = total_px / ((n + quiet * 2) as f32);
                                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(total_px), Sense::hover());
                                    let p = ui.painter();
                                    p.rect_filled(rect, Rounding::same(8.0), Color32::WHITE);
                                    for r in 0..n {
                                        for c in 0..n {
                                            if mods[r * n + c] {
                                                let x0 = rect.left() + ((c + quiet) as f32) * cell;
                                                let y0 = rect.top() + ((r + quiet) as f32) * cell;
                                                p.rect_filled(
                                                    Rect::from_min_size(Pos2::new(x0, y0), Vec2::splat(cell + 0.15)),
                                                    Rounding::ZERO,
                                                    Color32::BLACK,
                                                );
                                            }
                                        }
                                    }
                                } else {
                                    Frame::none()
                                        .fill(BG_WELL)
                                        .inner_margin(Margin::same(16.0))
                                        .rounding(Rounding::same(8.0))
                                        .show(ui, |ui| {
                                            ui.label(RichText::new("Connect Wi-Fi / Hotspot to generate QR").size(11.0).color(TEXT_MUTED));
                                        });
                                }
                            });
                            ui.add_space(8.0);

                            if self.mobile_lan_urls.len() > 1 {
                                ui.horizontal_wrapped(|ui| {
                                    for (idx, ep) in self.mobile_lan_urls.iter().enumerate() {
                                        let active = idx == self.mobile_lan_selected_idx;
                                        let short_lbl = ep.adapter.split(' ').take(2).collect::<Vec<_>>().join(" ");
                                        if action_button(ui, None, &short_lbl, active, ACCENT_CYAN, &ep.url) {
                                            self.mobile_lan_selected_idx = idx;
                                        }
                                    }
                                });
                                ui.add_space(4.0);
                            }

                            ui.horizontal(|ui| {
                                Frame::none()
                                    .fill(BG_WELL)
                                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                    .inner_margin(Margin::symmetric(8.0, 5.0))
                                    .rounding(Rounding::same(7.0))
                                    .show(ui, |ui| {
                                        ui.set_max_width((ui.available_width() - 68.0).max(120.0));
                                        ui.add(
                                            Label::new(
                                                RichText::new(&selected_url)
                                                    .size(10.6)
                                                    .family(FontFamily::Monospace)
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                    });
                                if action_button(ui, None, "Copy URL", false, ACCENT_AMBER, "Copy mobile speaker URL to clipboard") {
                                    ctx.copy_text(selected_url.clone());
                                    self.mobile_modal_feedback = Some(("Copied mobile URL to clipboard".to_string(), false));
                                }
                            });

                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("PIN:").size(11.2).color(TEXT_MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.mobile_pin_draft)
                                        .desired_width(64.0)
                                        .font(FontId::monospace(12.0)),
                                );
                                if action_button(ui, None, "Apply PIN", false, ACCENT_CYAN, "Update pairing PIN required by phones") {
                                    let clean: String = self.mobile_pin_draft.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
                                    self.mobile_pin_draft = clean.clone();
                                    self.settings.mobile_bridge_pin = clean.clone();
                                    bridge.set_pin_if_nonempty(&clean);
                                    self.commit_settings(true);
                                    self.refresh_mobile_urls();
                                    self.mobile_modal_feedback = Some(("Updated pairing PIN".to_string(), false));
                                }
                            });
                        });

                    // Right: Connected Phones + Firewall/USB Helpers
                    Frame::none()
                        .fill(BG_CARD_LOW)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(12.0))
                        .rounding(Rounding::same(11.0))
                        .show(&mut cols[1], |ui| {
                            ui.set_min_height(295.0);
                            ui.label(RichText::new("2. Connected Mobile Speakers").size(12.2).strong().color(ACCENT_CYAN));
                            ui.add_space(6.0);

                            if clients.is_empty() {
                                Frame::none()
                                    .fill(BG_WELL)
                                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                    .inner_margin(Margin::same(10.0))
                                    .rounding(Rounding::same(8.0))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.add(
                                            Label::new(
                                                RichText::new("No phone connected yet.\n\n• Put phone & PC on the same Wi-Fi / Mobile Hotspot / USB Tethering\n• Open the URL above in Chrome / Safari\n• Tap \"Connect & Activate Phone Speaker\"")
                                                    .size(11.0)
                                                    .color(TEXT_MUTED),
                                            )
                                            .wrap(),
                                        );
                                    });
                            } else {
                                ScrollArea::vertical()
                                    .id_salt("mob_clients_scroll")
                                    .max_height(215.0)
                                    .show(ui, |ui| {
                                        for c in &clients {
                                            let trim_key = format!("mobile_trim::{}", c.device_id);
                                            let cur_trim = self
                                                .settings
                                                .calibrated_device_offsets_ms
                                                .iter()
                                                .find(|(k, _)| k.eq_ignore_ascii_case(&trim_key))
                                                .map(|(_, &v)| v)
                                                .unwrap_or(0.0);
                                            Frame::none()
                                                .fill(BG_SUBCARD)
                                                .stroke(Stroke::new(1.0_f32, STATUS_SUCCESS.linear_multiply(0.5)))
                                                .inner_margin(Margin::symmetric(10.0, 7.0))
                                                .rounding(Rounding::same(8.0))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.horizontal(|ui| {
                                                        ui.label(RichText::new(&c.name).size(12.0).strong().color(TEXT_PRIMARY));
                                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                            let m_lbl = if c.muted { "Unmute" } else { "Mute" };
                                                            if action_button(ui, None, m_lbl, c.muted, STATUS_RED, "Mute or unmute this phone speaker") {
                                                                self.router.set_render_endpoint_mute_async(c.device_id.clone(), !c.muted);
                                                            }
                                                        });
                                                    });
                                                    ui.add(
                                                        Label::new(
                                                            RichText::new(format!(
                                                                "{} · {} · {} · {}% | Path ~{:.0}ms (HAL {:.0}/blk {:.0} + Q {:.0}) · Delay +{:.0}ms · RTT {:.0}ms",
                                                                c.user_agent_short,
                                                                c.remote_ip,
                                                                c.role_label,
                                                                c.volume_pct,
                                                                c.est_path_ms,
                                                                c.output_lat_ms,
                                                                c.base_lat_ms,
                                                                c.phone_buf_ms,
                                                                c.applied_delay_ms,
                                                                c.rtt_ms,
                                                            ))
                                                            .size(10.0)
                                                            .color(TEXT_MUTED),
                                                        )
                                                        .wrap(),
                                                    );
                                                    ui.add_space(4.0);
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label(
                                                            RichText::new(format!("Ear Trim: {cur_trim:+.0} ms"))
                                                                .size(10.2)
                                                                .color(if cur_trim.abs() > 0.4 { STATUS_SUCCESS } else { TEXT_DIM }),
                                                        );
                                                        if action_button(
                                                            ui,
                                                            None,
                                                            "Later -10",
                                                            false,
                                                            ACCENT_AMBER,
                                                            "Add +10 ms PC wait so this phone plays 10 ms later",
                                                        ) {
                                                            apply_calibrated_override_action(
                                                                &mut self.settings,
                                                                CalibratedOverrideAction::NudgeMobileTrim {
                                                                    mob_id: c.device_id.clone(),
                                                                    delta_ms: -10.0,
                                                                },
                                                                false,
                                                            );
                                                            self.commit_settings(true);
                                                        }
                                                        if cur_trim.abs() > 0.4
                                                            && action_button(
                                                                ui,
                                                                None,
                                                                "0",
                                                                false,
                                                                TEXT_MUTED,
                                                                "Reset manual ear trim for this phone to 0 ms",
                                                            )
                                                        {
                                                            apply_calibrated_override_action(
                                                                &mut self.settings,
                                                                CalibratedOverrideAction::SetMobileTrim {
                                                                    mob_id: c.device_id.clone(),
                                                                    trim_ms: 0.0,
                                                                },
                                                                false,
                                                            );
                                                            self.commit_settings(true);
                                                        }
                                                        if action_button(
                                                            ui,
                                                            None,
                                                            "Earlier +10",
                                                            false,
                                                            STATUS_SUCCESS,
                                                            "Play this phone 10 ms earlier to catch up if it lags behind",
                                                        ) {
                                                            apply_calibrated_override_action(
                                                                &mut self.settings,
                                                                CalibratedOverrideAction::NudgeMobileTrim {
                                                                    mob_id: c.device_id.clone(),
                                                                    delta_ms: 10.0,
                                                                },
                                                                false,
                                                            );
                                                            self.commit_settings(true);
                                                        }
                                                    });
                                                    if c.live_level > 0.002 {
                                                        ui.add_space(3.0);
                                                        let (mr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 3.0), Sense::hover());
                                                        ui.painter().rect_filled(mr, Rounding::same(1.5), BG_WELL);
                                                        ui.painter().rect_filled(
                                                            Rect::from_min_size(mr.min, Vec2::new(mr.width() * (c.live_level.sqrt() as f32).clamp(0.0, 1.0), 3.0)),
                                                            Rounding::same(1.5),
                                                            STATUS_SUCCESS,
                                                        );
                                                    }
                                                });
                                            ui.add_space(5.0);
                                        }
                                    });
                            }

                            ui.add_space(8.0);
                            ui.label(RichText::new("Connection Tools & USB Phone").size(11.4).strong().color(TEXT_PRIMARY));
                            if !self.mobile_usb_status.summary.is_empty() {
                                ui.add_space(3.0);
                                let usb_col = if !self.mobile_usb_status.adb_device_models.is_empty()
                                    || !self.mobile_usb_status.usb_tether_ips.is_empty()
                                {
                                    STATUS_SUCCESS
                                } else if !self.mobile_usb_status.usb_mtp_names.is_empty() {
                                    ACCENT_AMBER
                                } else {
                                    TEXT_MUTED
                                };
                                ui.add(
                                    Label::new(RichText::new(&self.mobile_usb_status.summary).size(10.5).color(usb_col))
                                        .wrap(),
                                );
                            }
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if action_button(ui, None, "Allow Firewall Port", false, ACCENT_AMBER, "Allow Windows Firewall TCP port for Wi-Fi phones") {
                                    let (ok, msg) = bridge.allow_windows_firewall_port();
                                    self.mobile_modal_feedback = Some((msg, !ok));
                                }
                                if action_button(ui, None, "USB ADB Reverse", adb_on, ACCENT_CYAN, "Auto-detect Android adb.exe and map http://127.0.0.1 over USB cable") {
                                    let (ok, msg) = bridge.try_enable_adb_usb_reverse();
                                    self.mobile_modal_feedback = Some((msg, !ok));
                                    self.refresh_mobile_urls();
                                }
                                if action_button(ui, None, "Open on USB Phone", false, STATUS_SUCCESS, "Enable USB bridge and open player directly in your Android USB phone browser") {
                                    let (ok, msg) = bridge.launch_url_on_usb_phone();
                                    self.mobile_modal_feedback = Some((msg, !ok));
                                    self.refresh_mobile_urls();
                                }
                            });
                            if let Some((ref msg, is_err)) = self.mobile_modal_feedback {
                                ui.add_space(6.0);
                                ui.add(
                                    Label::new(
                                        RichText::new(msg)
                                            .size(10.6)
                                            .color(if is_err { STATUS_RED } else { STATUS_SUCCESS }),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                });
            });

        if !keep_open {
            self.show_mobile_modal = false;
        }
    }
}

// =============================================================================
// VISUAL DESIGN SYSTEM & CUSTOM WIDGETS
// =============================================================================

fn apply_studio_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CARD;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER_LINE);
    visuals.panel_fill = BG_APP;
    visuals.extreme_bg_color = BG_WELL;
    visuals.faint_bg_color = BG_CONTROL;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_CONTROL;
    visuals.widgets.inactive.weak_bg_fill = BG_CONTROL;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_LINE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.active.bg_fill = BG_CONTROL;
    visuals.widgets.active.weak_bg_fill = BG_CONTROL;
    visuals.widgets.open.bg_fill = BG_CARD_LOW;
    visuals.widgets.open.weak_bg_fill = BG_CARD_LOW;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.selection.bg_fill = Color32::from_rgb(66, 51, 35);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.popup_shadow = Shadow {
        offset: Vec2::new(0.0, 8.0),
        blur: 18.0,
        spread: 0.0,
        color: Color32::from_black_alpha(145),
    };
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.interact_size.y = 32.0;
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    ctx.set_style(style);
}

pub(crate) fn dark_tooltip(resp: egui::Response, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    resp.on_hover_ui(|ui| {
        Frame::none()
            .fill(Color32::from_rgb(24, 21, 18))
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(10.0, 6.0))
            .rounding(Rounding::same(8.0))
            .show(ui, |ui| {
                ui.add(Label::new(RichText::new(text).size(11.5).color(TEXT_PRIMARY)).wrap());
            });
    });
}

pub(crate) fn dark_combo_scope<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.window_fill = BG_CARD;
        v.window_stroke = Stroke::new(1.0_f32, BORDER_LINE);
        v.extreme_bg_color = BG_WELL;
        v.widgets.inactive.bg_fill = BG_CONTROL;
        v.widgets.inactive.weak_bg_fill = BG_CONTROL;
        v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
        v.widgets.hovered.bg_fill = BG_HOVER;
        v.widgets.hovered.weak_bg_fill = BG_HOVER;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
        v.widgets.open.bg_fill = BG_SUBCARD;
        v.widgets.open.weak_bg_fill = BG_SUBCARD;
        v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
        v.selection.bg_fill = Color32::from_rgb(66, 51, 35);
        v.selection.stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
        add(ui)
    })
    .inner
}

pub(crate) fn dark_select_item(ui: &mut Ui, selected: bool, label: &str) -> bool {
    let text_col = if selected { ACCENT_CYAN } else { TEXT_PRIMARY };
    let resp = ui.selectable_label(selected, RichText::new(label).size(12.0).color(text_col));
    resp.clicked()
}

/// Renders single-line pills across clean wrapped horizontal rows, preventing egui's
/// `horizontal_wrapped` from squeezing the last item on a row into a vertical character stack.
fn render_flex_chips(
    ui: &mut Ui,
    chips: &[(String, Color32, Color32, Color32)],
    font_size: f32,
    chip_h: f32,
) {
    if chips.is_empty() {
        return;
    }
    let avail_w = ui.available_width().max(120.0);
    let gap_x = 6.0_f32;
    let gap_y = 5.0_f32;
    let font = FontId::monospace(font_size);

    let measured: Vec<(egui::Galley, f32, Color32, Color32, Color32)> = chips
        .iter()
        .map(|(txt, bg, border, fg)| {
            let galley = ui
                .painter()
                .layout_no_wrap(txt.clone(), font.clone(), *fg);
            let w = (galley.size().x + 16.0).min(avail_w);
            ((*galley).clone(), w, *bg, *border, *fg)
        })
        .collect();

    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut cur_row: Vec<usize> = Vec::new();
    let mut cur_w = 0.0_f32;
    for (idx, (_, w, _, _, _)) in measured.iter().enumerate() {
        let needed = if cur_row.is_empty() { *w } else { gap_x + *w };
        if !cur_row.is_empty() && cur_w + needed > avail_w {
            rows.push(cur_row);
            cur_row = vec![idx];
            cur_w = *w;
        } else {
            cur_w += needed;
            cur_row.push(idx);
        }
    }
    if !cur_row.is_empty() {
        rows.push(cur_row);
    }

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = gap_y;
        for row in rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap_x;
                for idx in row {
                    let (ref g, w, bg, border, fg) = measured[idx];
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, chip_h), Sense::hover());
                    let p = ui.painter_at(rect);
                    p.rect_filled(rect, Rounding::same(8.0), bg);
                    p.rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.0_f32, border));
                    let tx = rect.left() + 8.0;
                    let ty = rect.center().y - g.size().y * 0.5;
                    p.galley(Pos2::new(tx, ty), Arc::new(g.clone()), fg);
                }
            });
        }
    });
}

pub(crate) fn studio_card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::same(13.0))
        .rounding(Rounding::same(14.0))
        .show(ui, add_contents);
}

pub(crate) fn paint_ambient_silk_waves(p: egui::Painter, rect: Rect, lower_left_corner: bool) {
    if rect.width() < 24.0 || rect.height() < 24.0 {
        return;
    }
    let steps = 40usize;
    for ribbon in 0..7 {
        let rf = ribbon as f32;
        let base_a = if ribbon % 2 == 0 { 16.0 } else { 10.0 };
        let half_w = (12.0 - rf * 0.9).max(3.0);
        let mut mesh = egui::Mesh::default();
        let pt_at = |t: f32| -> Pos2 {
            if lower_left_corner {
                let x = rect.left() - 6.0 + t * (rect.width() + 14.0);
                let base_y = rect.bottom() - rect.height() * (0.34 - rf * 0.032);
                let wave = (t * 3.1 + rf * 0.26).sin() * 24.0 + t * 52.0;
                Pos2::new(x, base_y + wave)
            } else {
                let x = rect.center().x - rect.width() * 0.24 + t * rect.width() * 0.50;
                let base_y = rect.top() + 8.0 + rf * 4.2;
                let wave = (t * 3.6 + rf * 0.28).sin() * 14.0 - t * 6.0;
                Pos2::new(x, base_y + wave)
            }
        };

        let pts: Vec<Pos2> = (0..=steps).map(|i| pt_at((i as f32) / (steps as f32))).collect();
        for i in 0..=steps {
            let t = (i as f32) / (steps as f32);
            let env = (t * std::f32::consts::PI).sin().powi(2);
            let alpha = (base_a * env).round() as u8;
            let cur = pts[i];
            let prev = pts[i.saturating_sub(1)];
            let next = pts[(i + 1).min(steps)];
            let dir = (next - prev).normalized();
            let norm = Vec2::new(-dir.y, dir.x);
            let hw = half_w * (0.4 + 0.6 * env);
            let col = if ribbon % 3 == 0 {
                Color32::from_rgba_unmultiplied(234, 200, 158, alpha)
            } else {
                Color32::from_rgba_unmultiplied(178, 134, 90, alpha)
            };
            let zero_edge = Color32::TRANSPARENT;
            // 3-vertex cross section (outer transparent -> center silk -> outer transparent) for soft feathering
            mesh.vertices.push(egui::epaint::Vertex {
                pos: cur + norm * hw,
                uv: egui::epaint::WHITE_UV,
                color: zero_edge,
            });
            mesh.vertices.push(egui::epaint::Vertex {
                pos: cur,
                uv: egui::epaint::WHITE_UV,
                color: col,
            });
            mesh.vertices.push(egui::epaint::Vertex {
                pos: cur - norm * hw,
                uv: egui::epaint::WHITE_UV,
                color: zero_edge,
            });
            if i < steps {
                let b = (i as u32) * 3;
                // upper feathered band
                mesh.add_triangle(b, b + 1, b + 3);
                mesh.add_triangle(b + 1, b + 4, b + 3);
                // lower feathered band
                mesh.add_triangle(b + 1, b + 2, b + 4);
                mesh.add_triangle(b + 2, b + 5, b + 4);
            }
        }
        p.add(Shape::mesh(mesh));
    }
}

fn sidebar_nav_button(ui: &mut Ui, icon: VectorIcon, label: &str, active: bool) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 36.0), Sense::click());
    let fill = if active {
        ACCENT_CYAN
    } else if resp.hovered() {
        Color32::from_rgb(32, 27, 23)
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let ic_col = if active { ON_PRIMARY } else { TEXT_MUTED };
    ui.painter().rect_filled(rect, Rounding::same(9.0), fill);
    if !active && resp.hovered() {
        ui.painter()
            .rect_stroke(rect, Rounding::same(9.0), Stroke::new(1.0_f32, BORDER_LINE));
    }
    let ir = Rect::from_center_size(Pos2::new(rect.left() + 18.0, rect.center().y), Vec2::new(14.0, 14.0));
    draw_vector_icon(ui.painter(), icon, ir, ic_col);
    ui.painter().text(
        Pos2::new(ir.right() + 9.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.8),
        fg,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn sidebar_util_button(ui: &mut Ui, icon: VectorIcon, label: &str, active: bool) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::click());
    let bg = if active {
        BG_CONTROL
    } else if resp.hovered() {
        Color32::from_rgb(29, 24, 20)
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, Rounding::same(8.0), bg);
    let col = if active || resp.hovered() { ACCENT_CYAN } else { TEXT_MUTED };
    let ir = Rect::from_center_size(Pos2::new(rect.left() + 16.0, rect.center().y), Vec2::new(13.0, 13.0));
    draw_vector_icon(ui.painter(), icon, ir, col);
    ui.painter().text(
        Pos2::new(ir.right() + 9.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.2),
        if active { TEXT_PRIMARY } else { TEXT_MUTED },
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

impl CenterStageApp {
    // -------------------------------------------------------------------------
    // CHANNELS & CONNECTED DEVICE VOLUMES CONSOLE
    // -------------------------------------------------------------------------
    fn render_channels_tab(&mut self, ui: &mut Ui) {
        let mut live_dirty = false;
        let mut persist_dirty = false;
        let split_fr = (self.settings.configured_speakers.iter().any(|p| p.role == SpeakerRole::FrontLeft)
            && self.settings.configured_speakers.iter().any(|p| p.role == SpeakerRole::FrontRight))
            || has_split_front_telemetry(&self.telemetry);

        self.render_volume_overlay_controls(ui, false);
        ui.add_space(5.0);

        ui.columns(2, |cols| {
            // Left Column: All Connected Windows Devices (Hardware Volume 0-100% + Mute + CenterStage Trim)
            studio_card(&mut cols[0], |ui| {
                ui.horizontal(|ui| {
                    let (bar_r, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                    ui.painter().rect_filled(bar_r, Rounding::same(1.5), ACCENT_CYAN);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Connected Device Volumes")
                            .size(14.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mob_cnt = self.devices.iter().filter(|d| d.is_mobile).count();
                        let mob_lbl = if mob_cnt > 0 {
                            format!("Mobile ({mob_cnt})")
                        } else {
                            "Mobile Phone".to_string()
                        };
                        if action_button(
                            ui,
                            Some(VectorIcon::Speakers),
                            &mob_lbl,
                            mob_cnt > 0,
                            if mob_cnt > 0 { STATUS_SUCCESS } else { ACCENT_CYAN },
                            "Connect a phone / tablet over Wi-Fi or USB as a wireless CenterStage speaker",
                        ) {
                            self.open_mobile_connect_modal();
                        }
                        if action_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Refresh",
                            false,
                            ACCENT_CYAN,
                            "Rescan active Windows audio devices and sync Windows volumes",
                        ) {
                            self.router.refresh_devices_async();
                            self.show_toast("Refreshing Windows audio devices…", false);
                        }
                        if action_button(
                            ui,
                            Some(VectorIcon::Unmute),
                            "Set All Windows 100%",
                            false,
                            ACCENT_AMBER,
                            "Unmute and set all connected Windows speakers to 100% volume",
                        ) {
                            let ids: Vec<String> = crate::profile_picker::clean_available_speakers(&self.devices)
                                .into_iter()
                                .map(|d| d.id)
                                .collect();
                            let cnt = ids.len();
                            for d in &mut self.devices {
                                if ids.iter().any(|id| d.id.eq_ignore_ascii_case(id)) {
                                    d.win_muted = false;
                                    d.win_volume_pct = 100;
                                }
                            }
                            self.router.unmute_render_endpoints_async(ids, 100);
                            self.show_toast(
                                format!("Setting Windows volume to 100% on {cnt} speaker(s)…"),
                                false,
                            );
                        }
                    });
                });
                ui.label(
                    RichText::new("Control each connected speaker's Windows hardware volume (0–100%) and per-device gain.")
                        .size(11.6)
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                let clean_devs = crate::profile_picker::clean_available_speakers(&self.devices);
                if clean_devs.is_empty() {
                    Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .inner_margin(Margin::same(14.0))
                        .rounding(Rounding::same(10.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("No active output speakers detected. Click Refresh or check Windows Sound.")
                                    .size(12.2)
                                    .color(TEXT_MUTED),
                            );
                        });
                } else {
                    for dev in &clean_devs {
                        let kind_txt = if dev.is_mobile {
                            "Mobile Wi-Fi"
                        } else if dev.is_bluetooth {
                            "Bluetooth"
                        } else if dev.is_laptop_hint {
                            "Built-in Laptop"
                        } else {
                            "Wired Output"
                        };
                        let ch_txt = if dev.channels == 1 {
                            "1-ch Mono".to_string()
                        } else if dev.channels >= 6 {
                            format!("{}-ch Surround", dev.channels)
                        } else {
                            format!("{}-ch", dev.channels.max(2))
                        };
                        let active_matches: Vec<&ActiveSpeakerStatus> = self
                            .telemetry
                            .active_speakers
                            .iter()
                            .filter(|s| s.device_id.eq_ignore_ascii_case(&dev.id))
                            .collect();
                        let roles_txt = if !active_matches.is_empty() {
                            active_matches
                                .iter()
                                .map(|s| s.role.short_label())
                                .collect::<Vec<_>>()
                                .join(" · ")
                        } else {
                            let cfg_roles: Vec<&str> = self
                                .settings
                                .configured_speakers
                                .iter()
                                .filter(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
                                .map(|p| p.role.short_label())
                                .collect();
                            if cfg_roles.is_empty() {
                                "Standby".to_string()
                            } else {
                                cfg_roles.join(" · ")
                            }
                        };
                        let live_lvl = active_matches
                            .iter()
                            .map(|s| s.level)
                            .fold(0.0_f64, f64::max);
                        let acc = if dev.is_mobile {
                            STATUS_SUCCESS
                        } else if dev.is_bluetooth {
                            ACCENT_AMBER
                        } else {
                            ACCENT_CYAN
                        };
                        let primary_role = active_matches
                            .first()
                            .map(|s| s.role)
                            .or_else(|| {
                                self.settings
                                    .configured_speakers
                                    .iter()
                                    .find(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
                                    .map(|p| p.role)
                            });

                        let win_pct = dev.win_volume_pct.clamp(0, 100);
                        let mut win_muted = dev.win_muted;

                        Frame::none()
                            .fill(BG_SUBCARD)
                            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                            .inner_margin(Margin::symmetric(12.0, 10.0))
                            .rounding(Rounding::same(11.0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let (dr, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                                    ui.painter().circle_filled(
                                        dr.center(),
                                        3.2,
                                        if win_muted { STATUS_RED } else { acc },
                                    );
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 1.0;
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(&dev.name)
                                                    .size(12.8)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                            if dev.is_default {
                                                Frame::none()
                                                    .fill(ACCENT_CYAN.linear_multiply(0.14))
                                                    .stroke(Stroke::new(0.8_f32, ACCENT_CYAN.linear_multiply(0.5)))
                                                    .inner_margin(Margin::symmetric(6.0, 1.5))
                                                    .rounding(Rounding::same(99.0))
                                                    .show(ui, |ui| {
                                                        ui.label(RichText::new("Default").size(9.5).color(ACCENT_CYAN));
                                                    });
                                            }
                                        });
                                        ui.label(
                                            RichText::new(format!("{kind_txt} · {ch_txt} · Assigned: {roles_txt}"))
                                                .size(10.8)
                                                .color(TEXT_MUTED),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let btn_lbl = if dev.is_mobile {
                                            if win_muted { "Muted (Phone)" } else { "Mute Phone" }
                                        } else if win_muted {
                                            "Muted (Win)"
                                        } else {
                                            "Mute Win"
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(btn_lbl)
                                                        .size(10.5)
                                                        .color(if win_muted { STATUS_RED } else { TEXT_PRIMARY }),
                                                )
                                                .fill(if win_muted {
                                                    STATUS_RED.linear_multiply(0.16)
                                                } else {
                                                    BG_CONTROL
                                                })
                                                .stroke(Stroke::new(0.9_f32, if win_muted { STATUS_RED } else { BORDER_LINE }))
                                                .rounding(Rounding::same(99.0))
                                                .min_size(Vec2::new(72.0, 24.0)),
                                            )
                                            .clicked()
                                        {
                                            let next_m = !win_muted;
                                            self.router.set_render_endpoint_mute_async(dev.id.clone(), next_m);
                                            win_muted = next_m;
                                            if let Some(d_mut) = self.devices.iter_mut().find(|x| x.id == dev.id) {
                                                d_mut.win_muted = next_m;
                                            }
                                        }
                                    });
                                });

                                if live_lvl > 0.002 {
                                    ui.add_space(4.0);
                                    let (mr, _) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 4.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect_filled(mr, Rounding::same(2.0), BG_WELL);
                                    let pct_bar = (live_lvl.sqrt() * 1.15).clamp(0.0, 1.0) as f32;
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(mr.min, Vec2::new(mr.width() * pct_bar, mr.height())),
                                        Rounding::same(2.0),
                                        acc,
                                    );
                                }

                                ui.add_space(6.0);
                                let mut win_f = win_pct as f32;
                                let vol_lbl = if dev.is_mobile {
                                    "Mobile Phone Volume"
                                } else {
                                    "Windows Device Volume"
                                };
                                let (wc, _) = studio_slider(
                                    ui,
                                    &format!("ch_dev_win_{}", dev.id),
                                    vol_lbl,
                                    &mut win_f,
                                    0.0..=100.0,
                                    100.0,
                                    if win_muted { TEXT_DIM } else { acc },
                                    if dev.is_mobile {
                                        "Wireless phone speaker playback volume (0% to 100%)"
                                    } else {
                                        "Direct Windows hardware speaker volume (0% to 100%)"
                                    },
                                    |v| format!("{:.0}%", v.round()),
                                );
                                if wc {
                                    let next_pct = win_f.round().clamp(0.0, 100.0) as i32;
                                    if next_pct != win_pct {
                                        let clear_mute = win_muted && next_pct > 0;
                                        self.router.set_render_endpoint_volume_pct_async(
                                            dev.id.clone(),
                                            next_pct,
                                            clear_mute,
                                        );
                                        if clear_mute {
                                            win_muted = false;
                                        }
                                        if let Some(d_mut) = self.devices.iter_mut().find(|x| x.id == dev.id) {
                                            d_mut.win_volume_pct = next_pct;
                                            d_mut.win_muted = win_muted;
                                        }
                                    }
                                }

                                // Also allow direct CenterStage dB trim per assigned device
                                if let Some(role) = primary_role {
                                    ui.add_space(4.0);
                                    let mut cs_db = lookup_saved_device_gain(&self.settings.device_gains_db, &dev.id)
                                        .unwrap_or_else(|| match role {
                                            SpeakerRole::Center => self.settings.center_gain_db,
                                            SpeakerRole::FrontRight if split_fr => self.settings.front_right_gain_db,
                                            SpeakerRole::RearLeft | SpeakerRole::SideLeft => self.settings.rear_gain_db,
                                            SpeakerRole::RearRight | SpeakerRole::SideRight => self.settings.rear_right_gain_db,
                                            SpeakerRole::Subwoofer => self.settings.woofer_gain_db,
                                            _ => self.settings.external_gain_db,
                                        }) as f32;
                                    let (tc, ts) = studio_slider(
                                        ui,
                                        &format!("ch_dev_trim_{}", dev.id),
                                        "CenterStage Boost / Trim",
                                        &mut cs_db,
                                        -24.0..=18.0,
                                        0.0,
                                        ACCENT_AMBER,
                                        "Additional CenterStage gain boost or trim on this device (-24 to +18 dB)",
                                        |v| format!("{:+.1} dB", v),
                                    );
                                    if tc || ts {
                                        let next_db = (cs_db as f64 * 10.0).round() / 10.0;
                                        apply_laptop_makeup_to_settings(
                                            &mut self.settings,
                                            &dev.id,
                                            role,
                                            next_db,
                                            split_fr,
                                        );
                                        if ts {
                                            persist_dirty = true;
                                        } else {
                                            live_dirty = true;
                                        }
                                    }
                                }
                            });
                        ui.add_space(8.0);
                    }
                }
            });

            // Right Column: All Discrete Surround Channel Levels + Master Volume
            studio_card(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    let (bar_r, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                    ui.painter().rect_filled(bar_r, Rounding::same(1.5), ACCENT_AMBER);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Surround Channel Levels")
                            .size(14.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if action_button(
                            ui,
                            Some(VectorIcon::Refresh),
                            "Reset 0 dB",
                            false,
                            ACCENT_AMBER,
                            "Reset all individual surround channel trims back to default levels",
                        ) {
                            self.settings.master_volume = 1.0;
                            self.settings.external_gain_db = 0.0;
                            self.settings.front_right_gain_db = 0.0;
                            self.settings.center_gain_db = 1.0;
                            self.settings.rear_gain_db = 0.0;
                            self.settings.rear_right_gain_db = 0.0;
                            self.settings.woofer_gain_db = 2.0;
                            self.settings.device_gains_db.clear();
                            persist_dirty = true;
                            self.show_toast("Reset all channel levels to default", false);
                        }
                    });
                });
                ui.label(
                    RichText::new("Fine-tune every surround channel separately while viewing live output meters.")
                        .size(11.6)
                        .color(TEXT_MUTED),
                );
                ui.add_space(5.0);

                // Master Volume Bar
                Frame::none()
                    .fill(BG_SUBCARD)
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                    .inner_margin(Margin::symmetric(12.0, 5.0))
                    .rounding(Rounding::same(10.0))
                    .show(ui, |ui| {
                        let mut mv_pct = (self.settings.master_volume * 100.0) as f32;
                        let (mc, ms) = studio_slider(
                            ui,
                            "ch_master_vol",
                            "Master Volume (All Channels)",
                            &mut mv_pct,
                            0.0..=125.0,
                            100.0,
                            ACCENT_CYAN,
                            "Overall master output volume scaling all connected speakers",
                            |v| format!("{:.0}%", v.round()),
                        );
                        if mc {
                            self.settings.master_volume = (mv_pct as f64 / 100.0).clamp(0.0, 1.25);
                            live_dirty = true;
                        }
                        if ms {
                            persist_dirty = true;
                        }
                    });

                ui.add_space(6.0);

                // 2x3 Grid of All Surround Channels
                ui.columns(2, |gcols| {
                    // Row 1 Col 0: Front Left (or Front L/R)
                    let (ld, pd) = channel_mixer_tile(
                        &mut gcols[0],
                        "ch_tile_fl",
                        if split_fr { "Front Left" } else { "Front L/R" },
                        0.0,
                        &mut self.settings.external_gain_db,
                        &mut self.settings.mute_external,
                        -24.0..=18.0,
                        self.telemetry.ext_left,
                        ACCENT_CYAN,
                        self.master_mute,
                        true,
                        None,
                        None,
                    );
                    live_dirty |= ld;
                    persist_dirty |= pd;

                    // Row 1 Col 1: Front Right
                    let (fr_label, fr_note) = if split_fr {
                        ("Front Right", None)
                    } else {
                        ("Front Right", Some("Linked L+R"))
                    };
                    let mut dummy_fr = self.settings.external_gain_db;
                    let fr_gain_ref = if split_fr {
                        &mut self.settings.front_right_gain_db
                    } else {
                        &mut dummy_fr
                    };
                    let fr_mute_ref = if split_fr {
                        &mut self.settings.mute_front_right
                    } else {
                        &mut self.settings.mute_external
                    };
                    let (ld, pd) = channel_mixer_tile(
                        &mut gcols[1],
                        "ch_tile_fr",
                        fr_label,
                        0.0,
                        fr_gain_ref,
                        fr_mute_ref,
                        -24.0..=18.0,
                        self.telemetry.ext_right,
                        ACCENT_CYAN,
                        self.master_mute,
                        true,
                        fr_note,
                        None,
                    );
                    if !split_fr && (ld || pd) {
                        self.settings.external_gain_db = dummy_fr;
                    }
                    live_dirty |= ld;
                    persist_dirty |= pd;

                    gcols[0].add_space(5.0);
                    gcols[1].add_space(5.0);

                    // Row 2 Col 0: Center (Dialogue)
                    let (ld, pd) = channel_mixer_tile(
                        &mut gcols[0],
                        "ch_tile_c",
                        "Center (Dialogue)",
                        1.0,
                        &mut self.settings.center_gain_db,
                        &mut self.settings.mute_laptop,
                        -24.0..=18.0,
                        self.telemetry.lap_left,
                        ACCENT_AMBER,
                        self.master_mute,
                        true,
                        None,
                        None,
                    );
                    live_dirty |= ld;
                    persist_dirty |= pd;

                    // Row 2 Col 1: Subwoofer / LFE
                    let mut sub_en = self.settings.enable_woofer;
                    let (ld, pd) = channel_mixer_tile(
                        &mut gcols[1],
                        "ch_tile_sub",
                        "Subwoofer / LFE",
                        2.0,
                        &mut self.settings.woofer_gain_db,
                        &mut self.settings.mute_woofer,
                        -24.0..=15.0,
                        self.telemetry.woofer_level,
                        ACCENT_AMBER,
                        self.master_mute,
                        sub_en,
                        None,
                        Some(("ch_sub_en", &mut sub_en)),
                    );
                    if sub_en != self.settings.enable_woofer {
                        self.settings.enable_woofer = sub_en;
                        persist_dirty = true;
                    }
                    live_dirty |= ld;
                    persist_dirty |= pd;

                    gcols[0].add_space(5.0);
                    gcols[1].add_space(5.0);

                    // Row 3 Col 0: Rear Left
                    let mut rear_en = self.settings.enable_rear;
                    let (ld, pd) = channel_mixer_tile(
                        &mut gcols[0],
                        "ch_tile_rl",
                        "Rear Left",
                        0.0,
                        &mut self.settings.rear_gain_db,
                        &mut self.settings.mute_rear,
                        -24.0..=15.0,
                        self.telemetry.rear_left,
                        ACCENT_CYAN,
                        self.master_mute,
                        rear_en,
                        None,
                        Some(("ch_rear_en", &mut rear_en)),
                    );
                    if rear_en != self.settings.enable_rear {
                        self.settings.enable_rear = rear_en;
                        persist_dirty = true;
                    }
                    live_dirty |= ld;
                    persist_dirty |= pd;

                    // Row 3 Col 1: Rear Right
                    let (ld, pd) = channel_mixer_tile(
                        &mut gcols[1],
                        "ch_tile_rr",
                        "Rear Right",
                        0.0,
                        &mut self.settings.rear_right_gain_db,
                        &mut self.settings.mute_rear_right,
                        -24.0..=15.0,
                        self.telemetry.rear_right,
                        ACCENT_CYAN,
                        self.master_mute,
                        self.settings.enable_rear,
                        if !self.settings.enable_rear { Some("Rear Off") } else { None },
                        None,
                    );
                    live_dirty |= ld;
                    persist_dirty |= pd;
                });
            });
        });

        if persist_dirty || live_dirty {
            for sp in &self.telemetry.active_speakers {
                if sp.device_id.is_empty() {
                    continue;
                }
                let val_db = match sp.role {
                    SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::MonoAll | SpeakerRole::MirrorAll => self.settings.external_gain_db,
                    SpeakerRole::FrontRight => {
                        if split_fr {
                            self.settings.front_right_gain_db
                        } else {
                            self.settings.external_gain_db
                        }
                    }
                    SpeakerRole::Center => self.settings.center_gain_db,
                    SpeakerRole::SideLeft | SpeakerRole::RearLeft => self.settings.rear_gain_db,
                    SpeakerRole::SideRight | SpeakerRole::RearRight => self.settings.rear_right_gain_db,
                    SpeakerRole::Subwoofer => self.settings.woofer_gain_db,
                };
                persist_device_gain_in_map(&mut self.settings.device_gains_db, &sp.device_id, val_db);
            }
            if persist_dirty {
                self.commit_settings(true);
            } else {
                self.commit_settings(false);
            }
        }
    }

    fn render_volume_overlay_controls(&mut self, ui: &mut Ui, full_presets: bool) {
        let hk_status = crate::hotkey_overlay::hotkey_status();
        let pad_v = if full_presets { 14.0 } else { 8.0 };
        Frame::none()
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_LINE))
            .inner_margin(Margin::symmetric(14.0, pad_v))
            .rounding(Rounding::same(12.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let (bar_r, _) = ui.allocate_exact_size(Vec2::new(3.0, 15.0), Sense::hover());
                    ui.painter().rect_filled(bar_r, Rounding::same(1.5), ACCENT_AMBER);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Quick Volume Overlay")
                            .size(13.2)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    let (badge_txt, badge_col) = if !self.settings.volume_overlay_enabled {
                        ("Disabled".to_string(), TEXT_DIM)
                    } else if hk_status.paused {
                        ("Listening...".to_string(), ACCENT_AMBER)
                    } else if hk_status.registered {
                        (format!("Active · {}", hk_status.active_hotkey), STATUS_SUCCESS)
                    } else if !hk_status.error.is_empty() {
                        ("Conflict".to_string(), STATUS_RED)
                    } else {
                        (hk_status.active_hotkey.clone(), TEXT_MUTED)
                    };
                    Frame::none()
                        .fill(badge_col.linear_multiply(0.14))
                        .stroke(Stroke::new(0.8_f32, badge_col.linear_multiply(0.55)))
                        .inner_margin(Margin::symmetric(7.0, 2.0))
                        .rounding(Rounding::same(99.0))
                        .show(ui, |ui| {
                            let resp = ui.label(RichText::new(badge_txt).size(10.0).strong().color(badge_col));
                            if !hk_status.error.is_empty() {
                                resp.on_hover_text(&hk_status.error);
                            }
                        });

                    if !full_presets {
                        let rec_lbl = if self.recording_overlay_hotkey {
                            "Press Ctrl/Alt+Key (Esc)..."
                        } else {
                            "Set Custom Key"
                        };
                        if action_button(
                            ui,
                            None,
                            rec_lbl,
                            self.recording_overlay_hotkey,
                            ACCENT_AMBER,
                            "Click, then press your custom shortcut (e.g. Ctrl+Shift+., Ctrl+Alt+V, or F9)",
                        ) {
                            self.recording_overlay_hotkey = !self.recording_overlay_hotkey;
                            crate::hotkey_overlay::set_recording_pause(self.recording_overlay_hotkey);
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut self.overlay_hotkey_draft)
                                .desired_width(102.0)
                                .hint_text("Ctrl+Shift+."),
                        );
                        if action_button(
                            ui,
                            Some(VectorIcon::Check),
                            "Apply",
                            false,
                            ACCENT_CYAN,
                            "Apply typed shortcut (e.g. Ctrl+Shift+., Ctrl+Alt+V, Alt+Shift+., F9)",
                        ) {
                            self.recording_overlay_hotkey = false;
                            let draft = self.overlay_hotkey_draft.clone();
                            match self.apply_overlay_hotkey_change(true, &draft) {
                                Ok(()) => {
                                    let cur = self.settings.volume_overlay_hotkey.clone();
                                    self.show_toast(format!("Overlay shortcut updated to {cur}"), false);
                                }
                                Err(err) => self.show_toast(err, true),
                            }
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut en = self.settings.volume_overlay_enabled;
                        if toggle_switch(
                            ui,
                            if full_presets { "ov_en_adv" } else { "ov_en_ch" },
                            &mut en,
                            ACCENT_CYAN,
                            "Enable or disable the global Quick Volume Overlay shortcut",
                        ) {
                            let cur = self.settings.volume_overlay_hotkey.clone();
                            if let Err(e) = self.apply_overlay_hotkey_change(en, &cur) {
                                self.show_toast(e, true);
                            } else {
                                self.show_toast(
                                    if en {
                                        format!("Quick Volume Overlay enabled ({})", self.settings.volume_overlay_hotkey)
                                    } else {
                                        "Quick Volume Overlay disabled".to_string()
                                    },
                                    false,
                                );
                            }
                        }
                        ui.label(RichText::new("Enable").size(11.2).color(TEXT_MUTED));
                        ui.add_space(4.0);
                        if action_button(
                            ui,
                            Some(VectorIcon::Sliders),
                            "Preview",
                            false,
                            ACCENT_CYAN,
                            "Open the floating Quick Volume Overlay right now",
                        ) {
                            crate::hotkey_overlay::open_overlay_now();
                        }
                    });
                });

                if full_presets {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Pop up a compact volume widget for all connected speakers over Chrome, YouTube, VLC, or desktop.")
                            .size(11.3)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let rec_lbl = if self.recording_overlay_hotkey {
                            "Listening... Press Ctrl/Alt + Key (Esc cancels)"
                        } else {
                            "Set Custom Key"
                        };
                        if action_button(
                            ui,
                            None,
                            rec_lbl,
                            self.recording_overlay_hotkey,
                            ACCENT_AMBER,
                            "Click, then press your preferred shortcut (e.g. Ctrl+Shift+., Ctrl+Alt+V, or F9)",
                        ) {
                            self.recording_overlay_hotkey = !self.recording_overlay_hotkey;
                            crate::hotkey_overlay::set_recording_pause(self.recording_overlay_hotkey);
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut self.overlay_hotkey_draft)
                                .desired_width(126.0)
                                .hint_text("Ctrl+Shift+."),
                        );
                        if action_button(
                            ui,
                            Some(VectorIcon::Check),
                            "Apply",
                            false,
                            ACCENT_CYAN,
                            "Apply typed custom shortcut (examples: Ctrl+Shift+., Ctrl+Alt+V, Alt+Shift+., F9)",
                        ) {
                            self.recording_overlay_hotkey = false;
                            let draft = self.overlay_hotkey_draft.clone();
                            match self.apply_overlay_hotkey_change(true, &draft) {
                                Ok(()) => {
                                    let cur = self.settings.volume_overlay_hotkey.clone();
                                    self.show_toast(format!("Overlay shortcut updated to {cur}"), false);
                                }
                                Err(err) => self.show_toast(err, true),
                            }
                        }
                        ui.add_space(4.0);
                        for preset in ["Ctrl+Shift+.", "Ctrl+Alt+V", "Alt+Shift+.", "F9"] {
                            let is_cur = self.settings.volume_overlay_hotkey.eq_ignore_ascii_case(preset);
                            if action_button(
                                ui,
                                None,
                                preset,
                                is_cur,
                                ACCENT_AMBER,
                                &format!("Set shortcut to {preset}"),
                            ) {
                                self.recording_overlay_hotkey = false;
                                if let Err(err) = self.apply_overlay_hotkey_change(true, preset) {
                                    self.show_toast(err, true);
                                } else {
                                    self.show_toast(format!("Overlay shortcut set to {preset}"), false);
                                }
                            }
                        }
                    });
                }

                if !hk_status.error.is_empty() && self.settings.volume_overlay_enabled && !hk_status.paused {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(&hk_status.error)
                            .size(10.8)
                            .color(STATUS_RED),
                    );
                }
            });
    }
}

#[allow(clippy::too_many_arguments)]
fn channel_mixer_tile(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    default_db: f64,
    gain_db: &mut f64,
    mute: &mut bool,
    range_db: std::ops::RangeInclusive<f64>,
    level: f64,
    accent: Color32,
    master_mute: bool,
    enabled: bool,
    tag_note: Option<&str>,
    enable_toggle: Option<(&str, &mut bool)>,
) -> (bool, bool) {
    let mut changed = false;
    let mut stopped = false;
    let is_muted = master_mute || *mute || !enabled;
    let eff_acc = if is_muted { TEXT_DIM } else { accent };

    Frame::none()
        .fill(BG_SUBCARD)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::symmetric(10.0, 5.0))
        .rounding(Rounding::same(10.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dr, _) = ui.allocate_exact_size(Vec2::splat(6.0), Sense::hover());
                ui.painter().circle_filled(dr.center(), 2.8, eff_acc);
                ui.label(
                    RichText::new(label)
                        .size(12.2)
                        .strong()
                        .color(if is_muted { TEXT_MUTED } else { TEXT_PRIMARY }),
                );
                if let Some(note) = tag_note {
                    ui.label(RichText::new(format!("({note})")).size(10.0).color(TEXT_DIM));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let m_btn = ui
                        .add(
                            egui::Button::new(
                                RichText::new(if *mute { "Muted" } else { "Mute" })
                                    .size(10.0)
                                    .color(if *mute { STATUS_RED } else { TEXT_MUTED }),
                            )
                            .fill(if *mute {
                                STATUS_RED.linear_multiply(0.18)
                            } else {
                                BG_CONTROL
                            })
                            .stroke(Stroke::new(0.8_f32, if *mute { STATUS_RED } else { BORDER_LINE }))
                            .rounding(Rounding::same(99.0))
                            .min_size(Vec2::new(42.0, 20.0)),
                        );
                    if m_btn.clicked() {
                        *mute = !*mute;
                        stopped = true;
                    }
                    if let Some((tog_salt, tog_ref)) = enable_toggle {
                        toggle_switch(ui, tog_salt, tog_ref, accent, "Enable or bypass this surround channel");
                    }
                });
            });

            ui.add_space(2.0);
            let (mr, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 4.0), Sense::hover());
            ui.painter().rect_filled(mr, Rounding::same(2.0), BG_WELL);
            if !is_muted && level > 0.002 {
                let pct = (level.sqrt() * 1.15).clamp(0.0, 1.0) as f32;
                ui.painter().rect_filled(
                    Rect::from_min_size(mr.min, Vec2::new(mr.width() * pct, mr.height())),
                    Rounding::same(2.0),
                    eff_acc,
                );
            }

            ui.add_space(2.0);
            let mut v = *gain_db as f32;
            let (c, s) = studio_slider(
                ui,
                id_salt,
                "Level",
                &mut v,
                (*range_db.start() as f32)..=(*range_db.end() as f32),
                default_db as f32,
                eff_acc,
                &format!("{label} channel level"),
                |val| {
                    if *mute {
                        "Muted".to_string()
                    } else if !enabled {
                        "Off".to_string()
                    } else {
                        format!("{:+.1} dB", val)
                    }
                },
            );
            if c {
                *gain_db = (v as f64 * 10.0).round() / 10.0;
                changed = true;
            }
            if s {
                stopped = true;
            }
        });

    (changed, stopped)
}

fn nav_pill_button(ui: &mut Ui, icon: VectorIcon, label: &str, active: bool) -> bool {
    let text_col = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let ic_col = if active { ON_PRIMARY } else { TEXT_MUTED };
    let font = FontId::proportional(12.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, text_col);
    let w = 14.0 + 6.0 + galley.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());

    let fill = if active {
        ACCENT_CYAN
    } else if resp.hovered() {
        BG_CONTROL
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, Rounding::same(99.0), fill);
    if resp.has_focus() {
        ui.painter()
            .rect_stroke(rect, Rounding::same(99.0), Stroke::new(1.5_f32, ACCENT_CYAN));
    }

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 18.0, rect.center().y),
        Vec2::new(13.0, 13.0),
    );
    draw_vector_icon(ui.painter(), icon, icon_rect, ic_col);
    let text_pos = Pos2::new(icon_rect.right() + 6.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_col);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn master_volume_knob(ui: &mut Ui, pct: &mut f32, muted: bool) -> (bool, bool) {
    let mut changed = false;
    let mut stopped = false;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let lbl_col = if muted { STATUS_RED } else { TEXT_PRIMARY };
        let pct_resp = ui.label(
            RichText::new(format!("{:.0}%", *pct))
                .size(12.0)
                .strong()
                .family(FontFamily::Monospace)
                .color(lbl_col),
        );

        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click_and_drag());
        if resp.double_clicked() {
            *pct = 100.0;
            changed = true;
            stopped = true;
        } else if resp.dragged() {
            let delta = resp.drag_delta();
            let d = (-delta.y + delta.x) * 0.7;
            *pct = (*pct + d).clamp(0.0, 100.0);
            changed = true;
        }
        if resp.drag_stopped() {
            stopped = true;
        }
        if resp.hovered() {
            let scroll = ui.ctx().input(|i| i.raw_scroll_delta.y);
            if scroll.abs() > 0.5 {
                *pct = (*pct + scroll.signum() * 4.0).clamp(0.0, 100.0);
                changed = true;
                stopped = true;
            }
        }

        let c = rect.center();
        let rad = 11.5_f32;
        let p = ui.painter();
        p.circle_filled(c, rad + 1.0, BG_CARD_LOW);
        p.circle_stroke(c, rad, Stroke::new(2.2_f32, Color32::from_rgb(56, 48, 41)));

        let norm = (*pct / 100.0).clamp(0.0, 1.0);
        let arc_col = if muted { STATUS_RED } else { ACCENT_CYAN };
        if norm > 0.01 {
            let segs = ((norm * 28.0).ceil() as usize).max(2);
            let a0 = -std::f32::consts::FRAC_PI_2;
            let sweep = norm * std::f32::consts::TAU;
            let pts: Vec<Pos2> = (0..=segs)
                .map(|i| {
                    let a = a0 + sweep * (i as f32) / (segs as f32);
                    Pos2::new(c.x + a.cos() * rad, c.y + a.sin() * rad)
                })
                .collect();
            p.add(Shape::line(pts, Stroke::new(2.4_f32, arc_col)));
        }
        if resp.hovered() || resp.dragged() {
            p.circle_stroke(c, rad + 2.5, Stroke::new(1.0_f32, arc_col.linear_multiply(0.5)));
        }
        dark_tooltip(
            resp.union(pct_resp),
            "Master Volume: drag up/down or scroll to adjust (double-click to reset to 100%)",
        );
    });

    (changed, stopped)
}

fn pill_chrome_button(
    ui: &mut Ui,
    icon: Option<VectorIcon>,
    label: &str,
    active: bool,
    accent: Color32,
    tooltip: &str,
) -> bool {
    let text_col = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let ic_col = if active { ON_PRIMARY } else { accent };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(11.8), text_col);
    let icon_space = if icon.is_some() { 18.0 } else { 0.0 };
    let w = icon_space + galley.size().x + 24.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());

    let fill = if active {
        accent
    } else if resp.hovered() {
        BG_HOVER
    } else {
        BG_CARD_LOW
    };
    let border = if active || resp.hovered() { accent } else { BORDER_LINE };
    ui.painter().rect_filled(rect, Rounding::same(99.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(99.0), Stroke::new(1.0_f32, border));

    let mut x = rect.left() + 12.0;
    if let Some(ic) = icon {
        let ir = Rect::from_center_size(Pos2::new(x + 6.0, rect.center().y), Vec2::new(12.5, 12.5));
        draw_vector_icon(ui.painter(), ic, ir, ic_col);
        x += 18.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
        galley,
        text_col,
    );
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

pub(crate) fn action_button(
    ui: &mut Ui,
    icon: Option<VectorIcon>,
    label: &str,
    active: bool,
    accent: Color32,
    tooltip: &str,
) -> bool {
    let text_col = if active { ON_PRIMARY } else { TEXT_PRIMARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), text_col);
    let icon_space = if icon.is_some() { 18.0 } else { 0.0 };
    let w = icon_space + galley.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());

    let fill = if active {
        accent
    } else if resp.hovered() {
        BG_HOVER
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
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

pub(crate) fn primary_button(ui: &mut Ui, icon: Option<VectorIcon>, label: &str, accent: Color32) -> bool {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), ON_PRIMARY);
    let icon_space = if icon.is_some() { 18.0 } else { 0.0 };
    let w = icon_space + galley.size().x + 24.0;
    primary_button_wide(ui, w, icon, label, accent)
}

fn primary_button_wide(
    ui: &mut Ui,
    w: f32,
    icon: Option<VectorIcon>,
    label: &str,
    accent: Color32,
) -> bool {
    let fg = ON_PRIMARY;
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), fg);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::click());
    let fill = if resp.hovered() {
        accent.linear_multiply(1.08)
    } else {
        accent
    };
    let text_c = fg;
    ui.painter().rect_filled(rect, Rounding::same(99.0), fill);
    let content_w = if icon.is_some() { 18.0 } else { 0.0 } + galley.size().x;
    let mut x = rect.center().x - content_w * 0.5;
    if let Some(ic) = icon {
        let ir = Rect::from_center_size(Pos2::new(x + 6.0, rect.center().y), Vec2::new(12.0, 12.0));
        draw_vector_icon(ui.painter(), ic, ir, text_c);
        x += 18.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
        galley,
        text_c,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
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
        .layout_no_wrap(label.to_string(), FontId::proportional(11.8), text_col);
    let w = 18.0 + galley.size().x + 24.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), Sense::click());
    let fill = if active {
        STATUS_RED
    } else if resp.hovered() {
        Color32::from_rgb(48, 28, 26)
    } else {
        BG_CARD_LOW
    };
    let border = if active || resp.hovered() { STATUS_RED } else { BORDER_LINE };
    ui.painter().rect_filled(rect, Rounding::same(99.0), fill);
    ui.painter()
        .rect_stroke(rect, Rounding::same(99.0), Stroke::new(1.0_f32, border));
    let ir = Rect::from_center_size(Pos2::new(rect.left() + 17.0, rect.center().y), Vec2::new(12.0, 12.0));
    draw_vector_icon(ui.painter(), icon, ir, text_col);
    ui.painter().galley(
        Pos2::new(rect.left() + 29.0, rect.center().y - galley.size().y * 0.5),
        galley,
        text_col,
    );
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn icon_only_button(ui: &mut Ui, icon: VectorIcon, tooltip: &str, accent: Color32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(28.0, 28.0), Sense::click());
    let fill = if resp.hovered() {
        BG_CONTROL
    } else {
        BG_CARD_LOW
    };
    let border = if resp.hovered() { accent } else { BORDER_LINE };
    ui.painter().circle_filled(rect.center(), 13.5_f32, fill);
    ui.painter()
        .circle_stroke(rect.center(), 13.5_f32, Stroke::new(1.0_f32, border));
    draw_vector_icon(
        ui.painter(),
        icon,
        Rect::from_center_size(rect.center(), Vec2::new(12.0, 12.0)),
        if resp.hovered() { accent } else { TEXT_MUTED },
    );
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn info_icon_button(ui: &mut Ui, active: bool, tooltip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::click());
    let col = if active || resp.hovered() { ACCENT_CYAN } else { TEXT_MUTED };
    ui.painter()
        .rect_filled(rect, Rounding::same(6.0), if active { BG_CONTROL } else { Color32::TRANSPARENT });
    let ir = Rect::from_center_size(rect.center(), Vec2::new(13.0, 13.0));
    draw_vector_icon(ui.painter(), VectorIcon::Info, ir, col);
    let clicked = resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn toggle_switch(ui: &mut Ui, id_salt: &str, val: &mut bool, accent: Color32, tooltip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(40.0, 22.0), Sense::click());
    let anim = ui.ctx().animate_bool(Id::new(id_salt), *val);
    let track_bg = if *val {
        Color32::from_rgb(220, 180, 130)
    } else {
        BG_CONTROL
    };
    let track_rect = Rect::from_center_size(rect.center(), Vec2::new(38.0, 21.0));
    ui.painter().rect_filled(track_rect, Rounding::same(10.5), track_bg);
    ui.painter().rect_stroke(
        track_rect,
        Rounding::same(10.5),
        Stroke::new(1.0_f32, if resp.hovered() { accent } else { BORDER_LINE }),
    );
    let knob_x = egui::lerp((track_rect.left() + 10.5)..=(track_rect.right() - 10.5), anim);
    ui.painter()
        .circle_filled(Pos2::new(knob_x, track_rect.center().y), 7.5_f32, TEXT_PRIMARY);

    let mut changed = false;
    if resp.clicked() {
        *val = !*val;
        changed = true;
    }
    dark_tooltip(resp, tooltip);
    changed
}

fn segmented_3_icons(
    ui: &mut Ui,
    items: [(Option<VectorIcon>, &str); 3],
    selected: usize,
    accent: Color32,
    mut on_pick: impl FnMut(usize),
) {
    Frame::none()
        .fill(BG_CARD_LOW)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::same(3.0))
        .rounding(Rounding::same(99.0))
        .show(ui, |ui| {
            let total_w = ui.available_width().max(150.0);
            let btn_w = ((total_w - 8.0) / 3.0).max(46.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (i, (ic_opt, lbl)) in items.iter().enumerate() {
                    let act = i == selected;
                    let fill = if act { accent } else { Color32::TRANSPARENT };
                    let tc = if act { ON_PRIMARY } else { TEXT_PRIMARY };
                    let ic_col = if act { ON_PRIMARY } else { TEXT_MUTED };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(btn_w, 29.0), Sense::click());
                    let bg = if !act && resp.hovered() { BG_CONTROL } else { fill };
                    ui.painter().rect_filled(rect, Rounding::same(99.0), bg);

                    let galley = ui
                        .painter()
                        .layout_no_wrap((*lbl).to_string(), FontId::proportional(11.6), tc);
                    let content_w = if ic_opt.is_some() { 16.0 } else { 0.0 } + galley.size().x;
                    let mut x = rect.center().x - content_w * 0.5;
                    if let Some(ic) = ic_opt {
                        let ir = Rect::from_center_size(
                            Pos2::new(x + 5.5, rect.center().y),
                            Vec2::new(11.5, 11.5),
                        );
                        draw_vector_icon(ui.painter(), *ic, ir, ic_col);
                        x += 16.0;
                    }
                    ui.painter().galley(
                        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
                        galley,
                        tc,
                    );
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        on_pick(i);
                    }
                }
            });
        });
}

#[allow(dead_code)]
fn segmented_3(
    ui: &mut Ui,
    labels: [&str; 3],
    selected: usize,
    accent: Color32,
    on_pick: impl FnMut(usize),
) {
    segmented_3_icons(
        ui,
        [(None, labels[0]), (None, labels[1]), (None, labels[2])],
        selected,
        accent,
        on_pick,
    );
}

fn studio_slider_track(
    ui: &mut Ui,
    id_salt: &str,
    val: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default_val: f32,
    accent: Color32,
    tooltip: &str,
    row_h: f32,
    thumb_r: f32,
) -> (bool, bool) {
    let mut changed = false;
    let mut stopped = false;

    let w = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click_and_drag());
    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(1e-5);

    if resp.double_clicked() {
        *val = default_val.clamp(min, max);
        changed = true;
        stopped = true;
    } else if resp.dragged() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let pad = (thumb_r + 1.5).max(5.0);
            let t = ((pos.x - (rect.left() + pad)) / (rect.width() - pad * 2.0).max(1.0))
                .clamp(0.0, 1.0);
            *val = min + t * span;
            changed = true;
        }
    }
    if resp.drag_stopped() {
        stopped = true;
    }
    let tip_full = format!("{tooltip}\nDouble-click to reset to default");
    dark_tooltip(resp.clone(), &tip_full);

    let p = ui.painter_at(rect);
    let pad = (thumb_r + 1.5).max(5.0);
    let half_track = if row_h < 16.0 { 2.2 } else { 3.0 };
    let track_rect = Rect::from_min_max(
        Pos2::new(rect.left() + pad, rect.center().y - half_track),
        Pos2::new(rect.right() - pad, rect.center().y + half_track),
    );
    p.rect_filled(track_rect, Rounding::same(half_track), BG_WELL);

    let norm = ((*val - min) / span).clamp(0.0, 1.0);
    let fill_right = egui::lerp(track_rect.left()..=track_rect.right(), norm);
    let fill_rect = Rect::from_min_max(
        track_rect.min,
        Pos2::new(fill_right, track_rect.max.y),
    );
    p.rect_filled(fill_rect, Rounding::same(half_track), accent.linear_multiply(0.9));

    let thumb = Pos2::new(fill_right, rect.center().y);
    if resp.hovered() || resp.dragged() {
        p.circle_filled(thumb, thumb_r + 3.5, accent.linear_multiply(0.24));
    }
    p.circle_filled(thumb, thumb_r, TEXT_PRIMARY);
    p.circle_stroke(thumb, thumb_r, Stroke::new(1.8_f32, accent));

    let _ = id_salt;
    (changed, stopped)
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
            let lbl_resp = ui.label(RichText::new(label).size(12.5).color(TEXT_MUTED));
            dark_tooltip(lbl_resp, tooltip);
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

        let (c, s) = studio_slider_track(ui, id_salt, val, range, default_val, accent, tooltip, 20.0, 6.5);
        changed = c;
        stopped = s;
    });

    (changed, stopped)
}

fn desired_mode_for_state(
    tab: NavTab,
    in_modal_wizard: bool,
    cal_running: bool,
    manual_tone_playing: bool,
    media_loaded: bool,
) -> &'static str {
    if in_modal_wizard {
        return if manual_tone_playing { "test" } else { "live" };
    }
    match tab {
        NavTab::RoutingMedia if media_loaded => "media",
        NavTab::TestSync if cal_running || manual_tone_playing => "test",
        _ => "live",
    }
}

fn latency_mode_name(mode: &str) -> &'static str {
    match mode {
        "low" | "ultra" => "Ultra-Low",
        "smooth" | "safe" => "Smooth",
        _ => "Balanced",
    }
}

fn render_test_locked_pill(ui: &mut Ui) -> bool {
    Frame::none()
        .fill(ACCENT_AMBER.linear_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER.linear_multiply(0.55)))
        .inner_margin(Margin::symmetric(8.0, 2.0))
        .rounding(Rounding::same(99.0))
        .show(ui, |ui| {
            ui.label(
                RichText::new("Locked by Test")
                    .size(10.3)
                    .strong()
                    .color(ACCENT_AMBER),
            )
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Calibrated & locked by 30s Test — click to unlock (changing calibrated settings may affect your audio experience)")
        .clicked()
}

fn set_matrix_cell(m: &mut RoutingMatrix, row: usize, col: usize, value: f64) {
    let mix = match row {
        0 => &mut m.ext_left,
        1 => &mut m.ext_right,
        2 => &mut m.lap_left,
        3 => &mut m.lap_right,
        4 => &mut m.rear_left,
        5 => &mut m.rear_right,
        6 => &mut m.woofer,
        _ => return,
    };
    let v = value.clamp(0.0, 1.0);
    match col {
        0 => mix.fl = v,
        1 => mix.fr = v,
        2 => mix.fc = v,
        3 => mix.lfe = v,
        4 => mix.sl = v,
        5 => mix.sr = v,
        6 => mix.bl = v,
        7 => mix.br = v,
        _ => {}
    }
}

fn apply_calibrated_override_action(
    s: &mut AppSettings,
    action: CalibratedOverrideAction,
    unlock: bool,
) {
    if unlock {
        s.test_calibration_locked = false;
    }
    match action {
        CalibratedOverrideAction::SetLatencyMode(m) => s.latency_mode = m,
        CalibratedOverrideAction::SetAutoAlign(en) => s.auto_sync_enabled = en,
        CalibratedOverrideAction::SetChannelDelayTrim { channel, next_ms } => match channel {
            DelayTrimChannel::External => s.external_delay_ms = next_ms,
            DelayTrimChannel::Center => s.laptop_delay_ms = next_ms,
            DelayTrimChannel::Rear => {
                s.rear_delay_ms = next_ms;
                if !s.rear_right_device_id.is_empty() {
                    s.rear_right_delay_ms = next_ms;
                }
            }
            DelayTrimChannel::Woofer => s.woofer_delay_ms = next_ms,
        },
        CalibratedOverrideAction::NudgeBtOffset { bt_id, delta_ms } => {
            let cur = s
                .calibrated_device_offsets_ms
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&bt_id))
                .map(|(_, &v)| v)
                .unwrap_or(220.0);
            s.calibrated_device_offsets_ms
                .insert(bt_id, (cur + delta_ms).clamp(0.0, 420.0));
            s.auto_sync_enabled = true;
        }
        CalibratedOverrideAction::SetBtOffsetExact { bt_id, next_ms } => {
            s.calibrated_device_offsets_ms
                .insert(bt_id, next_ms.clamp(0.0, 420.0));
            s.auto_sync_enabled = true;
        }
        CalibratedOverrideAction::SetMobileTrim { mob_id, trim_ms } => {
            let key = format!("mobile_trim::{mob_id}");
            let next = (trim_ms.clamp(-250.0, 250.0) * 10.0).round() / 10.0;
            s.calibrated_device_offsets_ms.insert(key, next);
            s.auto_sync_enabled = true;
        }
        CalibratedOverrideAction::NudgeMobileTrim { mob_id, delta_ms } => {
            let key = format!("mobile_trim::{mob_id}");
            let cur = s
                .calibrated_device_offsets_ms
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&key))
                .map(|(_, &v)| v)
                .unwrap_or(0.0);
            let next = ((cur + delta_ms).clamp(-250.0, 250.0) * 10.0).round() / 10.0;
            s.calibrated_device_offsets_ms.insert(key, next);
            s.auto_sync_enabled = true;
        }
        CalibratedOverrideAction::SetWooferCrossoverHz(xo) => {
            s.woofer_crossover_hz = xo.clamp(40.0, 220.0);
        }
        CalibratedOverrideAction::SetStrictSubOnly(en) => {
            s.strict_sub_only = en;
            if en && s.woofer_crossover_hz > 105.0 {
                s.woofer_crossover_hz = 88.0;
            }
        }
        CalibratedOverrideAction::SetRoutingPreset(choice) => {
            apply_routing_preset_to_settings(s, choice);
        }
        CalibratedOverrideAction::SetCenterBleed(b) => {
            s.center_bleed_ext = b;
            s.matrix.ext_left.fc = b;
            s.matrix.ext_right.fc = b;
        }
        CalibratedOverrideAction::SetMatrixCell { row, col, value } => {
            set_matrix_cell(&mut s.matrix, row, col, value);
        }
        CalibratedOverrideAction::UnlockOnly => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_nudge_row(
    ui: &mut Ui,
    role: &str,
    applied_ms: f64,
    path_ms: f64,
    trim_ms: &mut f64,
    auto_align_ms: f64,
    accent: Color32,
    show_tech: bool,
) -> bool {
    let mut dirty = false;
    Frame::none()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::symmetric(10.0, 6.0))
        .rounding(Rounding::same(8.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(role).size(12.0).strong().color(accent));
                        ui.label(
                            RichText::new(format!("{:.1} ms applied", applied_ms))
                                .size(12.0)
                                .family(FontFamily::Monospace)
                                .color(TEXT_PRIMARY),
                        );
                    });
                    let sub = if show_tech {
                        format!("Hardware path {:.1} ms  |  Trim {:+.1} ms", path_ms, *trim_ms)
                    } else if path_ms > 45.0 && applied_ms < 0.5 {
                        format!("Slowest floor (~{:.0} ms wireless path)", path_ms)
                    } else if applied_ms > 0.5 {
                        "Delayed cleanly to align with slowest speaker".to_string()
                    } else {
                        "Instant direct path (0.0 ms added)".to_string()
                    };
                    ui.label(RichText::new(sub).size(10.5).color(TEXT_MUTED));
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let min_trim = -auto_align_ms;
                    if action_button(ui, None, "+5", false, accent, "Add 5 ms delay") {
                        *trim_ms = (*trim_ms + 5.0).min(450.0);
                        dirty = true;
                    }
                    if action_button(ui, None, "+1", false, accent, "Add 1 ms fine delay") {
                        *trim_ms = (*trim_ms + 1.0).min(450.0);
                        dirty = true;
                    }
                    if action_button(ui, None, "-1", false, TEXT_MUTED, "Subtract 1 ms fine delay") {
                        *trim_ms = (*trim_ms - 1.0).max(min_trim);
                        dirty = true;
                    }
                    if action_button(ui, None, "-5", false, TEXT_MUTED, "Subtract 5 ms delay") {
                        *trim_ms = (*trim_ms - 5.0).max(min_trim);
                        dirty = true;
                    }
                });
            });
        });
    dirty
}

fn extra_active_speakers(t: &EngineTelemetry) -> Vec<&ActiveSpeakerStatus> {
    t.active_speakers
        .iter()
        .filter(|sp| {
            sp.role == SpeakerRole::MirrorAll
                && !sp.device_id.is_empty()
                && !sp.device_id.eq_ignore_ascii_case(&t.active_external_id)
                && !sp.device_id.eq_ignore_ascii_case(&t.active_center_id)
                && !sp.device_id.eq_ignore_ascii_case(&t.active_rear_id)
                && !sp.device_id.eq_ignore_ascii_case(&t.active_rear_right_id)
                && !sp.device_id.eq_ignore_ascii_case(&t.active_woofer_id)
        })
        .collect()
}

fn connected_physical_count(t: &EngineTelemetry, s: &AppSettings) -> usize {
    if !t.active_speakers.is_empty() {
        return t.active_speakers.len();
    }
    let mut n = 0usize;
    if !t.active_external_id.is_empty() { n += 1; }
    if !t.active_center_id.is_empty() { n += 1; }
    if s.enable_rear && !t.active_rear_id.is_empty() { n += 1; }
    if s.enable_rear && !t.active_rear_right_id.is_empty() { n += 1; }
    if s.enable_woofer && !t.active_woofer_id.is_empty() { n += 1; }
    n
}

fn any_bt_connected(t: &EngineTelemetry, s: &AppSettings, devs: &[AudioDeviceInfo]) -> bool {
    if t.any_bt_active || t.active_speakers.iter().any(|sp| sp.is_bluetooth) {
        return true;
    }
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

#[derive(Clone, Debug)]
struct ListenStageCard {
    slot: SelectedSpeaker,
    device_id: String,
    device_name: String,
    role_badge: String,
    level: f64,
    split_front_right: bool,
    accent: Color32,
}

fn persist_device_gain_in_map(map: &mut BTreeMap<String, f64>, dev_id: &str, gain_db: f64) {
    if dev_id.trim().is_empty() {
        return;
    }
    let clamped = gain_db.clamp(-24.0, 15.0);
    if let Some(existing) = map.keys().find(|k| k.eq_ignore_ascii_case(dev_id)).cloned() {
        map.insert(existing, clamped);
    } else {
        map.insert(dev_id.to_ascii_lowercase(), clamped);
    }
}

fn lookup_saved_device_gain(map: &BTreeMap<String, f64>, dev_id: &str) -> Option<f64> {
    if dev_id.is_empty() {
        return None;
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(dev_id))
        .map(|(_, &v)| v.clamp(-24.0, 15.0))
}

fn apply_recommended_defaults_to_settings(s: &mut AppSettings) {
    s.laptop_role_unlocked = false;
    s.laptop_speaker_role = SpeakerRole::Center;
    s.allow_multi_bt = true;
    s.multi_bt_default_v2 = true;
    s.virtual_master_output = false;
    s.external_delay_ms = 0.0;
    s.laptop_delay_ms = 0.0;
    s.rear_delay_ms = 0.0;
    s.rear_right_delay_ms = 0.0;
    s.woofer_delay_ms = 0.0;
}

/// First launch (`!device_configured`) opens the instruction screen before Speaker Profile setup.
/// Returning launches open Speaker Profile directly when `ask_profile_on_launch` is enabled.
fn compute_initial_onboarding_visibility(settings: &AppSettings) -> (bool, bool) {
    if !settings.seen_instruction_screen || !settings.device_configured {
        (true, false)
    } else if settings.ask_profile_on_launch {
        (false, true)
    } else {
        (false, false)
    }
}

/// Hides navigation sidebars, tabs, footer, and extra panels during active testing or while
/// awaiting the user to click "Next: Open Mixer ->" at the end of a focused test run.
fn is_focused_testing_active(
    active_tab_is_test: bool,
    focused_test_flow: bool,
    running_30s: bool,
) -> bool {
    running_30s || (active_tab_is_test && focused_test_flow)
}

fn has_split_front_telemetry(t: &EngineTelemetry) -> bool {
    t.active_speakers.iter().any(|s| s.role == SpeakerRole::FrontLeft)
        && t.active_speakers.iter().any(|s| s.role == SpeakerRole::FrontRight)
}

fn build_listen_stage_cards(t: &EngineTelemetry, s: &AppSettings) -> Vec<ListenStageCard> {
    if !t.active_speakers.is_empty() {
        let split_fr = has_split_front_telemetry(t);
        let mut cards = Vec::with_capacity(t.active_speakers.len() + 1);
        for sp in &t.active_speakers {
            let bus_suffix = match sp.output_bus {
                OutputBus::Left => " [L]",
                OutputBus::Right => " [R]",
                OutputBus::Both => "",
            };
            match sp.role {
                SpeakerRole::FrontLR | SpeakerRole::MirrorAll => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::ExtLeft,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: format!("Front Left{bus_suffix}"),
                        level: t.ext_left.max(sp.level),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                    if sp.output_bus == OutputBus::Both {
                        cards.push(ListenStageCard {
                            slot: SelectedSpeaker::ExtRight,
                            device_id: sp.device_id.clone(),
                            device_name: sp.device_name.clone(),
                            role_badge: "Front Right".to_string(),
                            level: t.ext_right.max(sp.level),
                            split_front_right: false,
                            accent: ACCENT_CYAN,
                        });
                    }
                }
                SpeakerRole::FrontLeft => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::ExtLeft,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: format!("Front Left{bus_suffix}"),
                        level: t.ext_left.max(sp.level),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::FrontRight => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::ExtRight,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: format!("Front Right{bus_suffix}"),
                        level: if split_fr { t.ext_right.max(sp.level) } else { sp.level },
                        split_front_right: split_fr,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::Center => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::Center,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: format!("Center{bus_suffix}"),
                        level: sp.level.max(t.lap_left.max(t.lap_right)),
                        split_front_right: false,
                        accent: ACCENT_AMBER,
                    });
                }
                SpeakerRole::MonoAll => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::ExtLeft,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: format!("Mono All{bus_suffix}"),
                        level: sp.level.max(t.ext_left.max(t.ext_right)),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::SideLeft if s.enable_rear => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::RearLeft,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: "Side Left".to_string(),
                        level: sp.level.max(t.rear_left),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::SideRight if s.enable_rear => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::RearRight,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: "Side Right".to_string(),
                        level: sp.level.max(t.rear_right),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::RearLeft if s.enable_rear => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::RearLeft,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: "Rear Left".to_string(),
                        level: sp.level.max(t.rear_left),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::RearRight if s.enable_rear => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::RearRight,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: "Rear Right".to_string(),
                        level: sp.level.max(t.rear_right),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                SpeakerRole::Subwoofer if s.enable_woofer => {
                    cards.push(ListenStageCard {
                        slot: SelectedSpeaker::Woofer,
                        device_id: sp.device_id.clone(),
                        device_name: sp.device_name.clone(),
                        role_badge: "Sub / Woofer".to_string(),
                        level: sp.level.max(t.woofer_level),
                        split_front_right: false,
                        accent: ACCENT_CYAN,
                    });
                }
                _ => {}
            }
        }
        return cards;
    }

    collect_connected_speaker_slots(t, s)
        .into_iter()
        .map(|slot| match slot {
            SelectedSpeaker::ExtLeft => ListenStageCard {
                slot,
                device_id: t.active_external_id.clone(),
                device_name: t.external_device_name.clone(),
                role_badge: "Front Left".to_string(),
                level: t.ext_left,
                split_front_right: false,
                accent: ACCENT_CYAN,
            },
            SelectedSpeaker::ExtRight => ListenStageCard {
                slot,
                device_id: t.active_external_id.clone(),
                device_name: t.external_device_name.clone(),
                role_badge: "Front Right".to_string(),
                level: t.ext_right,
                split_front_right: false,
                accent: ACCENT_CYAN,
            },
            SelectedSpeaker::Center => ListenStageCard {
                slot,
                device_id: t.active_center_id.clone(),
                device_name: t.center_device_name.clone(),
                role_badge: "Center".to_string(),
                level: t.lap_left.max(t.lap_right),
                split_front_right: false,
                accent: ACCENT_AMBER,
            },
            SelectedSpeaker::RearLeft => ListenStageCard {
                slot,
                device_id: t.active_rear_id.clone(),
                device_name: t.rear_device_name.clone(),
                role_badge: "Rear Left".to_string(),
                level: t.rear_left,
                split_front_right: false,
                accent: ACCENT_CYAN,
            },
            SelectedSpeaker::RearRight => ListenStageCard {
                slot,
                device_id: t.active_rear_right_id.clone(),
                device_name: t.rear_right_device_name.clone(),
                role_badge: "Rear Right".to_string(),
                level: t.rear_right,
                split_front_right: false,
                accent: ACCENT_CYAN,
            },
            SelectedSpeaker::Woofer => ListenStageCard {
                slot,
                device_id: t.active_woofer_id.clone(),
                device_name: t.woofer_device_name.clone(),
                role_badge: "Sub / Woofer".to_string(),
                level: t.woofer_level,
                split_front_right: false,
                accent: ACCENT_CYAN,
            },
        })
        .collect()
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

fn compute_badge_delay_ms(t: &EngineTelemetry, s: &AppSettings, conn_count: usize) -> f64 {
    if !t.running || conn_count == 0 {
        return 0.0;
    }
    let max_user_delay = s
        .external_delay_ms
        .max(s.laptop_delay_ms)
        .max(s.rear_delay_ms)
        .max(s.rear_right_delay_ms)
        .max(s.woofer_delay_ms);
    if t.signal_detected || max_user_delay > 0.0 || (t.any_bt_active && t.active_align_delay_ms > 0.0) {
        t.estimated_latency_ms
    } else {
        0.0
    }
}

fn subwoofer_status_message(s: &AppSettings, t: &EngineTelemetry) -> &'static str {
    if !s.enable_woofer {
        "Subwoofer channel turned off — deep bass stays in your Front speakers."
    } else if t.active_woofer_id.is_empty() {
        "No subwoofer detected — deep bass is routed to your Front speakers."
    } else {
        "Subwoofer active."
    }
}

fn tester_pad_cardspec(
    t: &EngineTelemetry,
    s: &AppSettings,
    conn_count: usize,
    ch: &str,
) -> (String, String, bool, String) {
    let fmt_assigned = |prefix: &str, id: &str, raw_name: &str, enabled_role: bool| -> (String, String, bool, String) {
        if enabled_role && !id.is_empty() && !raw_name.trim().is_empty() && raw_name != "Not connected" {
            let short = short_device_label(raw_name, prefix);
            (
                prefix.to_string(),
                short,
                true,
                format!("Play {prefix} test tone on {raw_name}"),
            )
        } else {
            (
                prefix.to_string(),
                "No speaker connected yet".to_string(),
                false,
                format!("{prefix} channel has no connected device assigned"),
            )
        }
    };

    if !t.active_speakers.is_empty() {
        let find_role = |roles: &[SpeakerRole], enabled: bool| -> Option<&ActiveSpeakerStatus> {
            if !enabled {
                return None;
            }
            for want in roles {
                if let Some(sp) = t.active_speakers.iter().find(|sp| sp.role == *want) {
                    return Some(sp);
                }
            }
            None
        };
        match ch {
            "fl" => {
                if let Some(sp) = find_role(&[SpeakerRole::FrontLeft, SpeakerRole::FrontLR, SpeakerRole::MirrorAll, SpeakerRole::MonoAll], true) {
                    return fmt_assigned("FL", &sp.device_id, &sp.device_name, true);
                }
                return fmt_assigned("FL", "", "", true);
            }
            "fr" => {
                if let Some(sp) = find_role(&[SpeakerRole::FrontRight, SpeakerRole::FrontLR, SpeakerRole::MirrorAll, SpeakerRole::MonoAll], true) {
                    return fmt_assigned("FR", &sp.device_id, &sp.device_name, true);
                }
                return fmt_assigned("FR", "", "", true);
            }
            "fc" => {
                if let Some(sp) = find_role(&[SpeakerRole::Center, SpeakerRole::MirrorAll, SpeakerRole::MonoAll], true) {
                    return fmt_assigned("FC", &sp.device_id, &sp.device_name, true);
                }
                return fmt_assigned("FC", "", "", true);
            }
            "sl" => {
                if let Some(sp) = find_role(&[SpeakerRole::RearLeft, SpeakerRole::SideLeft], true)
                    .or_else(|| find_role(&[SpeakerRole::MirrorAll, SpeakerRole::MonoAll], s.enable_rear))
                {
                    return fmt_assigned("SL", &sp.device_id, &sp.device_name, true);
                }
                return fmt_assigned("SL", "", "", s.enable_rear);
            }
            "sr" => {
                if let Some(sp) = find_role(&[SpeakerRole::RearRight, SpeakerRole::SideRight], true)
                    .or_else(|| find_role(&[SpeakerRole::MirrorAll, SpeakerRole::MonoAll], s.enable_rear))
                {
                    return fmt_assigned("SR", &sp.device_id, &sp.device_name, true);
                }
                return fmt_assigned("SR", "", "", s.enable_rear);
            }
            "lfe" => {
                if let Some(sp) = find_role(&[SpeakerRole::Subwoofer, SpeakerRole::MirrorAll, SpeakerRole::MonoAll], s.enable_woofer) {
                    return fmt_assigned("LFE", &sp.device_id, &sp.device_name, true);
                }
                return fmt_assigned("LFE", "", "", s.enable_woofer);
            }
            _ => {}
        }
    }

    match ch {
        "fl" => fmt_assigned("FL", &t.active_external_id, &t.external_device_name, true),
        "fr" => fmt_assigned("FR", &t.active_external_id, &t.external_device_name, true),
        "fc" => fmt_assigned("FC", &t.active_center_id, &t.center_device_name, true),
        "sl" => fmt_assigned("SL", &t.active_rear_id, &t.rear_device_name, s.enable_rear),
        "sr" => fmt_assigned(
            "SR",
            &t.active_rear_right_id,
            &t.rear_right_device_name,
            s.enable_rear,
        ),
        "lfe" => fmt_assigned(
            "LFE",
            &t.active_woofer_id,
            &t.woofer_device_name,
            s.enable_woofer,
        ),
        "sync" => (
            "SYNC CLAP".to_string(),
            if conn_count > 0 {
                format!("{conn_count} speaker(s) simultaneous pulse")
            } else {
                "No speaker connected yet".to_string()
            },
            conn_count > 0,
            if conn_count > 0 {
                "Play simultaneous sync clap pulse across connected speakers".to_string()
            } else {
                "No connected speakers available".to_string()
            },
        ),
        "orbit" => (
            "ORBIT SWEEP".to_string(),
            if conn_count > 0 {
                "Sweep around active speakers".to_string()
            } else {
                "No speaker connected yet".to_string()
            },
            conn_count > 0,
            if conn_count > 0 {
                "Sweep tone around all connected speakers".to_string()
            } else {
                "No connected speakers available".to_string()
            },
        ),
        _ => (ch.to_string(), String::new(), false, String::new()),
    }
}

#[allow(clippy::too_many_arguments)]
fn tester_speaker_pad(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    subtitle: &str,
    enabled: bool,
    active: bool,
    accent: Color32,
    time_s: f32,
    reduced_motion: bool,
    tooltip: &str,
) -> bool {
    let w = ui.available_width().max(130.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 54.0), sense);

    let hov_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(("tpad_hov", id_salt)), enabled && resp.hovered(), 0.14);
    let act_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(("tpad_act", id_salt)), active, 0.16);

    let p = ui.painter();
    if enabled {
        let base_bg = BG_CARD_LOW;
        let hov_bg = BG_CONTROL;
        let fill = if active {
            accent
        } else {
            let t = hov_t;
            Color32::from_rgb(
                (base_bg.r() as f32 + (hov_bg.r() as f32 - base_bg.r() as f32) * t) as u8,
                (base_bg.g() as f32 + (hov_bg.g() as f32 - base_bg.g() as f32) * t) as u8,
                (base_bg.b() as f32 + (hov_bg.b() as f32 - base_bg.b() as f32) * t) as u8,
            )
        };
        let border = if active || resp.hovered() {
            accent
        } else if accent == ACCENT_AMBER {
            ACCENT_AMBER.linear_multiply(0.85)
        } else {
            BORDER_LINE
        };
        p.rect_filled(rect, Rounding::same(9.0), fill);
        p.rect_stroke(
            rect,
            Rounding::same(9.0),
            Stroke::new(1.0 + 0.5 * act_t, border),
        );
        if !active {
            let bar = Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.top() + 8.0),
                Pos2::new(rect.left() + 4.0, rect.bottom() - 8.0),
            );
            p.rect_filled(bar, Rounding::same(2.0), accent.linear_multiply(0.85));
        }

        let active_fg = ON_PRIMARY;
        let title_col = if active { active_fg } else { TEXT_PRIMARY };
        let sub_col = if active {
            active_fg
        } else {
            TEXT_MUTED
        };
        p.text(
            Pos2::new(rect.left() + 12.0, rect.top() + 18.0),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(13.0),
            title_col,
        );
        let sub_galley = p.layout(
            subtitle.to_string(),
            FontId::proportional(10.5),
            sub_col,
            (rect.width() - (if active { 42.0 } else { 20.0 })).max(40.0),
        );
        p.galley(Pos2::new(rect.left() + 12.0, rect.top() + 30.0), sub_galley, sub_col);

        if active {
            let eq_x0 = rect.right() - 26.0;
            let eq_bottom = rect.center().y + 6.0;
            let speeds = [10.0_f32, 13.5, 11.4, 14.2];
            let phases = [0.0_f32, 1.3, 2.5, 0.7];
            for i in 0..4 {
                let amp = if reduced_motion {
                    0.65
                } else {
                    0.28 + 0.72 * (time_s * speeds[i] + phases[i]).sin().abs()
                };
                let bh = 12.0 * amp;
                let bx = eq_x0 + (i as f32) * 4.2;
                p.rect_filled(
                    Rect::from_min_max(Pos2::new(bx, eq_bottom - bh), Pos2::new(bx + 2.6, eq_bottom)),
                    Rounding::same(1.0),
                    active_fg,
                );
            }
        }
    } else {
        p.rect_filled(rect, Rounding::same(9.0), BG_WELL);
        let dash_stroke = Stroke::new(1.0_f32, BORDER_LINE);
        let r_in = rect.shrink(1.0);
        p.add(Shape::dashed_line(&[r_in.left_top(), r_in.right_top()], dash_stroke, 5.0, 4.0));
        p.add(Shape::dashed_line(&[r_in.right_top(), r_in.right_bottom()], dash_stroke, 5.0, 4.0));
        p.add(Shape::dashed_line(&[r_in.right_bottom(), r_in.left_bottom()], dash_stroke, 5.0, 4.0));
        p.add(Shape::dashed_line(&[r_in.left_bottom(), r_in.left_top()], dash_stroke, 5.0, 4.0));

        p.text(
            Pos2::new(rect.left() + 12.0, rect.top() + 18.0),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(12.5),
            TEXT_DIM,
        );
        p.text(
            Pos2::new(rect.left() + 12.0, rect.top() + 36.0),
            Align2::LEFT_CENTER,
            subtitle,
            FontId::proportional(10.5),
            TEXT_DIM,
        );
    }

    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let clicked = enabled && resp.clicked();
    dark_tooltip(resp, tooltip);
    clicked
}

fn paint_idle_listening_wave(ui: &mut Ui, time_s: f32, reduced_motion: bool) {
    Frame::none()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .inner_margin(Margin::symmetric(12.0, 9.0))
        .rounding(Rounding::same(10.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let w = ui.available_width().max(120.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::hover());
            let p = ui.painter();
            let mut pts = Vec::with_capacity(48);
            let phase = if reduced_motion { 0.0 } else { time_s * 1.6 };
            for i in 0..=44 {
                let t = (i as f32) / 44.0;
                let x = rect.left() + t * rect.width();
                let env = (t * std::f32::consts::PI).sin();
                let y = rect.center().y + (t * 8.5 + phase).sin() * 6.5 * env;
                pts.push(Pos2::new(x, y));
            }
            p.add(Shape::line(
                pts.clone(),
                Stroke::new(4.0_f32, ACCENT_CYAN.linear_multiply(0.14)),
            ));
            p.add(Shape::line(
                pts,
                Stroke::new(1.6_f32, ACCENT_CYAN.linear_multiply(0.85)),
            ));
            ui.add_space(3.0);
            ui.label(
                RichText::new("Play music or video in any app to see live speaker meters")
                    .size(11.0)
                    .color(TEXT_MUTED),
            );
        });
}

fn onboarding_starter_card(
    ui: &mut Ui,
    id_salt: &str,
    icon: VectorIcon,
    title: &str,
    desc: &str,
    cta: &str,
    accent: Color32,
) -> bool {
    let w = ui.available_width().max(180.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 154.0), Sense::click());
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(Id::new(id_salt), resp.hovered(), 0.14);

    let bg_idle = BG_SUBCARD;
    let bg_hov = BG_CONTROL;
    let fill = Color32::from_rgb(
        (bg_idle.r() as f32 + (bg_hov.r() as f32 - bg_idle.r() as f32) * hov_t) as u8,
        (bg_idle.g() as f32 + (bg_hov.g() as f32 - bg_idle.g() as f32) * hov_t) as u8,
        (bg_idle.b() as f32 + (bg_hov.b() as f32 - bg_idle.b() as f32) * hov_t) as u8,
    );
    let border = if resp.hovered() { accent } else { BORDER_LINE };
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(11.0), fill);
    p.rect_stroke(rect, Rounding::same(11.0), Stroke::new(1.0_f32, border));

    let ir = Rect::from_center_size(Pos2::new(rect.left() + 24.0, rect.top() + 26.0), Vec2::new(16.0, 16.0));
    p.circle_filled(ir.center(), 14.0, accent.linear_multiply(0.16));
    draw_vector_icon(p, icon, ir, accent);

    p.text(
        Pos2::new(rect.left() + 14.0, rect.top() + 58.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.0),
        TEXT_PRIMARY,
    );
    let galley = p.layout(
        desc.to_string(),
        FontId::proportional(11.5),
        TEXT_MUTED,
        (rect.width() - 28.0).max(80.0),
    );
    p.galley(Pos2::new(rect.left() + 14.0, rect.top() + 74.0), galley, TEXT_MUTED);

    p.text(
        Pos2::new(rect.left() + 14.0, rect.bottom() - 18.0),
        Align2::LEFT_CENTER,
        format!("{cta} ->"),
        FontId::proportional(12.0),
        accent,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn paint_instruction_step_artwork(p: &egui::Painter, r: Rect, step: u8) {
    let c = r.center();
    let cream = TEXT_PRIMARY;
    let soft = TEXT_MUTED;
    match step {
        1 => {
            // Central speaker cabinet + 4 angled corner surround wedges + wave arcs (Image 1 Step 1)
            let body = Rect::from_center_size(c, Vec2::new(22.0, 34.0));
            p.rect_filled(body, Rounding::same(4.0), cream);
            p.circle_filled(Pos2::new(c.x, c.y - 7.5), 4.0, BG_CARD);
            p.circle_stroke(Pos2::new(c.x, c.y + 6.5), 6.0, Stroke::new(2.0_f32, BG_CARD));
            p.circle_filled(Pos2::new(c.x, c.y + 6.5), 2.5, BG_CARD);
            // Acoustic wave arcs left & right
            for (dir, rad) in [(-1.0_f32, 16.0_f32), (-1.0, 22.0), (1.0, 16.0), (1.0, 22.0)] {
                let pts: Vec<Pos2> = (-4..=4)
                    .map(|k| {
                        let a = (k as f32 / 4.0) * 0.55;
                        Pos2::new(c.x + dir * (a.cos() * rad), c.y + a.sin() * rad)
                    })
                    .collect();
                p.add(Shape::line(pts, Stroke::new(1.8_f32, cream)));
            }
            // 4 surround angled wedges at corners
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let cx = c.x + sx * 29.0;
                let cy = c.y + sy * 21.0;
                p.rect_filled(
                    Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(11.0, 8.0)),
                    Rounding::same(2.0),
                    soft,
                );
            }
        }
        2 => {
            // Equalizer waveform bars + crisp lower-right stopwatch badge (Image 1 Step 2)
            let bar_x = [-28.0_f32, -20.0, -12.0, -4.0, 4.0, 12.0, 20.0, 28.0];
            let bar_h = [8.0_f32, 20.0, 12.0, 34.0, 46.0, 24.0, 16.0, 10.0];
            for i in 0..bar_x.len() {
                p.line_segment(
                    [
                        Pos2::new(c.x + bar_x[i], c.y - bar_h[i] * 0.5),
                        Pos2::new(c.x + bar_x[i], c.y + bar_h[i] * 0.5),
                    ],
                    Stroke::new(3.2_f32, cream),
                );
            }
            let sc = Pos2::new(c.x + 21.0, c.y + 18.0);
            p.circle_filled(sc, 13.5, BG_CARD);
            p.circle_stroke(sc, 12.0, Stroke::new(2.0_f32, cream));
            p.line_segment(
                [Pos2::new(sc.x - 4.0, sc.y - 14.5), Pos2::new(sc.x + 4.0, sc.y - 14.5)],
                Stroke::new(2.2_f32, cream),
            );
            p.line_segment([sc, Pos2::new(sc.x, sc.y - 6.0)], Stroke::new(1.8_f32, ACCENT_AMBER));
            p.line_segment([sc, Pos2::new(sc.x + 5.0, sc.y + 2.0)], Stroke::new(1.8_f32, ACCENT_AMBER));
        }
        _ => {
            // Rounded mixer sliders card + Play triangle badge bottom-right (Image 1 Step 3)
            let box_r = Rect::from_center_size(Pos2::new(c.x - 3.0, c.y - 2.0), Vec2::new(56.0, 44.0));
            p.rect_filled(box_r, Rounding::same(6.0), BG_SUBCARD);
            p.rect_stroke(box_r, Rounding::same(6.0), Stroke::new(2.2_f32, cream));
            let xs = [-17.0_f32, -6.0, 5.0, 16.0];
            let k_y = [-5.0_f32, 4.0, -7.0, 2.0];
            for i in 0..4 {
                let sx = box_r.center().x + xs[i];
                p.line_segment(
                    [Pos2::new(sx, box_r.top() + 9.0), Pos2::new(sx, box_r.bottom() - 9.0)],
                    Stroke::new(2.0_f32, soft),
                );
                p.rect_filled(
                    Rect::from_center_size(Pos2::new(sx, box_r.center().y + k_y[i]), Vec2::new(7.5, 4.0)),
                    Rounding::same(1.5),
                    cream,
                );
            }
            let pc = Pos2::new(box_r.right() - 2.0, box_r.bottom() - 2.0);
            p.circle_filled(pc, 13.0, cream);
            p.circle_stroke(pc, 14.0, Stroke::new(2.0_f32, BG_CARD));
            let tri = vec![
                Pos2::new(pc.x - 3.5, pc.y - 5.2),
                Pos2::new(pc.x + 5.5, pc.y),
                Pos2::new(pc.x - 3.5, pc.y + 5.2),
            ];
            p.add(Shape::convex_polygon(tri, BG_CARD, Stroke::NONE));
        }
    }
}

#[cfg(test)]
fn tester_pad_spec(
    t: &EngineTelemetry,
    s: &AppSettings,
    conn_count: usize,
    ch: &str,
) -> (String, bool, String) {
    let (title, sub, en, tip) = tester_pad_cardspec(t, s, conn_count, ch);
    let lbl = if en && !matches!(ch, "sync" | "orbit") {
        format!("{title} ({sub})")
    } else if !en {
        format!("{title} (Not assigned / No device detected)")
    } else {
        title
    };
    (lbl, en, tip)
}

fn collect_active_meter_rows(t: &EngineTelemetry, s: &AppSettings) -> Vec<ActiveMeterSpec> {
    if !t.active_speakers.is_empty() {
        let mut rows = Vec::with_capacity(6);
        for sp in &t.active_speakers {
            match sp.role {
                SpeakerRole::FrontLR | SpeakerRole::MirrorAll => {
                    let lbl = short_device_label(&sp.device_name, "Front");
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::ExtLeft,
                        label: format!("{lbl} L"),
                        peak_idx: 0,
                        is_center_accent: false,
                    });
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::ExtRight,
                        label: format!("{lbl} R"),
                        peak_idx: 1,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::FrontLeft => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::ExtLeft,
                        label: format!("{} (FL)", short_device_label(&sp.device_name, "Front L")),
                        peak_idx: 0,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::FrontRight => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::ExtRight,
                        label: format!("{} (FR)", short_device_label(&sp.device_name, "Front R")),
                        peak_idx: 1,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::Center => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::Center,
                        label: short_device_label(&sp.device_name, "Center"),
                        peak_idx: 2,
                        is_center_accent: true,
                    });
                }
                SpeakerRole::MonoAll => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::ExtLeft,
                        label: format!("{} (Mono)", short_device_label(&sp.device_name, "Speaker")),
                        peak_idx: 0,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::SideLeft if s.enable_rear => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::RearLeft,
                        label: format!("{} (SL)", short_device_label(&sp.device_name, "Side L")),
                        peak_idx: 3,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::SideRight if s.enable_rear => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::RearRight,
                        label: format!("{} (SR)", short_device_label(&sp.device_name, "Side R")),
                        peak_idx: 4,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::RearLeft if s.enable_rear => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::RearLeft,
                        label: short_device_label(&sp.device_name, "Rear Left"),
                        peak_idx: 3,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::RearRight if s.enable_rear => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::RearRight,
                        label: short_device_label(&sp.device_name, "Rear Right"),
                        peak_idx: 4,
                        is_center_accent: false,
                    });
                }
                SpeakerRole::Subwoofer if s.enable_woofer => {
                    rows.push(ActiveMeterSpec {
                        slot: SelectedSpeaker::Woofer,
                        label: short_device_label(&sp.device_name, "Subwoofer"),
                        peak_idx: 5,
                        is_center_accent: false,
                    });
                }
                _ => {}
            }
        }
        return rows;
    }

    let mut rows = Vec::with_capacity(6);
    if !t.active_external_id.is_empty() {
        let ext_lbl = short_device_label(&t.external_device_name, "Front");
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::ExtLeft,
            label: format!("{ext_lbl} L"),
            peak_idx: 0,
            is_center_accent: false,
        });
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::ExtRight,
            label: format!("{ext_lbl} R"),
            peak_idx: 1,
            is_center_accent: false,
        });
    }
    if !t.active_center_id.is_empty() {
        rows.push(ActiveMeterSpec {
            slot: SelectedSpeaker::Center,
            label: short_device_label(&t.center_device_name, "Center"),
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
    let split_fr = has_split_front_telemetry(t);
    match slot {
        SelectedSpeaker::ExtLeft => (
            t.ext_left,
            t.ext_clipping,
            master_mute || s.mute_external,
        ),
        SelectedSpeaker::ExtRight => (
            t.ext_right,
            t.ext_clipping,
            master_mute || if split_fr { s.mute_front_right } else { s.mute_external },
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
            if inner_clean.split_whitespace().count() == 1 {
                format!("{inner_clean} {}", prefix.trim())
            } else {
                inner_clean
            }
        } else {
            prefix.trim().to_string()
        }
    } else {
        trimmed.to_string()
    };

    let mut out = String::new();
    for word in clean.split_whitespace() {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > 24 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        clean.chars().take(24).collect()
    } else {
        out
    }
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

    let border_col = if selected {
        accent
    } else if accent == ACCENT_AMBER {
        ACCENT_AMBER.linear_multiply(0.70)
    } else {
        BORDER_LINE
    };
    let is_headphone = {
        let lower = full_dev_name.to_ascii_lowercase();
        lower.contains("headphone")
            || lower.contains("headset")
            || lower.contains("earphone")
            || lower.contains("buds")
            || lower.contains("x1")
    };
    let spk_icon = if is_headphone {
        VectorIcon::Headphones
    } else {
        VectorIcon::Unmute
    };

    let resp = Frame::none()
        .fill(BG_SUBCARD)
        .stroke(Stroke::new(if selected { 1.4_f32 } else { 1.0_f32 }, border_col))
        .inner_margin(Margin::same(if compact { 8.0 } else { 12.0 }))
        .rounding(Rounding::same(12.0))
        .show(ui, |ui| {
            ui.set_min_height(if compact { 60.0 } else { 102.0 });
            ui.horizontal(|ui| {
                let ic_col = if muted {
                    STATUS_RED
                } else if level > 0.002 {
                    accent
                } else {
                    ACCENT_CYAN
                };
                paint_icon(ui, spk_icon, Vec2::new(15.0, 15.0), ic_col);
                ui.add_space(4.0);

                let title_resp = ui.label(
                    RichText::new(dev_title)
                        .size(13.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                dark_tooltip(title_resp, full_dev_name);

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let m_col = if *mute_flag { STATUS_RED } else { TEXT_PRIMARY };
                    let (mr, mresp) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
                    ui.painter().rect_filled(
                        mr,
                        Rounding::same(7.0),
                        if *mute_flag {
                            Color32::from_rgb(56, 22, 22)
                        } else if mresp.hovered() {
                            BG_CONTROL
                        } else {
                            Color32::TRANSPARENT
                        },
                    );
                    draw_vector_icon(
                        ui.painter(),
                        if *mute_flag { VectorIcon::Mute } else { VectorIcon::Unmute },
                        Rect::from_center_size(mr.center(), Vec2::new(13.0, 13.0)),
                        m_col,
                    );
                    if mresp.clicked() {
                        *mute_flag = !*mute_flag;
                        persist_dirty = true;
                    }
                    dark_tooltip(
                        mresp,
                        if *mute_flag { "Unmute speaker" } else { "Mute speaker" },
                    );
                });
            });

            // Warm subtle role badge pill
            ui.horizontal(|ui| {
                Frame::none()
                    .fill(Color32::from_rgb(44, 36, 28))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(66, 54, 42)))
                    .inner_margin(Margin::symmetric(8.0, 2.0))
                    .rounding(Rounding::same(99.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(role_badge).size(10.0).color(ACCENT_CYAN));
                    });
            });
            ui.add_space(if compact { 5.0 } else { 9.0 });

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
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::hover());
    let p = ui.painter_at(rect);

    p.rect_filled(rect, Rounding::same(10.0), BG_WELL);
    p.rect_stroke(rect, Rounding::same(10.0), Stroke::new(1.0_f32, BORDER_LINE));

    // Left -> Center -> Right Pan Balance Line
    let left_x = rect.left() + 44.0;
    let right_x = rect.right() - 44.0;
    let cy = rect.top() + 13.0;
    p.line_segment(
        [Pos2::new(left_x, cy), Pos2::new(right_x, cy)],
        Stroke::new(2.0_f32, Color32::from_rgb(56, 48, 41)),
    );
    p.text(
        Pos2::new(left_x - 16.0, cy),
        Align2::CENTER_CENTER,
        "L",
        FontId::proportional(10.2),
        TEXT_MUTED,
    );
    p.text(
        Pos2::new(right_x + 16.0, cy),
        Align2::CENTER_CENTER,
        "R",
        FontId::proportional(10.2),
        TEXT_MUTED,
    );

    let pan_u = ((t.pan_position.clamp(-1.0, 1.0) + 1.0) * 0.5) as f32;
    let pan_x = egui::lerp(left_x..=right_x, pan_u);
    p.circle_filled(Pos2::new(pan_x, cy), 8.0_f32, ACCENT_CYAN.linear_multiply(0.22));
    p.circle_filled(Pos2::new(pan_x, cy), 5.2_f32, ACCENT_CYAN);

    // Sleek segmented horizontal pill LED equalizer bar underneath
    let seg_count = 20usize;
    let gap = 4.0_f32;
    let total_bar_w = (rect.width() * 0.44).clamp(160.0, 320.0);
    let seg_w = ((total_bar_w - ((seg_count - 1) as f32) * gap) / (seg_count as f32)).max(6.0);
    let start_x = rect.center().x - total_bar_w * 0.5;
    let seg_y = rect.bottom() - 8.5;
    let any_live = t.signal_detected && !lap_muted;
    for i in 0..seg_count {
        let bin = (i * 16) / seg_count;
        let mag = if !any_live {
            if i < 12 { 0.35 } else { 0.12 }
        } else {
            t.center_spectrum.get(bin).copied().unwrap_or(0.0) as f32
        };
        let col = if any_live && mag > 0.14 {
            ACCENT_AMBER
        } else if mag > 0.25 {
            ACCENT_CYAN.linear_multiply(0.85)
        } else {
            Color32::from_rgb(78, 67, 56)
        };
        let x = start_x + (i as f32) * (seg_w + gap);
        let r = Rect::from_min_size(Pos2::new(x, seg_y), Vec2::new(seg_w, 3.0));
        p.rect_filled(r, Rounding::same(1.5), col);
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
            .find(|d| d.id.eq_ignore_ascii_case(selected_id))
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "Disconnected (saved device unavailable)".to_string())
    };
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new(label).size(11.5).color(TEXT_MUTED));
        dark_combo_scope(ui, |ui| {
            ComboBox::from_id_salt(salt)
                .selected_text(cur_name)
                .width(ui.available_width().max(180.0))
                .show_ui(ui, |ui| {
                    if dark_select_item(ui, selected_id.is_empty(), auto_label) {
                        selected_id.clear();
                        changed = true;
                    }
                    for d in devices.iter().filter(|d| d.flow == flow) {
                        if dark_select_item(ui, *selected_id == d.id, &d.name) {
                            *selected_id = d.id.clone();
                            changed = true;
                        }
                    }
                });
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
    choice: RoutingPresetChoice,
) -> bool {
    let w = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 74.0), Sense::click());
    let fill = if active {
        Color32::from_rgb(44, 34, 24)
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
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(9.0), fill);
    p.rect_stroke(
        rect,
        Rounding::same(9.0),
        Stroke::new(if active { 1.5_f32 } else { 1.0_f32 }, border),
    );

    let pad_x = rect.left() + 12.0;
    let diagram_w = 46.0_f32;
    let text_w = (rect.width() - 28.0 - diagram_w).max(60.0);

    p.text(
        Pos2::new(pad_x, rect.top() + 18.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(13.0),
        if active { accent } else { TEXT_PRIMARY },
    );
    let galley = p.layout(
        desc.to_string(),
        FontId::proportional(10.5),
        TEXT_MUTED,
        text_w,
    );
    p.galley(Pos2::new(pad_x, rect.top() + 30.0), galley, TEXT_MUTED);

    let diag = Rect::from_min_max(
        Pos2::new(rect.right() - diagram_w - 8.0, rect.top() + 14.0),
        Pos2::new(rect.right() - 8.0, rect.bottom() - 14.0),
    );
    p.rect_filled(diag, Rounding::same(6.0), BG_APP);
    p.rect_stroke(diag, Rounding::same(6.0), Stroke::new(1.0_f32, BORDER_LINE));

    let (fl_c, fc_c, fr_c, sl_c, sr_c) = match choice {
        RoutingPresetChoice::Strict51 => (ACCENT_CYAN, ACCENT_AMBER, ACCENT_CYAN, ACCENT_CYAN, ACCENT_CYAN),
        RoutingPresetChoice::MirrorAll => (ACCENT_CYAN, ACCENT_CYAN, ACCENT_CYAN, ACCENT_CYAN, ACCENT_CYAN),
        RoutingPresetChoice::FrontOnly => (ACCENT_CYAN, TEXT_DIM, ACCENT_CYAN, TEXT_DIM, TEXT_DIM),
        RoutingPresetChoice::SwapLR => (ACCENT_AMBER, ACCENT_CYAN, ACCENT_AMBER, TEXT_DIM, TEXT_DIM),
    };
    p.circle_filled(Pos2::new(diag.left() + 9.0, diag.top() + 11.0), 3.0, fl_c);
    p.circle_filled(Pos2::new(diag.center().x, diag.top() + 9.0), 3.2, fc_c);
    p.circle_filled(Pos2::new(diag.right() - 9.0, diag.top() + 11.0), 3.0, fr_c);
    p.circle_filled(Pos2::new(diag.left() + 9.0, diag.bottom() - 11.0), 2.8, sl_c);
    p.circle_filled(Pos2::new(diag.right() - 9.0, diag.bottom() - 11.0), 2.8, sr_c);
    if matches!(choice, RoutingPresetChoice::SwapLR) {
        p.line_segment(
            [
                Pos2::new(diag.left() + 12.0, diag.top() + 15.0),
                Pos2::new(diag.right() - 12.0, diag.top() + 15.0),
            ],
            Stroke::new(1.2_f32, ACCENT_AMBER),
        );
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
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
            Color32::from_rgb(76, 65, 54)
        } else {
            Color32::from_rgb(38, 32, 27)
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
            Stroke::new(1.0_f32, Color32::from_rgb(38, 32, 27)),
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
            dark_tooltip(r, tip);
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
pub(crate) fn paint_icon(ui: &mut Ui, icon: VectorIcon, size: Vec2, col: Color32) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    draw_vector_icon(ui.painter(), icon, rect, col);
}

pub(crate) fn draw_vector_icon(p: &egui::Painter, icon: VectorIcon, r: Rect, col: Color32) {
    let c = r.center();
    let rad = r.width().min(r.height()) * 0.45;
    let stroke = Stroke::new(1.5_f32, col);
    match icon {
        VectorIcon::Listen => {
            p.circle_stroke(c, rad * 0.72, stroke);
            p.circle_filled(c, rad * 0.28, col);
        }
        VectorIcon::Waveform => {
            let xs = [-rad * 0.62, -rad * 0.22, rad * 0.18, rad * 0.58];
            let hs = [rad * 0.35, rad * 0.85, rad * 0.55, rad * 0.42];
            for i in 0..4 {
                p.line_segment(
                    [Pos2::new(c.x + xs[i], c.y - hs[i]), Pos2::new(c.x + xs[i], c.y + hs[i])],
                    Stroke::new(1.8_f32, col),
                );
            }
        }
        VectorIcon::Headphones => {
            let pts: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let a = std::f32::consts::PI + (i as f32 / 10.0) * std::f32::consts::PI;
                    Pos2::new(c.x + a.cos() * rad * 0.72, c.y + 1.0 + a.sin() * rad * 0.78)
                })
                .collect();
            p.add(Shape::line(pts, stroke));
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x - rad * 0.70, c.y + rad * 0.32), Vec2::new(rad * 0.36, rad * 0.68)),
                Rounding::same(1.5),
                col,
            );
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x + rad * 0.70, c.y + rad * 0.32), Vec2::new(rad * 0.36, rad * 0.68)),
                Rounding::same(1.5),
                col,
            );
        }
        VectorIcon::Crown => {
            let pts = vec![
                Pos2::new(c.x - rad * 0.82, c.y + rad * 0.48),
                Pos2::new(c.x - rad * 0.82, c.y - rad * 0.35),
                Pos2::new(c.x - rad * 0.35, c.y + rad * 0.05),
                Pos2::new(c.x, c.y - rad * 0.60),
                Pos2::new(c.x + rad * 0.35, c.y + rad * 0.05),
                Pos2::new(c.x + rad * 0.82, c.y - rad * 0.35),
                Pos2::new(c.x + rad * 0.82, c.y + rad * 0.48),
            ];
            p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
        }
        VectorIcon::Gear => {
            p.circle_stroke(c, rad * 0.46, stroke);
            for i in 0..6 {
                let a = (i as f32) * std::f32::consts::FRAC_PI_3;
                p.line_segment(
                    [
                        Pos2::new(c.x + a.cos() * rad * 0.58, c.y + a.sin() * rad * 0.58),
                        Pos2::new(c.x + a.cos() * rad * 0.86, c.y + a.sin() * rad * 0.86),
                    ],
                    stroke,
                );
            }
        }
        VectorIcon::User => {
            p.circle_stroke(c, rad * 0.85, stroke);
            p.circle_filled(Pos2::new(c.x, c.y - rad * 0.18), rad * 0.28, col);
            let arc: Vec<Pos2> = (0..=8)
                .map(|i| {
                    let a = std::f32::consts::PI + (i as f32 / 8.0) * std::f32::consts::PI;
                    Pos2::new(c.x + a.cos() * rad * 0.46, c.y + rad * 0.55 + a.sin() * rad * 0.28)
                })
                .collect();
            p.add(Shape::line(arc, stroke));
        }
        VectorIcon::Leaf => {
            let outline = vec![
                Pos2::new(c.x - rad * 0.65, c.y + rad * 0.55),
                Pos2::new(c.x - rad * 0.45, c.y - rad * 0.35),
                Pos2::new(c.x + rad * 0.58, c.y - rad * 0.68),
                Pos2::new(c.x + rad * 0.52, c.y + rad * 0.25),
            ];
            p.add(Shape::closed_line(outline, stroke));
            p.line_segment(
                [
                    Pos2::new(c.x - rad * 0.68, c.y + rad * 0.62),
                    Pos2::new(c.x + rad * 0.35, c.y - rad * 0.38),
                ],
                stroke,
            );
        }
        VectorIcon::Bolt => {
            let pts = vec![
                Pos2::new(c.x + rad * 0.15, c.y - rad * 0.88),
                Pos2::new(c.x - rad * 0.55, c.y + rad * 0.06),
                Pos2::new(c.x - rad * 0.02, c.y + rad * 0.06),
                Pos2::new(c.x - rad * 0.18, c.y + rad * 0.88),
                Pos2::new(c.x + rad * 0.55, c.y - rad * 0.06),
                Pos2::new(c.x + rad * 0.02, c.y - rad * 0.06),
            ];
            p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
        }
        VectorIcon::Music => {
            p.circle_filled(Pos2::new(c.x - rad * 0.38, c.y + rad * 0.42), rad * 0.26, col);
            p.circle_filled(Pos2::new(c.x + rad * 0.38, c.y + rad * 0.28), rad * 0.26, col);
            p.line_segment([Pos2::new(c.x - rad * 0.16, c.y + rad * 0.40), Pos2::new(c.x - rad * 0.16, c.y - rad * 0.56)], stroke);
            p.line_segment([Pos2::new(c.x + rad * 0.60, c.y + rad * 0.26), Pos2::new(c.x + rad * 0.60, c.y - rad * 0.72)], stroke);
            p.line_segment([Pos2::new(c.x - rad * 0.16, c.y - rad * 0.56), Pos2::new(c.x + rad * 0.60, c.y - rad * 0.72)], Stroke::new(2.0_f32, col));
        }
        VectorIcon::Moon => {
            p.circle_filled(c, rad * 0.66, col);
            p.circle_filled(Pos2::new(c.x + rad * 0.32, c.y - rad * 0.22), rad * 0.52, BG_CARD_LOW);
        }
        VectorIcon::Check => {
            p.circle_filled(c, rad * 0.88, col);
            let chk = vec![
                Pos2::new(c.x - rad * 0.42, c.y + rad * 0.02),
                Pos2::new(c.x - rad * 0.10, c.y + rad * 0.36),
                Pos2::new(c.x + rad * 0.44, c.y - rad * 0.32),
            ];
            p.add(Shape::line(chk, Stroke::new(1.8_f32, ON_PRIMARY)));
        }
        VectorIcon::Bars => {
            let xs = [-rad * 0.50, 0.0, rad * 0.50];
            let hs = [rad * 0.90, rad * 1.45, rad * 0.65];
            let bottom = c.y + rad * 0.72;
            for i in 0..3 {
                p.rect_filled(
                    Rect::from_min_max(
                        Pos2::new(c.x + xs[i] - 1.5, bottom - hs[i]),
                        Pos2::new(c.x + xs[i] + 1.5, bottom),
                    ),
                    Rounding::same(1.5),
                    col,
                );
            }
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
        assert_eq!(meters[0].label, "Realtek Headphones L");
        assert_eq!(meters[2].label, "Realtek Speakers");
        assert_eq!(meters[3].label, "JBL Flip 6");
        assert_eq!(short_device_label("Headphones (BT SPEAKER Stereo)", "BT"), "BT SPEAKER");
        assert_eq!(short_device_label("Headphones (Realtek(R) Audio)", "Front"), "Realtek Headphones");
        assert_eq!(short_device_label("Speakers (Realtek(R) Audio)", "Center"), "Realtek Speakers");
        assert_eq!(connected_physical_count(&t, &s), 3);
        assert!(any_bt_connected(&t, &s, &[]));
    }

    #[test]
    fn test_dynamic_tester_pads_and_uncalibrated_delay() {
        let mut t = wired_only_telemetry();
        t.running = true;
        t.estimated_latency_ms = 16.5;
        let s = AppSettings::default();

        assert_eq!(compute_badge_delay_ms(&t, &s, 2), 0.0);

        t.signal_detected = true;
        assert_eq!(compute_badge_delay_ms(&t, &s, 2), 16.5);

        // When real Bluetooth sync is active, top badge reflects real synced latency
        t.signal_detected = false;
        t.any_bt_active = true;
        t.active_align_delay_ms = 165.0;
        t.estimated_latency_ms = 174.0;
        assert_eq!(compute_badge_delay_ms(&t, &s, 3), 174.0);

        let (fl_lbl, fl_en, _) = tester_pad_spec(&t, &s, 2, "fl");
        let (sl_lbl, sl_en, _) = tester_pad_spec(&t, &s, 2, "sl");
        assert!(fl_en);
        assert_eq!(fl_lbl, "FL (Realtek Headphones)");
        assert!(!sl_en);
        assert_eq!(sl_lbl, "SL (Not assigned / No device detected)");
        assert_eq!(
            subwoofer_status_message(&s, &t),
            "No subwoofer detected — deep bass is routed to your Front speakers."
        );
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

    #[test]
    fn test_listen_live_levels_and_tester_preserve_split_bt_roles_with_zero_wired() {
        let mut t = EngineTelemetry::default();
        t.running = true;
        t.active_external_id = "bt-1".to_string();
        t.external_device_name = "Headphones (BT SPEAKER)".to_string();
        t.active_center_id = "lap-int".to_string();
        t.center_device_name = "Speakers (Realtek(R) Audio)".to_string();
        t.active_speakers = vec![
            ActiveSpeakerStatus {
                device_id: "bt-1".to_string(),
                device_name: "Headphones (BT SPEAKER)".to_string(),
                role: SpeakerRole::FrontLeft,
                is_bluetooth: true,
                ..Default::default()
            },
            ActiveSpeakerStatus {
                device_id: "bt-2".to_string(),
                device_name: "Headphones (X1)".to_string(),
                role: SpeakerRole::FrontRight,
                is_bluetooth: true,
                ..Default::default()
            },
            ActiveSpeakerStatus {
                device_id: "lap-int".to_string(),
                device_name: "Speakers (Realtek(R) Audio)".to_string(),
                role: SpeakerRole::Center,
                is_bluetooth: false,
                ..Default::default()
            },
        ];

        let s = AppSettings::default();
        let cards = build_listen_stage_cards(&t, &s);
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].device_name, "Headphones (BT SPEAKER)");
        assert_eq!(cards[0].role_badge, "Front Left");
        assert_eq!(cards[1].device_name, "Headphones (X1)");
        assert_eq!(cards[1].role_badge, "Front Right");
        assert!(cards[1].split_front_right);
        assert_eq!(cards[2].device_name, "Speakers (Realtek(R) Audio)");
        assert_eq!(cards[2].role_badge, "Center");

        let meters = collect_active_meter_rows(&t, &s);
        assert_eq!(meters.len(), 3);
        assert_eq!(meters[0].label, "BT SPEAKER (FL)");
        assert_eq!(meters[1].label, "X1 Headphones (FR)");
        assert_eq!(meters[2].label, "Realtek Speakers");
        assert!(extra_active_speakers(&t).is_empty());

        let (fl_lbl, fl_en, _) = tester_pad_spec(&t, &s, 3, "fl");
        let (fr_lbl, fr_en, _) = tester_pad_spec(&t, &s, 3, "fr");
        let (fc_lbl, fc_en, _) = tester_pad_spec(&t, &s, 3, "fc");
        let (sl_lbl, sl_en, _) = tester_pad_spec(&t, &s, 3, "sl");
        assert!(fl_en && fl_lbl == "FL (BT SPEAKER)");
        assert!(fr_en && fr_lbl == "FR (X1 Headphones)");
        assert!(fc_en && fc_lbl == "FC (Realtek Speakers)");
        assert!(!sl_en && sl_lbl == "SL (Not assigned / No device detected)");
    }

    #[test]
    fn test_per_device_volume_persistence_and_advanced_recommended_restore() {
        let mut s = AppSettings::default();
        persist_device_gain_in_map(&mut s.device_gains_db, "BT-1-ID", 4.5);
        persist_device_gain_in_map(&mut s.device_gains_db, "bt-1-id", -3.25);
        assert_eq!(lookup_saved_device_gain(&s.device_gains_db, "BT-1-ID"), Some(-3.25));

        s.laptop_role_unlocked = true;
        s.laptop_speaker_role = SpeakerRole::FrontLR;
        s.allow_multi_bt = true;
        s.rear_delay_ms = 25.0;
        s.configured_speakers = vec![
            crate::models::ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "BT SPEAKER".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::RearLeft,
                output_bus: Default::default(),
            },
            crate::models::ConfiguredSpeakerPick {
                device_id: "bt-2".to_string(),
                device_name: "X1".to_string(),
                is_bluetooth: true,
                bt_mac: String::new(),
                role: SpeakerRole::RearRight,
                output_bus: Default::default(),
            },
        ];

        apply_recommended_defaults_to_settings(&mut s);
        assert!(!s.laptop_role_unlocked);
        assert_eq!(s.laptop_speaker_role, SpeakerRole::Center);
        assert!(s.allow_multi_bt, "Recommended defaults must keep multi-Bluetooth enabled");
        assert_eq!(s.rear_delay_ms, 0.0);
        assert_eq!(s.configured_speakers.len(), 2, "Recommended restore must preserve multiple Bluetooth picks");
    }

    #[test]
    fn test_first_time_instruction_and_focused_testing_transitions() {
        let mut s = AppSettings::default();
        s.device_configured = false;
        s.seen_instruction_screen = false;
        s.ask_profile_on_launch = true;
        // First open shows instruction screen first (not skipped directly to profile picker)
        assert_eq!(compute_initial_onboarding_visibility(&s), (true, false));

        // After seeing instruction screen & configuring devices, returning open opens profile picker
        s.seen_instruction_screen = true;
        s.device_configured = true;
        assert_eq!(compute_initial_onboarding_visibility(&s), (false, true));

        // Returning open with ask_profile_on_launch off goes straight to Mixer
        s.ask_profile_on_launch = false;
        assert_eq!(compute_initial_onboarding_visibility(&s), (false, false));

        // Focused testing hides all other chrome during 30s test AND after test until "Next: Open Mixer"
        assert!(is_focused_testing_active(true, true, true));
        assert!(is_focused_testing_active(true, true, false));
        assert!(is_focused_testing_active(false, false, true));
        // Once user clicks "Next: Open Mixer" (tab = Listen, focused_test_flow = false, not running)
        assert!(!is_focused_testing_active(false, false, false));
        // Direct manual visit to Test & Sync without running 30s test still shows manual pads/tools
        assert!(!is_focused_testing_active(true, false, false));
    }

    #[test]
    fn test_calibrated_override_action_applies_and_unlocks_cleanly() {
        let mut s = AppSettings::default();
        s.test_calibration_locked = true;
        s.latency_mode = "balanced".to_string();
        s.woofer_crossover_hz = 88.0;
        apply_routing_preset_to_settings(&mut s, RoutingPresetChoice::FrontOnly);
        assert_eq!(s.matrix.lap_left.fc, 0.0);

        // Simulates user accepting warning ("Change Anyway")
        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::SetLatencyMode("ultra".to_string()),
            true,
        );
        assert!(!s.test_calibration_locked);
        assert_eq!(s.latency_mode, "ultra");

        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::SetRoutingPreset(RoutingPresetChoice::Strict51),
            true,
        );
        assert_eq!(s.matrix.lap_left.fc, 1.0);
        assert_eq!(s.matrix.ext_left.fc, 0.0);
    }

    #[test]
    fn test_desired_mode_keeps_live_active_when_test_done_or_cinema_empty() {
        // TestSync runs "test" only while 30s test, Auto-Sync, or manual pad is active
        assert_eq!(desired_mode_for_state(NavTab::TestSync, false, true, false, false), "test");
        assert_eq!(desired_mode_for_state(NavTab::TestSync, false, false, true, false), "test");
        // Modal solo / Sync Clap keeps engine in "test" while modal is visible
        assert_eq!(desired_mode_for_state(NavTab::Listen, true, false, true, false), "test");
        // Once 30s test finishes (idle on results screen), Live loopback resumes automatically
        assert_eq!(desired_mode_for_state(NavTab::TestSync, false, false, false, false), "live");
        // Viewing Cinema 5.1 routing cards without a loaded file keeps Live forwarding active
        assert_eq!(desired_mode_for_state(NavTab::RoutingMedia, false, false, false, false), "live");
        assert_eq!(desired_mode_for_state(NavTab::RoutingMedia, false, false, false, true), "media");
        assert_eq!(desired_mode_for_state(NavTab::Channels, false, false, false, false), "live");
    }

    #[test]
    fn test_tester_pad_cardspec_supports_mono_all_and_side_surround() {
        let mut s = AppSettings::default();
        s.enable_rear = false;
        let mut t = EngineTelemetry::default();
        t.active_speakers = vec![ActiveSpeakerStatus {
            device_id: "bt1".to_string(),
            device_name: "realme Buds T110".to_string(),
            role: SpeakerRole::MonoAll,
            output_bus: OutputBus::Both,
            is_bluetooth: true,
            ..Default::default()
        }];

        assert!(tester_pad_cardspec(&t, &s, 1, "fl").2);
        assert!(tester_pad_cardspec(&t, &s, 1, "fr").2);
        assert!(tester_pad_cardspec(&t, &s, 1, "fc").2);
        assert!(tester_pad_cardspec(&t, &s, 1, "sync").2);
        assert!(tester_pad_cardspec(&t, &s, 1, "orbit").2);

        // 7.1 SideLeft / SideRight work cleanly even if enable_rear is toggled off
        t.active_speakers = vec![
            ActiveSpeakerStatus {
                device_id: "sl1".to_string(),
                device_name: "X1".to_string(),
                role: SpeakerRole::SideLeft,
                output_bus: OutputBus::Both,
                is_bluetooth: true,
                ..Default::default()
            },
            ActiveSpeakerStatus {
                device_id: "sr1".to_string(),
                device_name: "soundcore P20i".to_string(),
                role: SpeakerRole::SideRight,
                output_bus: OutputBus::Both,
                is_bluetooth: true,
                ..Default::default()
            },
        ];
        assert!(tester_pad_cardspec(&t, &s, 2, "sl").2);
        assert!(tester_pad_cardspec(&t, &s, 2, "sr").2);
    }

    #[test]
    fn test_set_bt_offset_exact_clamps_and_updates_calibrated_offsets() {
        let mut s = AppSettings::default();
        s.test_calibration_locked = true;
        s.auto_sync_enabled = false;
        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::SetBtOffsetExact {
                bt_id: "bt-earbud-1".to_string(),
                next_ms: 215.4,
            },
            false,
        );
        assert!(s.auto_sync_enabled);
        assert_eq!(s.calibrated_device_offsets_ms.get("bt-earbud-1").copied(), Some(215.4));

        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::SetBtOffsetExact {
                bt_id: "bt-earbud-1".to_string(),
                next_ms: 999.0,
            },
            true,
        );
        assert!(!s.test_calibration_locked);
        assert_eq!(s.calibrated_device_offsets_ms.get("bt-earbud-1").copied(), Some(420.0));
    }

    #[test]
    fn test_mobile_trim_action_clamps_and_preserves_calibration_lock() {
        let mut s = AppSettings::default();
        s.test_calibration_locked = true;
        s.auto_sync_enabled = false;
        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::NudgeMobileTrim {
                mob_id: "mobile:p_anyphone".to_string(),
                delta_ms: 10.0,
            },
            false,
        );
        assert!(s.auto_sync_enabled);
        assert!(s.test_calibration_locked);
        assert_eq!(
            s.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_anyphone")
                .copied(),
            Some(10.0)
        );

        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::SetMobileTrim {
                mob_id: "mobile:p_anyphone".to_string(),
                trim_ms: -400.0,
            },
            false,
        );
        assert_eq!(
            s.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_anyphone")
                .copied(),
            Some(-250.0)
        );

        apply_calibrated_override_action(
            &mut s,
            CalibratedOverrideAction::NudgeMobileTrim {
                mob_id: "mobile:p_anyphone".to_string(),
                delta_ms: 900.0,
            },
            false,
        );
        assert_eq!(
            s.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_anyphone")
                .copied(),
            Some(250.0)
        );
    }
}
