use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::models::{AppSettings, RoutingMatrix};

pub struct SettingsStore {
    file_path: PathBuf,
    settings: Mutex<AppSettings>,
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
        }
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
        self.write_to_disk(&def);
        def
    }

    fn load_or_default(path: &Path) -> AppSettings {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(parsed) = serde_json::from_str::<AppSettings>(&text) {
                return normalize_settings(parsed);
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
        s.center_algorithm = "stft_center".to_string();
    }
    if s.preferred_mode.is_empty() {
        s.preferred_mode = "live".to_string();
    }
    s.center_focus = clamp(s.center_focus, 0.0, 1.0);
    s.center_gain_db = clamp(s.center_gain_db, -24.0, 15.0);
    s.external_gain_db = clamp(s.external_gain_db, -24.0, 12.0);
    s.rear_gain_db = clamp(s.rear_gain_db, -24.0, 15.0);
    s.rear_right_gain_db = clamp(s.rear_right_gain_db, -24.0, 15.0);
    s.woofer_gain_db = clamp(s.woofer_gain_db, -24.0, 15.0);
    s.center_bleed_ext = clamp(s.center_bleed_ext, 0.0, 1.0);
    s.external_delay_ms = clamp(s.external_delay_ms, 0.0, 450.0);
    s.laptop_delay_ms = clamp(s.laptop_delay_ms, 0.0, 450.0);
    s.rear_delay_ms = clamp(s.rear_delay_ms, 0.0, 450.0);
    s.rear_right_delay_ms = clamp(s.rear_right_delay_ms, 0.0, 450.0);
    s.woofer_delay_ms = clamp(s.woofer_delay_ms, 0.0, 450.0);
    s.woofer_crossover_hz = clamp(s.woofer_crossover_hz, 45.0, 250.0);
    s.rear_low_pass_hz = clamp(s.rear_low_pass_hz, 2000.0, 19000.0);
    s.rear_ambient_mix = clamp(s.rear_ambient_mix, 0.0, 1.0);

    s.laptop_eq.high_pass_hz = clamp(s.laptop_eq.high_pass_hz, 30.0, 500.0);
    s.laptop_eq.low_pass_hz = clamp(s.laptop_eq.low_pass_hz, 2000.0, 20000.0);
    s.laptop_eq.presence_freq_hz = clamp(s.laptop_eq.presence_freq_hz, 600.0, 6000.0);
    s.laptop_eq.presence_gain_db = clamp(s.laptop_eq.presence_gain_db, -8.0, 12.0);
    s.laptop_eq.presence_q = clamp(s.laptop_eq.presence_q, 0.4, 4.0);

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
