use serde::{Deserialize, Serialize};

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

    pub center_algorithm: String,
    pub center_focus: f64,
    pub center_gain_db: f64,
    pub external_gain_db: f64,
    pub center_bleed_ext: f64,
    #[serde(rename = "SwapExternalLR")]
    pub swap_external_lr: bool,
    #[serde(rename = "SwapLaptopLR")]
    pub swap_laptop_lr: bool,
    pub invert_center_phase: bool,
    pub soft_limiter: bool,

    pub mute_external: bool,
    pub mute_laptop: bool,

    pub external_delay_ms: f64,
    pub laptop_delay_ms: f64,
    pub latency_mode: String,

    pub laptop_eq: EqSettings,
    pub matrix: RoutingMatrix,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            preferred_mode: "live".to_string(),
            capture_device_id: String::new(),
            external_device_id: String::new(),
            center_device_id: String::new(),
            rear_device_id: String::new(),
            rear_right_device_id: String::new(),
            woofer_device_id: String::new(),
            enable_rear: true,
            enable_woofer: true,
            rear_gain_db: 4.0,
            rear_right_gain_db: 4.5,
            woofer_gain_db: 5.5,
            rear_delay_ms: 0.0,
            rear_right_delay_ms: 0.0,
            woofer_delay_ms: 0.0,
            mute_rear: false,
            mute_rear_right: false,
            mute_woofer: false,
            woofer_crossover_hz: 175.0,
            rear_low_pass_hz: 12000.0,
            rear_ambient_mix: 0.22,
            center_algorithm: "stft_center".to_string(),
            center_focus: 0.65,
            center_gain_db: 1.5,
            external_gain_db: 0.0,
            center_bleed_ext: 0.0,
            swap_external_lr: false,
            swap_laptop_lr: false,
            invert_center_phase: false,
            soft_limiter: true,
            mute_external: false,
            mute_laptop: false,
            external_delay_ms: 110.0,
            laptop_delay_ms: 110.0,
            latency_mode: "balanced".to_string(),
            laptop_eq: EqSettings::default(),
            matrix: RoutingMatrix::strict_theater_51(),
        }
    }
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
    pub win_volume_pct: i32,
    pub win_muted: bool,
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
        }
    }
}
