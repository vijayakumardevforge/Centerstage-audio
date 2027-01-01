use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub enum LayoutProfile {
    #[default]
    Auto,
    CombineAllMono,
    Stereo20,
    Surround51,
    Surround71,
    Custom,
}

impl LayoutProfile {
    #[allow(dead_code)]
    pub const ALL: [LayoutProfile; 6] = [
        LayoutProfile::Auto,
        LayoutProfile::CombineAllMono,
        LayoutProfile::Stereo20,
        LayoutProfile::Surround51,
        LayoutProfile::Surround71,
        LayoutProfile::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LayoutProfile::Auto => "Auto Detect",
            LayoutProfile::CombineAllMono => "Combine All (Mono)",
            LayoutProfile::Stereo20 => "Stereo (2.0)",
            LayoutProfile::Surround51 => "5.1 Surround",
            LayoutProfile::Surround71 => "7.1 Surround",
            LayoutProfile::Custom => "Custom Stage",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            LayoutProfile::Auto => "Auto",
            LayoutProfile::CombineAllMono => "Mono All",
            LayoutProfile::Stereo20 => "Stereo 2.0",
            LayoutProfile::Surround51 => "5.1",
            LayoutProfile::Surround71 => "7.1",
            LayoutProfile::Custom => "Custom",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            LayoutProfile::Auto => "Automatically picks roles for connected wired, built-in, and Bluetooth speakers and opens the dashboard.",
            LayoutProfile::CombineAllMono => "Plays the exact same synchronized mono audio on every connected speaker — skips setup and jumps straight to the dashboard.",
            LayoutProfile::Stereo20 => "Visual Left & Right speaker setup. Add Center or stack multiple devices onto Left or Right.",
            LayoutProfile::Surround51 => "Interactive 5.1 room layout (FL, FC, FR, RL, RR, Sub/LFE) with multi-device stacking per channel.",
            LayoutProfile::Surround71 => "Interactive 7.1 room layout (FL, FC, FR, SL, SR, BL, BR, Sub/LFE) with multi-device stacking per channel.",
            LayoutProfile::Custom => "Freely place or stack any available devices onto any channel, including Subwoofer (bass only) or Mono All.",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default, Serialize, Deserialize)]
pub enum SpeakerRole {
    #[default]
    FrontLR,
    FrontLeft,
    FrontRight,
    Center,
    SideLeft,
    SideRight,
    RearLeft,
    RearRight,
    Subwoofer,
    MonoAll,
    MirrorAll,
}

impl SpeakerRole {
    pub const ALL: [SpeakerRole; 11] = [
        SpeakerRole::FrontLR,
        SpeakerRole::FrontLeft,
        SpeakerRole::FrontRight,
        SpeakerRole::Center,
        SpeakerRole::SideLeft,
        SpeakerRole::SideRight,
        SpeakerRole::RearLeft,
        SpeakerRole::RearRight,
        SpeakerRole::Subwoofer,
        SpeakerRole::MonoAll,
        SpeakerRole::MirrorAll,
    ];

    pub const LAPTOP_OPTIONS: [SpeakerRole; 5] = [
        SpeakerRole::Center,
        SpeakerRole::FrontLR,
        SpeakerRole::FrontLeft,
        SpeakerRole::FrontRight,
        SpeakerRole::MonoAll,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SpeakerRole::FrontLR => "Front L/R",
            SpeakerRole::FrontLeft => "Front Left",
            SpeakerRole::FrontRight => "Front Right",
            SpeakerRole::Center => "Center (Dialogue)",
            SpeakerRole::SideLeft => "Side Left",
            SpeakerRole::SideRight => "Side Right",
            SpeakerRole::RearLeft => "Rear / Back Left",
            SpeakerRole::RearRight => "Rear / Back Right",
            SpeakerRole::Subwoofer => "Subwoofer (LFE Bass Only)",
            SpeakerRole::MonoAll => "Combine All (Mono)",
            SpeakerRole::MirrorAll => "Mirror All",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            SpeakerRole::FrontLR => "Front L/R",
            SpeakerRole::FrontLeft => "Front L",
            SpeakerRole::FrontRight => "Front R",
            SpeakerRole::Center => "Center",
            SpeakerRole::SideLeft => "Side L",
            SpeakerRole::SideRight => "Side R",
            SpeakerRole::RearLeft => "Rear L",
            SpeakerRole::RearRight => "Rear R",
            SpeakerRole::Subwoofer => "Sub (LFE)",
            SpeakerRole::MonoAll => "Mono All",
            SpeakerRole::MirrorAll => "Mirror All",
        }
    }

    pub fn test_channel_key(self) -> &'static str {
        match self {
            SpeakerRole::FrontLR => "wired_stereo",
            SpeakerRole::FrontLeft => "fl",
            SpeakerRole::FrontRight => "fr",
            SpeakerRole::Center => "fc",
            SpeakerRole::SideLeft => "sl",
            SpeakerRole::SideRight => "sr",
            SpeakerRole::RearLeft => "sl",
            SpeakerRole::RearRight => "sr",
            SpeakerRole::Subwoofer => "lfe",
            SpeakerRole::MonoAll => "sync",
            SpeakerRole::MirrorAll => "wired_stereo",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default, Serialize, Deserialize)]
pub enum OutputBus {
    #[default]
    Both,
    Left,
    Right,
}

impl OutputBus {
    pub fn short_label(self) -> &'static str {
        match self {
            OutputBus::Both => "L+R",
            OutputBus::Left => "L",
            OutputBus::Right => "R",
        }
    }

    #[allow(dead_code)]
    pub fn long_label(self) -> &'static str {
        match self {
            OutputBus::Both => "Both (L+R)",
            OutputBus::Left => "Left Only (L)",
            OutputBus::Right => "Right Only (R)",
        }
    }
}

pub fn is_mobile_device_id(id: &str) -> bool {
    id.trim().to_ascii_lowercase().starts_with("mobile:")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct ConfiguredSpeakerPick {
    pub device_id: String,
    pub device_name: String,
    pub is_bluetooth: bool,
    pub bt_mac: String,
    pub role: SpeakerRole,
    #[serde(default)]
    pub output_bus: OutputBus,
}

impl ConfiguredSpeakerPick {
    pub fn is_mobile_dev(&self) -> bool {
        is_mobile_device_id(&self.device_id)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ActiveSpeakerStatus {
    pub device_id: String,
    pub device_name: String,
    pub role: SpeakerRole,
    #[serde(default)]
    pub output_bus: OutputBus,
    pub is_bluetooth: bool,
    pub path_latency_ms: f64,
    pub applied_delay_ms: f64,
    pub drift_ppm: f64,
    pub level: f64,
    pub clipping: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ChannelMix {
    #[serde(rename = "FL")]
    pub fl: f64,
    #[serde(rename = "FR")]
    pub fr: f64,
    #[serde(rename = "FC")]
    pub fc: f64,
    #[serde(rename = "LFE")]
    pub lfe: f64,
    #[serde(rename = "SL")]
    pub sl: f64,
    #[serde(rename = "SR")]
    pub sr: f64,
    #[serde(rename = "BL")]
    pub bl: f64,
    #[serde(rename = "BR")]
    pub br: f64,
    #[serde(rename = "Side")]
    pub side: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct RoutingMatrix {
    pub ext_left: ChannelMix,
    pub ext_right: ChannelMix,
    pub lap_left: ChannelMix,
    pub lap_right: ChannelMix,
    pub rear_left: ChannelMix,
    pub rear_right: ChannelMix,
    pub woofer: ChannelMix,
}

impl RoutingMatrix {
    pub fn strict_theater_51() -> Self {
        Self {
            ext_left: ChannelMix { fl: 1.0, ..Default::default() },
            ext_right: ChannelMix { fr: 1.0, ..Default::default() },
            lap_left: ChannelMix { fc: 1.0, ..Default::default() },
            lap_right: ChannelMix { fc: 1.0, ..Default::default() },
            rear_left: ChannelMix { sl: 1.0, bl: 1.0, ..Default::default() },
            rear_right: ChannelMix { sr: 1.0, br: 1.0, ..Default::default() },
            woofer: ChannelMix { lfe: 1.0, ..Default::default() },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct EqSettings {
    pub enabled: bool,
    pub high_pass_hz: f64,
    pub low_pass_hz: f64,
    pub presence_freq_hz: f64,
    pub presence_gain_db: f64,
    pub presence_q: f64,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            high_pass_hz: 165.0,
            low_pass_hz: 13500.0,
            presence_freq_hz: 2500.0,
            presence_gain_db: 2.0,
            presence_q: 0.90,
        }
    }
}

/// Unified single-profile speaker configuration (no multi-preset strip).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppSettings {
    pub device_configured: bool,
    #[serde(default = "default_false")]
    pub seen_instruction_screen: bool,
    #[serde(default)]
    pub layout_profile: LayoutProfile,
    #[serde(default = "default_true")]
    pub ask_profile_on_launch: bool,
    #[serde(default)]
    pub preferred_speaker_count: u8,
    #[serde(default = "default_true")]
    pub strict_sub_only: bool,
    pub show_technical_details: bool,
    pub laptop_manufacturer: String,
    pub laptop_os_info: String,
    pub selected_wired_output_id: String,
    pub selected_wired_output_name: String,
    pub selected_bluetooth_device: String,
    pub configured_speakers: Vec<ConfiguredSpeakerPick>,
    pub rear_mono_blend_single: bool,
    #[serde(default = "default_true")]
    pub allow_multi_bt: bool,
    #[serde(default = "default_false")]
    pub multi_bt_default_v2: bool,
    #[serde(default = "default_true")]
    pub enable_laptop_speaker: bool,
    #[serde(default = "default_laptop_role")]
    pub laptop_speaker_role: SpeakerRole,
    #[serde(default)]
    pub laptop_role_unlocked: bool,
    #[serde(default = "default_one_f64")]
    pub master_volume: f64,
    #[serde(default)]
    pub device_gains_db: BTreeMap<String, f64>,

    pub preferred_mode: String,

    pub capture_device_id: String,
    pub external_device_id: String,
    pub center_device_id: String,
    pub rear_device_id: String,
    pub rear_right_device_id: String,
    pub woofer_device_id: String,

    pub enable_rear: bool,
    pub enable_woofer: bool,
    pub rear_gain_db: f64,
    pub rear_right_gain_db: f64,
    pub woofer_gain_db: f64,
    pub rear_delay_ms: f64,
    pub rear_right_delay_ms: f64,
    pub woofer_delay_ms: f64,
    pub mute_rear: bool,
    pub mute_rear_right: bool,
    pub mute_woofer: bool,
    pub woofer_crossover_hz: f64,
    pub rear_low_pass_hz: f64,
    pub rear_ambient_mix: f64,
    #[serde(default = "default_true")]
    pub live_stereo_surround: bool,

    pub center_algorithm: String,
    pub center_focus: f64,
    pub center_gain_db: f64,
    pub external_gain_db: f64,
    #[serde(default)]
    pub front_right_gain_db: f64,
    pub center_bleed_ext: f64,
    #[serde(rename = "SwapExternalLR")]
    pub swap_external_lr: bool,
    #[serde(rename = "SwapLaptopLR")]
    pub swap_laptop_lr: bool,
    pub invert_center_phase: bool,
    pub soft_limiter: bool,

    pub mute_external: bool,
    #[serde(default)]
    pub mute_front_right: bool,
    pub mute_laptop: bool,

    pub external_delay_ms: f64,
    pub laptop_delay_ms: f64,
    pub latency_mode: String,
    pub auto_sync_enabled: bool,
    #[serde(default = "default_true")]
    pub volume_overlay_enabled: bool,
    #[serde(default = "default_overlay_hotkey")]
    pub volume_overlay_hotkey: String,
    #[serde(default = "default_false")]
    pub virtual_master_output: bool,
    #[serde(default)]
    pub virtual_master_prev_default_id: String,
    #[serde(default = "default_false")]
    pub mobile_bridge_enabled: bool,
    #[serde(default = "default_mobile_port")]
    pub mobile_bridge_port: u16,
    #[serde(default)]
    pub mobile_bridge_pin: String,
    #[serde(default = "default_false")]
    pub strict_isolation_v1: bool,
    #[serde(default = "default_false")]
    pub test_calibration_locked: bool,
    #[serde(default)]
    pub test_calibrated_summary: String,
    pub calibrated_device_offsets_ms: BTreeMap<String, f64>,
    #[serde(default)]
    pub scanned_device_channels: BTreeMap<String, i32>,

    pub laptop_eq: EqSettings,
    pub matrix: RoutingMatrix,
}

fn default_false() -> bool {
    false
}

fn default_true() -> bool {
    true
}

fn default_laptop_role() -> SpeakerRole {
    SpeakerRole::Center
}

fn default_one_f64() -> f64 {
    1.0
}

fn default_overlay_hotkey() -> String {
    "Ctrl+Shift+.".to_string()
}

fn default_mobile_port() -> u16 {
    48250
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            device_configured: false,
            seen_instruction_screen: false,
            layout_profile: LayoutProfile::Auto,
            ask_profile_on_launch: true,
            preferred_speaker_count: 0,
            strict_sub_only: true,
            show_technical_details: false,
            laptop_manufacturer: String::new(),
            laptop_os_info: String::new(),
            selected_wired_output_id: String::new(),
            selected_wired_output_name: String::new(),
            selected_bluetooth_device: String::new(),
            configured_speakers: Vec::new(),
            rear_mono_blend_single: true,
            allow_multi_bt: true,
            multi_bt_default_v2: true,
            enable_laptop_speaker: true,
            laptop_speaker_role: SpeakerRole::Center,
            laptop_role_unlocked: false,
            master_volume: 1.0,
            device_gains_db: BTreeMap::new(),
            preferred_mode: "live".to_string(),
            capture_device_id: String::new(),
            external_device_id: String::new(),
            center_device_id: String::new(),
            rear_device_id: String::new(),
            rear_right_device_id: String::new(),
            woofer_device_id: String::new(),
            enable_rear: true,
            enable_woofer: true,
            rear_gain_db: 0.0,
            rear_right_gain_db: 0.0,
            woofer_gain_db: 4.0,
            rear_delay_ms: 0.0,
            rear_right_delay_ms: 0.0,
            woofer_delay_ms: 0.0,
            mute_rear: false,
            mute_rear_right: false,
            mute_woofer: false,
            woofer_crossover_hz: 88.0,
            rear_low_pass_hz: 12000.0,
            rear_ambient_mix: 0.0,
            live_stereo_surround: true,
            center_algorithm: "fast_center".to_string(),
            center_focus: 0.65,
            center_gain_db: 1.0,
            external_gain_db: 0.0,
            front_right_gain_db: 0.0,
            center_bleed_ext: 0.0,
            swap_external_lr: false,
            swap_laptop_lr: false,
            invert_center_phase: false,
            soft_limiter: true,
            mute_external: false,
            mute_front_right: false,
            mute_laptop: false,
            external_delay_ms: 0.0,
            laptop_delay_ms: 0.0,
            latency_mode: "balanced".to_string(),
            auto_sync_enabled: true,
            volume_overlay_enabled: true,
            volume_overlay_hotkey: default_overlay_hotkey(),
            virtual_master_output: false,
            virtual_master_prev_default_id: String::new(),
            mobile_bridge_enabled: false,
            mobile_bridge_port: 48250,
            mobile_bridge_pin: String::new(),
            strict_isolation_v1: true,
            test_calibration_locked: false,
            test_calibrated_summary: String::new(),
            calibrated_device_offsets_ms: BTreeMap::new(),
            scanned_device_channels: BTreeMap::new(),
            laptop_eq: EqSettings::default(),
            matrix: RoutingMatrix::strict_theater_51(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct VirtualBridgeCableInfo {
    pub render_id: String,
    pub render_name: String,
    pub render_channels: i32,
    #[allow(dead_code)]
    pub capture_id: String,
    #[allow(dead_code)]
    pub capture_name: String,
    pub driver_label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub flow: String,
    pub channels: i32,
    pub sample_rate: i32,
    pub bits_per_sample: i32,
    pub is_default: bool,
    pub min_period_ms: f64,
    pub default_period_ms: f64,
    pub is_external_hint: bool,
    pub is_laptop_hint: bool,
    pub is_bluetooth: bool,
    #[serde(default)]
    pub is_mobile: bool,
    pub win_volume_pct: i32,
    pub win_muted: bool,
    pub state_bits: u32,
    pub state_label: String,
    pub container_id: String,
    pub instance_id: String,
    pub interface_name: String,
    pub bt_mac: String,
    pub bt_profile: String,
}

impl AudioDeviceInfo {
    pub fn is_active(&self) -> bool {
        self.state_bits == 0 || self.state_bits == 1
    }
}

/// Stable key used to store per-device physical channel overrides (`1-ch Mono` vs `2-ch L/R`).
pub fn device_channel_override_key(dev: &AudioDeviceInfo) -> String {
    if !dev.bt_mac.trim().is_empty() {
        format!("bt:{}", dev.bt_mac.trim().to_ascii_uppercase())
    } else {
        dev.id.trim().to_ascii_lowercase()
    }
}

/// Applies persisted user/scanner physical channel overrides to enumerated audio endpoints.
pub fn apply_scanned_device_channels(
    devices: &mut [AudioDeviceInfo],
    overrides: &BTreeMap<String, i32>,
) {
    if overrides.is_empty() {
        return;
    }
    for dev in devices {
        if dev.flow != "render" {
            continue;
        }
        let bt_key = device_channel_override_key(dev);
        let id_key = dev.id.trim().to_ascii_lowercase();
        if let Some(&ch) = overrides.get(&bt_key).or_else(|| overrides.get(&id_key)) {
            dev.channels = ch.clamp(1, 8);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TesterState {
    pub active: bool,
    pub channel: String,
    pub pan: f64,
    pub volume: f64,
    pub playing: bool,
}

impl Default for TesterState {
    fn default() -> Self {
        Self {
            active: false,
            channel: "none".to_string(),
            pan: 0.0,
            volume: 0.55,
            playing: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaTrackInfo {
    pub index: i32,
    pub stream_index: i32,
    pub language: String,
    pub title: String,
    pub codec: String,
    pub channels: i32,
    pub channel_layout: String,
    pub is_text_subtitle: bool,
}

impl Default for MediaTrackInfo {
    fn default() -> Self {
        Self {
            index: 0,
            stream_index: 0,
            language: "und".to_string(),
            title: String::new(),
            codec: String::new(),
            channels: 0,
            channel_layout: String::new(),
            is_text_subtitle: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaState {
    pub loaded: bool,
    pub file_path: String,
    pub file_name: String,
    pub playing: bool,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub channels: i32,
    pub sample_rate: i32,
    pub channel_layout: String,
    pub volume: f64,
    pub decoder_name: String,
    pub error: String,
    pub has_video: bool,
    pub video_codec: String,
    pub width: i32,
    pub height: i32,
    pub needs_remux: bool,
    pub needs_transcode: bool,
    pub load_version: i32,
    pub audio_track_index: i32,
    pub audio_tracks: Vec<MediaTrackInfo>,
    pub subtitle_tracks: Vec<MediaTrackInfo>,
    pub selected_subtitle_index: i32,
    pub external_subtitle_name: String,
    pub av_offset_ms: f64,
}

impl Default for MediaState {
    fn default() -> Self {
        Self {
            loaded: false,
            file_path: String::new(),
            file_name: String::new(),
            playing: false,
            position_sec: 0.0,
            duration_sec: 0.0,
            channels: 0,
            sample_rate: 0,
            channel_layout: String::new(),
            volume: 0.85,
            decoder_name: String::new(),
            error: String::new(),
            has_video: false,
            video_codec: String::new(),
            width: 0,
            height: 0,
            needs_remux: false,
            needs_transcode: false,
            load_version: 0,
            audio_track_index: 0,
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
            selected_subtitle_index: -2,
            external_subtitle_name: String::new(),
            av_offset_ms: 0.0,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AutoSyncStep {
    pub label: String,
    pub detail: String,
    pub done: bool,
    pub active: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AutoSyncStatus {
    pub running: bool,
    pub completed: bool,
    pub used_mic: bool,
    pub needs_ear_guide: bool,
    pub current_step: String,
    pub steps: Vec<AutoSyncStep>,
    pub measured_front_ms: f64,
    pub measured_center_ms: f64,
    pub measured_bt_ms: f64,
    pub summary_message: String,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Test30sChannelResult {
    pub channel_label: String,
    pub device_name: String,
    pub role_short: String,
    pub target_hz: f64,
    pub measured_hz: f64,
    pub freq_err_hz: f64,
    pub snr_db: f64,
    pub spikes: u32,
    pub bt_glitches: u32,
    pub passed: bool,
    pub is_sub: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Test30sLatencyRound {
    pub round: u8,
    pub device_name: String,
    pub diff_ms: f64,
    pub extra_air_ms: f64,
    pub snr_lap: f64,
    pub snr_bt: f64,
    pub valid: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Test30sStatus {
    pub running: bool,
    pub completed: bool,
    pub cancelled: bool,
    pub used_mic: bool,
    pub mic_name: String,
    pub phase: String,
    pub phase_label: String,
    pub elapsed_sec: f64,
    pub total_sec: f64,
    pub active_channel: String,
    pub active_target_hz: f64,
    pub latest_measured_hz: f64,
    pub latest_snr_db: f64,
    pub underruns: u32,
    pub overruns: u32,
    pub pad_zero_hits: u32,
    pub drift_ppm: f64,
    pub mean_diff_ms: f64,
    pub jitter_ms: f64,
    pub channel_results: Vec<Test30sChannelResult>,
    pub latency_rounds: Vec<Test30sLatencyRound>,
    pub adjustments: Vec<String>,
    pub recommended_latency_mode: String,
    pub summary: String,
    pub error: String,
    pub max_rounds_per_bt: u8,
    pub converged_early: bool,
    pub quiet_mic_bt_names: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum RoutingPresetChoice {
    Strict51,
    MirrorAll,
    FrontOnly,
    SwapLR,
}

impl RoutingPresetChoice {
    pub fn label(self) -> &'static str {
        match self {
            RoutingPresetChoice::Strict51 => "Strict 5.1 Split",
            RoutingPresetChoice::MirrorAll => "Mirror All",
            RoutingPresetChoice::FrontOnly => "Front L/R Only",
            RoutingPresetChoice::SwapLR => "Swap Front L <-> R",
        }
    }
}

/// Recommends the best 5.1/7.1 channel routing preset matching the user's connected/configured channels.
pub fn recommended_routing_preset_for_setup(s: &AppSettings) -> RoutingPresetChoice {
    if s.layout_profile == LayoutProfile::CombineAllMono
        || s.configured_speakers
            .iter()
            .any(|p| matches!(p.role, SpeakerRole::MonoAll | SpeakerRole::MirrorAll))
    {
        return RoutingPresetChoice::MirrorAll;
    }

    let has_front_lr = s.configured_speakers.iter().any(|p| {
        matches!(
            p.role,
            SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight
        )
    }) || !s.external_device_id.is_empty()
        || (s.enable_laptop_speaker
            && matches!(
                s.laptop_speaker_role,
                SpeakerRole::FrontLR | SpeakerRole::FrontLeft | SpeakerRole::FrontRight
            ));

    let has_center = s
        .configured_speakers
        .iter()
        .any(|p| p.role == SpeakerRole::Center)
        || (s.enable_laptop_speaker
            && s.laptop_speaker_role == SpeakerRole::Center
            && !s.center_device_id.is_empty());

    if has_front_lr && !has_center {
        return RoutingPresetChoice::FrontOnly;
    }

    RoutingPresetChoice::Strict51
}

/// Applies one of the 4 Cinema 5.1/7.1 routing presets onto `AppSettings` cleanly.
pub fn apply_routing_preset_to_settings(s: &mut AppSettings, choice: RoutingPresetChoice) {
    match choice {
        RoutingPresetChoice::Strict51 => {
            s.matrix = RoutingMatrix::strict_theater_51();
            s.center_bleed_ext = 0.0;
            s.rear_ambient_mix = 0.0;
        }
        RoutingPresetChoice::MirrorAll => {
            s.matrix.ext_left = ChannelMix {
                fl: 1.0,
                fc: 0.7,
                lfe: 0.45,
                sl: 0.7,
                bl: 0.6,
                ..Default::default()
            };
            s.matrix.ext_right = ChannelMix {
                fr: 1.0,
                fc: 0.7,
                lfe: 0.45,
                sr: 0.7,
                br: 0.6,
                ..Default::default()
            };
            s.matrix.lap_left = ChannelMix {
                fl: 1.0,
                fc: 0.7,
                lfe: 0.25,
                sl: 0.7,
                bl: 0.6,
                ..Default::default()
            };
            s.matrix.lap_right = ChannelMix {
                fr: 1.0,
                fc: 0.7,
                lfe: 0.25,
                sr: 0.7,
                br: 0.6,
                ..Default::default()
            };
        }
        RoutingPresetChoice::FrontOnly => {
            let has_rear = s.enable_rear
                && (!s.rear_device_id.is_empty()
                    || !s.rear_right_device_id.is_empty()
                    || s.configured_speakers.iter().any(|p| {
                        matches!(
                            p.role,
                            SpeakerRole::RearLeft
                                | SpeakerRole::RearRight
                                | SpeakerRole::SideLeft
                                | SpeakerRole::SideRight
                        )
                    }));
            let has_sub = s.enable_woofer
                && (!s.woofer_device_id.is_empty()
                    || s.configured_speakers
                        .iter()
                        .any(|p| p.role == SpeakerRole::Subwoofer));
            s.matrix.ext_left = ChannelMix {
                fl: 1.0,
                fc: 0.7,
                lfe: if has_sub { 0.0 } else { 0.5 },
                sl: if has_rear { 0.0 } else { 0.7 },
                bl: if has_rear { 0.0 } else { 0.6 },
                ..Default::default()
            };
            s.matrix.ext_right = ChannelMix {
                fr: 1.0,
                fc: 0.7,
                lfe: if has_sub { 0.0 } else { 0.5 },
                sr: if has_rear { 0.0 } else { 0.7 },
                br: if has_rear { 0.0 } else { 0.6 },
                ..Default::default()
            };
            s.matrix.lap_left = ChannelMix::default();
            s.matrix.lap_right = ChannelMix::default();
            s.matrix.rear_left = ChannelMix {
                sl: 1.0,
                bl: 1.0,
                ..Default::default()
            };
            s.matrix.rear_right = ChannelMix {
                sr: 1.0,
                br: 1.0,
                ..Default::default()
            };
            s.matrix.woofer = ChannelMix {
                lfe: 1.0,
                ..Default::default()
            };
            s.center_bleed_ext = 0.0;
        }
        RoutingPresetChoice::SwapLR => {
            std::mem::swap(&mut s.matrix.ext_left, &mut s.matrix.ext_right);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Test30sAdjustment {
    pub calibrated_offsets_ms: BTreeMap<String, f64>,
    pub latency_mode: Option<String>,
    pub woofer_crossover_hz: Option<f64>,
    pub routing_preset: Option<RoutingPresetChoice>,
    pub laptop_makeup_gain: Option<(String, SpeakerRole, f64)>,
    pub lock_calibrated_values: bool,
    pub reset_manual_trims: bool,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct EngineTelemetry {
    pub running: bool,
    pub mode: String,
    pub status: String,
    pub error: String,
    pub warning: String,
    pub feedback_blocked: bool,
    pub sample_rate: i32,
    pub estimated_latency_ms: f64,
    pub buffer_fill_ms: f64,
    pub drift_ppm: f64,
    pub signal_detected: bool,
    pub any_bt_active: bool,
    pub bt_bypass_active: bool,
    pub bt_software_delay_ms: f64,
    pub bt_hardware_floor_ms: f64,
    pub min_floor_delay_ms: f64,
    pub active_align_delay_ms: f64,
    pub calibrated_rear: bool,
    pub sync_note: String,
    pub applied_delay_front_ms: f64,
    pub applied_delay_center_ms: f64,
    pub applied_delay_rear_ms: f64,
    pub applied_delay_rear_right_ms: f64,
    pub applied_delay_woofer_ms: f64,
    pub path_latency_front_ms: f64,
    pub path_latency_center_ms: f64,
    pub path_latency_rear_ms: f64,
    pub path_latency_rear_right_ms: f64,
    pub path_latency_woofer_ms: f64,

    pub capture_device_name: String,
    pub external_device_name: String,
    pub center_device_name: String,
    pub rear_device_name: String,
    pub rear_right_device_name: String,
    pub woofer_device_name: String,
    pub active_capture_id: String,
    pub active_external_id: String,
    pub active_center_id: String,
    pub active_rear_id: String,
    pub active_rear_right_id: String,
    pub active_woofer_id: String,
    pub active_external_audio_dev_id: String,
    pub active_external_audio_dev_name: String,

    pub in_left: f64,
    pub in_right: f64,
    pub in_center: f64,
    pub in_side: f64,
    pub ext_left: f64,
    pub ext_right: f64,
    pub lap_left: f64,
    pub lap_right: f64,
    pub rear_left: f64,
    pub rear_right: f64,
    pub woofer_level: f64,
    pub center_activity: f64,
    pub pan_position: f64,
    pub ext_clipping: bool,
    pub lap_clipping: bool,
    pub rear_clipping: bool,
    pub woofer_clipping: bool,

    pub source_levels: Vec<f64>,
    pub center_spectrum: Vec<f64>,

    pub media: MediaState,
    pub tester: TesterState,
    pub auto_sync: AutoSyncStatus,
    pub active_speakers: Vec<ActiveSpeakerStatus>,
    pub adapter_blocked_bt_ids: Vec<String>,
    pub virtual_bridge_installed: bool,
    pub virtual_bridge_driver: String,
    pub virtual_bridge_active: bool,
}

impl Default for EngineTelemetry {
    fn default() -> Self {
        Self {
            running: false,
            mode: "live".to_string(),
            status: "Stopped".to_string(),
            error: String::new(),
            warning: String::new(),
            feedback_blocked: false,
            sample_rate: 48000,
            estimated_latency_ms: 0.0,
            buffer_fill_ms: 0.0,
            drift_ppm: 0.0,
            signal_detected: false,
            any_bt_active: false,
            bt_bypass_active: true,
            bt_software_delay_ms: 0.0,
            bt_hardware_floor_ms: 0.0,
            min_floor_delay_ms: 0.0,
            active_align_delay_ms: 0.0,
            calibrated_rear: false,
            sync_note: String::new(),
            applied_delay_front_ms: 0.0,
            applied_delay_center_ms: 0.0,
            applied_delay_rear_ms: 0.0,
            applied_delay_rear_right_ms: 0.0,
            applied_delay_woofer_ms: 0.0,
            path_latency_front_ms: 0.0,
            path_latency_center_ms: 0.0,
            path_latency_rear_ms: 0.0,
            path_latency_rear_right_ms: 0.0,
            path_latency_woofer_ms: 0.0,
            capture_device_name: String::new(),
            external_device_name: String::new(),
            center_device_name: String::new(),
            rear_device_name: String::new(),
            rear_right_device_name: String::new(),
            woofer_device_name: String::new(),
            active_capture_id: String::new(),
            active_external_id: String::new(),
            active_center_id: String::new(),
            active_rear_id: String::new(),
            active_rear_right_id: String::new(),
            active_woofer_id: String::new(),
            active_external_audio_dev_id: String::new(),
            active_external_audio_dev_name: String::new(),
            in_left: 0.0,
            in_right: 0.0,
            in_center: 0.0,
            in_side: 0.0,
            ext_left: 0.0,
            ext_right: 0.0,
            lap_left: 0.0,
            lap_right: 0.0,
            rear_left: 0.0,
            rear_right: 0.0,
            woofer_level: 0.0,
            center_activity: 0.0,
            pan_position: 0.0,
            ext_clipping: false,
            lap_clipping: false,
            rear_clipping: false,
            woofer_clipping: false,
            source_levels: vec![0.0; 6],
            center_spectrum: vec![0.0; 16],
            media: MediaState::default(),
            tester: TesterState::default(),
            auto_sync: AutoSyncStatus::default(),
            active_speakers: Vec::new(),
            adapter_blocked_bt_ids: Vec::new(),
            virtual_bridge_installed: false,
            virtual_bridge_driver: String::new(),
            virtual_bridge_active: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pick(id: &str, role: SpeakerRole, bus: OutputBus) -> ConfiguredSpeakerPick {
        ConfiguredSpeakerPick {
            device_id: id.to_string(),
            device_name: id.to_string(),
            is_bluetooth: false,
            bt_mac: String::new(),
            role,
            output_bus: bus,
        }
    }

    #[test]
    fn test_recommended_routing_preset_matches_user_channels() {
        // 1. Combine All (Mono) -> MirrorAll
        let mut s = AppSettings::default();
        s.layout_profile = LayoutProfile::CombineAllMono;
        s.configured_speakers = vec![mk_pick("realtek", SpeakerRole::MonoAll, OutputBus::Both)];
        assert_eq!(recommended_routing_preset_for_setup(&s), RoutingPresetChoice::MirrorAll);
        apply_routing_preset_to_settings(&mut s, RoutingPresetChoice::MirrorAll);
        assert_eq!(s.matrix.ext_left.fl, 1.0);
        assert_eq!(s.matrix.lap_left.fl, 1.0);

        // 2. Stereo 2.0 (Front L + R on Realtek, NO Center) -> FrontOnly
        let mut s = AppSettings::default();
        s.layout_profile = LayoutProfile::Stereo20;
        s.enable_laptop_speaker = true;
        s.laptop_speaker_role = SpeakerRole::FrontLeft;
        s.external_device_id = "realtek".to_string();
        s.center_device_id = "realtek".to_string(); // even if set on same laptop endpoint, role is FrontLeft
        s.configured_speakers = vec![
            mk_pick("realtek", SpeakerRole::FrontLeft, OutputBus::Left),
            mk_pick("realtek", SpeakerRole::FrontRight, OutputBus::Right),
        ];
        assert_eq!(recommended_routing_preset_for_setup(&s), RoutingPresetChoice::FrontOnly);
        apply_routing_preset_to_settings(&mut s, RoutingPresetChoice::FrontOnly);
        assert_eq!(s.matrix.ext_left.fl, 1.0);
        assert_eq!(s.matrix.ext_left.fc, 0.7);
        assert_eq!(s.matrix.lap_left.fc, 0.0);
        assert_eq!(s.matrix.lap_left.fl, 0.0);

        // 3. Stereo 2.0 + Dedicated Center (3 channels) -> Strict51
        s.configured_speakers.push(mk_pick("lap", SpeakerRole::Center, OutputBus::Both));
        assert_eq!(recommended_routing_preset_for_setup(&s), RoutingPresetChoice::Strict51);
        apply_routing_preset_to_settings(&mut s, RoutingPresetChoice::Strict51);
        assert_eq!(s.matrix.lap_left.fc, 1.0);
        assert_eq!(s.matrix.ext_left.fc, 0.0);
    }
}
