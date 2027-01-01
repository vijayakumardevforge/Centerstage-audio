use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::models::{AppSettings, RoutingMatrix};

pub struct SettingsStore {
    file_path: PathBuf,
    settings: Mutex<AppSettings>,
    revision: AtomicU64,
}

impl SettingsStore {
    pub fn new(base_dir: &Path) -> Self {
        let data_dir = base_dir.join("data");
        let _ = fs::create_dir_all(&data_dir);
        let file_path = data_dir.join("settings.json");

        let loaded = Self::load_or_default(&file_path);
        Self {
            file_path,
            settings: Mutex::new(loaded),
            revision: AtomicU64::new(1),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn file_path_str(&self) -> String {
        self.file_path.to_string_lossy().into_owned()
    }

    pub fn get(&self) -> AppSettings {
        self.settings.lock().unwrap().clone()
    }

    pub fn save(&self, incoming: AppSettings, persist: bool) -> AppSettings {
        let clean = normalize_settings(incoming);
        {
            let mut guard = self.settings.lock().unwrap();
            *guard = clean.clone();
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
        if persist {
            self.write_to_disk(&clean);
        }
        clean
    }

    pub fn reset_defaults(&self) -> AppSettings {
        let def = AppSettings::default();
        {
            let mut guard = self.settings.lock().unwrap();
            *guard = def.clone();
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.write_to_disk(&def);
        def
    }

    fn load_or_default(path: &Path) -> AppSettings {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(mut parsed) = serde_json::from_str::<AppSettings>(&text) {
                let mut needs_persist = !parsed.strict_isolation_v1;
                if !parsed.multi_bt_default_v2 {
                    parsed.allow_multi_bt = true;
                    parsed.multi_bt_default_v2 = true;
                    needs_persist = true;
                }
                if parsed.enable_laptop_speaker
                    && parsed.laptop_speaker_role == crate::models::SpeakerRole::Center
                    && !parsed.center_device_id.is_empty()
                    && parsed.configured_speakers.iter().any(|p| {
                        p.device_id.eq_ignore_ascii_case(&parsed.center_device_id)
                            && p.role == crate::models::SpeakerRole::Center
                            && p.is_bluetooth
                    })
                {
                    parsed.enable_laptop_speaker = false;
                    needs_persist = true;
                }
                let norm = normalize_settings(parsed);
                if needs_persist {
                    Self::write_path(path, &norm);
                }
                return norm;
            }
        }
        let def = AppSettings::default();
        Self::write_path(path, &def);
        def
    }

    fn write_to_disk(&self, s: &AppSettings) {
        Self::write_path(&self.file_path, s);
    }

    fn write_path(path: &Path, s: &AppSettings) {
        if let Ok(json_text) = serde_json::to_string_pretty(s) {
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, json_text).is_ok() {
                if path.exists() {
                    let _ = fs::remove_file(path);
                }
                let _ = fs::rename(&tmp, path);
            }
        }
    }
}

pub fn normalize_settings(mut s: AppSettings) -> AppSettings {
    if s.latency_mode.is_empty() {
        s.latency_mode = "balanced".to_string();
    }
    if s.center_algorithm.is_empty() {
        s.center_algorithm = "fast_center".to_string();
    }
    if s.preferred_mode.is_empty() {
        s.preferred_mode = "live".to_string();
    }
    s.volume_overlay_hotkey = crate::hotkey_overlay::canonicalize_hotkey_or_default(&s.volume_overlay_hotkey);
    if s.mobile_bridge_port < 1024 {
        s.mobile_bridge_port = 48250;
    }
    s.mobile_bridge_pin = s
        .mobile_bridge_pin
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    s.center_focus = clamp(s.center_focus, 0.0, 1.0);
    s.master_volume = clamp(s.master_volume, 0.0, 1.25);
    s.center_gain_db = clamp(s.center_gain_db, -24.0, 18.0);
    s.external_gain_db = clamp(s.external_gain_db, -24.0, 18.0);
    s.front_right_gain_db = clamp(s.front_right_gain_db, -24.0, 18.0);
    s.rear_gain_db = clamp(s.rear_gain_db, -24.0, 18.0);
    s.rear_right_gain_db = clamp(s.rear_right_gain_db, -24.0, 18.0);
    s.woofer_gain_db = clamp(s.woofer_gain_db, -24.0, 18.0);
    s.device_gains_db.retain(|k, v| {
        if k.trim().is_empty() || !v.is_finite() {
            return false;
        }
        *v = clamp(*v, -24.0, 18.0);
        true
    });
    s.center_bleed_ext = clamp(s.center_bleed_ext, 0.0, 1.0);
    s.external_delay_ms = clamp(s.external_delay_ms, -250.0, 450.0);
    s.laptop_delay_ms = clamp(s.laptop_delay_ms, -250.0, 450.0);
    s.rear_delay_ms = clamp(s.rear_delay_ms, -250.0, 450.0);
    s.rear_right_delay_ms = clamp(s.rear_right_delay_ms, -250.0, 450.0);
    s.woofer_delay_ms = clamp(s.woofer_delay_ms, -250.0, 450.0);
    s.calibrated_device_offsets_ms.retain(|k, v| {
        if k.trim().is_empty() || !v.is_finite() {
            return false;
        }
        *v = if k.starts_with("mobile_trim::") {
            clamp(*v, -250.0, 250.0)
        } else if k.starts_with("mobile") {
            clamp(*v, 0.0, 550.0)
        } else {
            clamp(*v, 0.0, 450.0)
        };
        true
    });
    s.preferred_speaker_count = s.preferred_speaker_count.min(16);
    s.configured_speakers
        .retain(|p| !p.device_name.trim().is_empty() || !p.device_id.trim().is_empty());
    s.woofer_crossover_hz = clamp(s.woofer_crossover_hz, 40.0, 250.0);
    s.rear_low_pass_hz = clamp(s.rear_low_pass_hz, 2000.0, 19000.0);
    s.rear_ambient_mix = clamp(s.rear_ambient_mix, 0.0, 1.0);

    s.laptop_eq.high_pass_hz = clamp(s.laptop_eq.high_pass_hz, 30.0, 500.0);
    s.laptop_eq.low_pass_hz = clamp(s.laptop_eq.low_pass_hz, 2000.0, 20000.0);
    s.laptop_eq.presence_freq_hz = clamp(s.laptop_eq.presence_freq_hz, 600.0, 6000.0);
    s.laptop_eq.presence_gain_db = clamp(s.laptop_eq.presence_gain_db, -8.0, 12.0);
    s.laptop_eq.presence_q = clamp(s.laptop_eq.presence_q, 0.4, 4.0);

    // Migrate legacy hidden ambient bleed & asymmetric default rear gains cleanly once
    if !s.strict_isolation_v1 {
        s.rear_ambient_mix = 0.0;
        if (s.rear_gain_db - 4.0).abs() < 0.05 {
            s.rear_gain_db = 0.0;
        }
        if (s.rear_right_gain_db - 4.5).abs() < 0.05 {
            s.rear_right_gain_db = 0.0;
        }
        if (s.center_gain_db - 1.5).abs() < 0.05 {
            s.center_gain_db = 1.0;
        }
        if (s.woofer_gain_db - 5.5).abs() < 0.05 {
            s.woofer_gain_db = 2.0;
        }
        s.strict_isolation_v1 = true;
    }

    // Ensure matrix rows aren't completely zeroed on malformed imports
    let m_sum = s.matrix.ext_left.fl + s.matrix.ext_right.fr + s.matrix.lap_left.fc;
    if m_sum <= 0.001 && !s.mute_external && !s.mute_laptop {
        s.matrix = RoutingMatrix::strict_theater_51();
    }
    s
}

fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if !v.is_finite() {
        return lo;
    }
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_json_migrates_ambient_bleed_and_asym_rear_gains() {
        let legacy_json = r#"{
            "DeviceConfigured": true,
            "RearAmbientMix": 0.22,
            "RearGainDb": 4.0,
            "RearRightGainDb": 4.5,
            "CenterGainDb": 1.5,
            "WooferGainDb": 5.5
        }"#;
        let parsed: AppSettings = serde_json::from_str(legacy_json).expect("parse legacy json");
        assert!(!parsed.strict_isolation_v1);
        let norm = normalize_settings(parsed);
        assert!(norm.strict_isolation_v1);
        assert_eq!(norm.rear_ambient_mix, 0.0);
        assert_eq!(norm.rear_gain_db, 0.0);
        assert_eq!(norm.rear_right_gain_db, 0.0);
        assert_eq!(norm.center_gain_db, 1.0);
        assert_eq!(norm.woofer_gain_db, 2.0);
    }

    #[test]
    fn test_virtual_master_output_defaults_false_on_legacy_json() {
        let parsed: AppSettings = serde_json::from_str(r#"{"DeviceConfigured": true}"#).unwrap();
        assert!(!parsed.virtual_master_output);
        assert!(parsed.virtual_master_prev_default_id.is_empty());
        assert!(!parsed.mobile_bridge_enabled);
        assert_eq!(parsed.mobile_bridge_port, 48250);
        assert!(parsed.volume_overlay_enabled);
        assert_eq!(parsed.volume_overlay_hotkey, "Ctrl+Shift+.");
    }

    #[test]
    fn test_load_heals_stale_enable_laptop_when_bt_assigned_to_center() {
        let dir = std::env::temp_dir().join("cs_test_heal_bt_center");
        let _ = fs::remove_dir_all(&dir);
        let data_dir = dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let bad_json = r#"{
            "DeviceConfigured": true,
            "StrictIsolationV1": true,
            "MultiBtDefaultV2": true,
            "EnableLaptopSpeaker": true,
            "LaptopSpeakerRole": "Center",
            "CenterDeviceId": "bt-center-1",
            "ConfiguredSpeakers": [
                {
                    "DeviceId": "bt-center-1",
                    "DeviceName": "Headphones (BT SPEAKER)",
                    "IsBluetooth": true,
                    "BtMac": "B83BB0979A4A",
                    "Role": "Center",
                    "OutputBus": "Both"
                }
            ]
        }"#;
        fs::write(data_dir.join("settings.json"), bad_json).unwrap();
        let store = SettingsStore::new(&dir);
        assert!(!store.get().enable_laptop_speaker);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_normalize_preserves_signed_mobile_trim_and_clamps_wireless_offsets() {
        let mut s = AppSettings::default();
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_lg".to_string(), -120.0);
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_moto".to_string(), 85.5);
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_over".to_string(), 999.0);
        s.calibrated_device_offsets_ms
            .insert("mobile_trim::mobile:p_under".to_string(), -999.0);
        s.calibrated_device_offsets_ms
            .insert("mobile_hw::mobile:p_lg".to_string(), 410.0);
        s.calibrated_device_offsets_ms
            .insert("mobile:p_over".to_string(), 900.0);
        s.calibrated_device_offsets_ms
            .insert("bt-x1".to_string(), 311.2);
        s.calibrated_device_offsets_ms
            .insert("bt-over".to_string(), 700.0);

        let norm = normalize_settings(s);
        assert_eq!(
            norm.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_lg")
                .copied(),
            Some(-120.0)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_moto")
                .copied(),
            Some(85.5)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_over")
                .copied(),
            Some(250.0)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms
                .get("mobile_trim::mobile:p_under")
                .copied(),
            Some(-250.0)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms
                .get("mobile_hw::mobile:p_lg")
                .copied(),
            Some(410.0)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms.get("mobile:p_over").copied(),
            Some(550.0)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms.get("bt-x1").copied(),
            Some(311.2)
        );
        assert_eq!(
            norm.calibrated_device_offsets_ms.get("bt-over").copied(),
            Some(450.0)
        );
    }
}
