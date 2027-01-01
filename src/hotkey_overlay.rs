use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    COLORREF, ERROR_HOTKEY_ALREADY_REGISTERED, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWCP_ROUND, DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, GetDC,
    GetDeviceCaps, InvalidateRect, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DRAW_TEXT_FORMAT,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD,
    FW_NORMAL, FW_SEMIBOLD, HFONT, HGDIOBJ, LOGPIXELSY, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, SetCapture, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT,
    MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE,
    VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_NUMPAD0, VK_OEM_1, VK_OEM_2, VK_OEM_3,
    VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS,
    VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, GetWindowRect,
    IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SetCursor,
    SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, SystemParametersInfoW, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, SPI_GETWORKAREA, SWP_SHOWWINDOW, SW_HIDE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_DESTROY,
    WM_ERASEBKGND, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::audio_router::{apply_laptop_makeup_to_settings, AudioRouter};
use crate::core_audio::to_wide;
use crate::models::{AppSettings, AudioDeviceInfo, EngineTelemetry, SpeakerRole};
use crate::profile_picker::clean_available_speakers;
use crate::settings_store::SettingsStore;

pub const DEFAULT_OVERLAY_HOTKEY: &str = "Ctrl+Shift+.";
pub const HOTKEY_ID: i32 = 1;
pub const WM_UPDATE_HOTKEY: u32 = WM_APP + 3;
pub const WM_OPEN_VOLUME_OVERLAY: u32 = WM_APP + 4;
const HUD_REFRESH_TIMER_ID: usize = 101;

// Warm Obsidian & Champagne Gold Palette (matches app_ui.rs)
const fn colorref(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
}

const COL_BG_APP: COLORREF = colorref(13, 11, 10);
const COL_BG_CARD: COLORREF = colorref(24, 21, 19);
const COL_BG_SUBCARD: COLORREF = colorref(29, 25, 22);
const COL_BG_WELL: COLORREF = colorref(14, 12, 11);
const COL_BG_CTRL: COLORREF = colorref(38, 33, 28);
const COL_BG_HOVER: COLORREF = colorref(54, 46, 39);
const COL_BORDER: COLORREF = colorref(54, 45, 38);
const COL_TEXT_MAIN: COLORREF = colorref(243, 236, 228);
const COL_TEXT_MUTED: COLORREF = colorref(169, 158, 146);
const COL_TEXT_DIM: COLORREF = colorref(124, 114, 104);
const COL_GOLD: COLORREF = colorref(234, 200, 158);
const COL_AMBER: COLORREF = colorref(240, 176, 96);
const COL_ON_GOLD: COLORREF = colorref(27, 20, 14);
const COL_GREEN: COLORREF = colorref(82, 214, 148);
const COL_RED: COLORREF = colorref(242, 118, 108);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: u32,
    pub vk: u32,
    pub canonical: String,
    pub is_fn_key: bool,
    pub has_primary_modifier: bool,
}

#[derive(Clone, Debug, Default)]
pub struct HotkeyRegistrationStatus {
    pub enabled: bool,
    pub paused: bool,
    pub registered: bool,
    pub active_hotkey: String,
    pub error: String,
}

pub fn parse_hotkey_spec(raw: &str) -> Result<ParsedHotkey, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a shortcut such as Ctrl+Shift+.".to_string());
    }

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut win_mod = false;
    let mut key_token: Option<&str> = None;

    for part in trimmed.split('+') {
        let tok = part.trim();
        if tok.is_empty() {
            // Handle trailing '+' when someone writes "Ctrl++"
            if key_token.is_none() && (ctrl || alt || shift || win_mod) {
                key_token = Some("=");
                continue;
            }
            return Err("Invalid shortcut format.".to_string());
        }
        match tok.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "win" | "super" | "meta" | "cmd" => win_mod = true,
            _ => {
                if key_token.is_some() {
                    return Err("Use modifiers plus one main key (e.g. Ctrl+Shift+.).".to_string());
                }
                key_token = Some(tok);
            }
        }
    }

    let key_raw = key_token.ok_or_else(|| "Pick a non-modifier key (e.g. ., V, Space, F9).".to_string())?;
    let (vk, key_label, is_fn_key) = parse_virtual_key_token(key_raw)?;
    let has_primary_modifier = ctrl || alt || win_mod;

    if !is_fn_key && !has_primary_modifier {
        return Err("Include Ctrl or Alt with letter/symbol keys (e.g. Ctrl+Shift+.).".to_string());
    }

    let mut modifiers = MOD_NOREPEAT.0;
    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if ctrl {
        modifiers |= MOD_CONTROL.0;
        parts.push("Ctrl");
    }
    if alt {
        modifiers |= MOD_ALT.0;
        parts.push("Alt");
    }
    if shift {
        modifiers |= MOD_SHIFT.0;
        parts.push("Shift");
    }
    if win_mod {
        modifiers |= MOD_WIN.0;
        parts.push("Win");
    }
    parts.push(&key_label);

    Ok(ParsedHotkey {
        modifiers,
        vk,
        canonical: parts.join("+"),
        is_fn_key,
        has_primary_modifier,
    })
}

fn parse_virtual_key_token(tok: &str) -> Result<(u32, String, bool), String> {
    let lower = tok.trim().to_ascii_lowercase();
    if lower.len() == 1 {
        let ch = lower.chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            let up = ch.to_ascii_uppercase();
            return Ok((up as u32, up.to_string(), false));
        }
        if ch.is_ascii_digit() {
            return Ok((ch as u32, ch.to_string(), false));
        }
    }

    match lower.as_str() {
        "." | "period" | "dot" | ">" => Ok((VK_OEM_PERIOD.0 as u32, ".".to_string(), false)),
        "," | "comma" | "<" => Ok((VK_OEM_COMMA.0 as u32, ",".to_string(), false)),
        "/" | "slash" | "?" => Ok((VK_OEM_2.0 as u32, "/".to_string(), false)),
        ";" | "semicolon" | ":" => Ok((VK_OEM_1.0 as u32, ";".to_string(), false)),
        "'" | "quote" | "\"" => Ok((VK_OEM_7.0 as u32, "'".to_string(), false)),
        "[" | "lbracket" | "openbracket" => Ok((VK_OEM_4.0 as u32, "[".to_string(), false)),
        "]" | "rbracket" | "closebracket" => Ok((VK_OEM_6.0 as u32, "]".to_string(), false)),
        "-" | "minus" | "_" => Ok((VK_OEM_MINUS.0 as u32, "-".to_string(), false)),
        "=" | "equals" | "plus" => Ok((VK_OEM_PLUS.0 as u32, "=".to_string(), false)),
        "`" | "backtick" | "grave" | "tilde" => Ok((VK_OEM_3.0 as u32, "`".to_string(), false)),
        "\\" | "backslash" | "pipe" | "|" => Ok((VK_OEM_5.0 as u32, "\\".to_string(), false)),
        "space" => Ok((VK_SPACE.0 as u32, "Space".to_string(), false)),
        "tab" => Ok((VK_TAB.0 as u32, "Tab".to_string(), false)),
        "enter" | "return" => Ok((VK_RETURN.0 as u32, "Enter".to_string(), false)),
        "back" | "backspace" => Ok((VK_BACK.0 as u32, "Backspace".to_string(), false)),
        "insert" | "ins" => Ok((VK_INSERT.0 as u32, "Insert".to_string(), false)),
        "delete" | "del" => Ok((VK_DELETE.0 as u32, "Delete".to_string(), false)),
        "home" => Ok((VK_HOME.0 as u32, "Home".to_string(), false)),
        "end" => Ok((VK_END.0 as u32, "End".to_string(), false)),
        "pageup" | "pgup" => Ok((VK_PRIOR.0 as u32, "PageUp".to_string(), false)),
        "pagedown" | "pgdn" => Ok((VK_NEXT.0 as u32, "PageDown".to_string(), false)),
        "up" | "arrowup" => Ok((VK_UP.0 as u32, "Up".to_string(), false)),
        "down" | "arrowdown" => Ok((VK_DOWN.0 as u32, "Down".to_string(), false)),
        "left" | "arrowleft" => Ok((VK_LEFT.0 as u32, "Left".to_string(), false)),
        "right" | "arrowright" => Ok((VK_RIGHT.0 as u32, "Right".to_string(), false)),
        _ => {
            if let Some(num_s) = lower.strip_prefix("num") {
                if let Ok(d) = num_s.parse::<u32>() {
                    if d <= 9 {
                        return Ok((VK_NUMPAD0.0 as u32 + d, format!("Num{d}"), false));
                    }
                }
            }
            if let Some(fn_s) = lower.strip_prefix('f') {
                if let Ok(n) = fn_s.parse::<u32>() {
                    if (1..=24).contains(&n) {
                        return Ok((VK_F1.0 as u32 + (n - 1), format!("F{n}"), true));
                    }
                }
            }
            Err(format!("Unsupported key \"{tok}\". Try ., V, Space, Up/Down, or F1-F12."))
        }
    }
}

pub fn canonicalize_hotkey_or_default(raw: &str) -> String {
    parse_hotkey_spec(raw)
        .map(|p| p.canonical)
        .unwrap_or_else(|_| DEFAULT_OVERLAY_HOTKEY.to_string())
}

pub fn format_egui_key_as_hotkey(
    key: egui::Key,
    mods: egui::Modifiers,
) -> Result<String, String> {
    use egui::Key;
    let key_tok: &str = match key {
        Key::Period => ".",
        Key::Comma => ",",
        Key::Slash | Key::Questionmark => "/",
        Key::Semicolon | Key::Colon => ";",
        Key::Quote => "'",
        Key::OpenBracket => "[",
        Key::CloseBracket => "]",
        Key::Minus => "-",
        Key::Equals | Key::Plus => "=",
        Key::Backtick => "`",
        Key::Backslash | Key::Pipe => "\\",
        Key::Space => "Space",
        Key::Tab => "Tab",
        Key::Enter => "Enter",
        Key::Backspace => "Backspace",
        Key::Insert => "Insert",
        Key::Delete => "Delete",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::F13 => "F13",
        Key::F14 => "F14",
        Key::F15 => "F15",
        Key::F16 => "F16",
        Key::F17 => "F17",
        Key::F18 => "F18",
        Key::F19 => "F19",
        Key::F20 => "F20",
        Key::F21 => "F21",
        Key::F22 => "F22",
        Key::F23 => "F23",
        Key::F24 => "F24",
        _ => return Err("Unsupported key — press Ctrl/Alt + a letter, number, symbol (like .), or F1-F12.".to_string()),
    };

    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if mods.ctrl {
        parts.push("Ctrl");
    }
    if mods.alt {
        parts.push("Alt");
    }
    if mods.shift {
        parts.push("Shift");
    }
    parts.push(key_tok);
    let raw = parts.join("+");
    parse_hotkey_spec(&raw).map(|p| p.canonical)
}

fn slider_ratio_from_x(x: i32, track: RECT) -> f64 {
    let w = (track.right - track.left).max(1) as f64;
    ((x - track.left) as f64 / w).clamp(0.0, 1.0)
}

fn pct_from_x(x: i32, track: RECT) -> i32 {
    (slider_ratio_from_x(x, track) * 100.0).round().clamp(0.0, 100.0) as i32
}

fn db_from_x(x: i32, track: RECT) -> f64 {
    let db = -24.0 + slider_ratio_from_x(x, track) * 42.0;
    ((db * 2.0).round() * 0.5).clamp(-24.0, 18.0)
}

struct OverlayController {
    store: Arc<SettingsStore>,
    router: Arc<AudioRouter>,
    on_open_main: fn(),
    tray_hwnd: AtomicUsize,
    hud_hwnd: AtomicUsize,
    paused_for_record: AtomicBool,
    external_device_rev: AtomicU64,
    status: Mutex<HotkeyRegistrationStatus>,
}

static OVERLAY_CTRL: OnceLock<OverlayController> = OnceLock::new();

pub fn init_overlay_controller(
    store: Arc<SettingsStore>,
    router: Arc<AudioRouter>,
    on_open_main: fn(),
) {
    let s = store.get();
    let canonical = canonicalize_hotkey_or_default(&s.volume_overlay_hotkey);
    let _ = OVERLAY_CTRL.set(OverlayController {
        store,
        router,
        on_open_main,
        tray_hwnd: AtomicUsize::new(0),
        hud_hwnd: AtomicUsize::new(0),
        paused_for_record: AtomicBool::new(false),
        external_device_rev: AtomicU64::new(0),
        status: Mutex::new(HotkeyRegistrationStatus {
            enabled: s.volume_overlay_enabled,
            paused: false,
            registered: false,
            active_hotkey: canonical,
            error: String::new(),
        }),
    });
}

pub fn external_device_revision() -> u64 {
    OVERLAY_CTRL
        .get()
        .map(|c| c.external_device_rev.load(Ordering::Relaxed))
        .unwrap_or(0)
}

pub fn hotkey_status() -> HotkeyRegistrationStatus {
    OVERLAY_CTRL
        .get()
        .map(|c| c.status.lock().unwrap().clone())
        .unwrap_or_else(|| HotkeyRegistrationStatus {
            enabled: true,
            paused: false,
            registered: false,
            active_hotkey: DEFAULT_OVERLAY_HOTKEY.to_string(),
            error: String::new(),
        })
}

pub fn notify_settings_changed() {
    if let Some(ctrl) = OVERLAY_CTRL.get() {
        let th = ctrl.tray_hwnd.load(Ordering::Relaxed);
        if th != 0 {
            unsafe {
                let _ = PostMessageW(HWND(th as *mut _), WM_UPDATE_HOTKEY, WPARAM(0), LPARAM(0));
            }
        }
        let hh = ctrl.hud_hwnd.load(Ordering::Relaxed);
        if hh != 0 {
            unsafe {
                if IsWindowVisible(HWND(hh as *mut _)).as_bool() {
                    let _ = InvalidateRect(HWND(hh as *mut _), None, false);
                }
            }
        }
    }
}

pub fn set_recording_pause(paused: bool) {
    if let Some(ctrl) = OVERLAY_CTRL.get() {
        ctrl.paused_for_record.store(paused, Ordering::Relaxed);
        let th = ctrl.tray_hwnd.load(Ordering::Relaxed);
        if th != 0 {
            unsafe {
                let _ = PostMessageW(HWND(th as *mut _), WM_UPDATE_HOTKEY, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn open_overlay_now() {
    if let Some(ctrl) = OVERLAY_CTRL.get() {
        let th = ctrl.tray_hwnd.load(Ordering::Relaxed);
        if th != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(th as *mut _),
                    WM_OPEN_VOLUME_OVERLAY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

pub unsafe fn on_tray_created(tray_hwnd: HWND) {
    let Some(ctrl) = OVERLAY_CTRL.get() else {
        return;
    };
    ctrl.tray_hwnd.store(tray_hwnd.0 as usize, Ordering::Relaxed);
    apply_hotkey_registration(ctrl, tray_hwnd);
}

pub unsafe fn on_tray_update_hotkey(tray_hwnd: HWND) {
    if let Some(ctrl) = OVERLAY_CTRL.get() {
        apply_hotkey_registration(ctrl, tray_hwnd);
    }
}

pub unsafe fn on_tray_hotkey(hotkey_id: i32) {
    if hotkey_id != HOTKEY_ID {
        return;
    }
    let Some(ctrl) = OVERLAY_CTRL.get() else {
        return;
    };
    let hh = ctrl.hud_hwnd.load(Ordering::Relaxed);
    let hwnd = if hh == 0 {
        ensure_hud_window_created(ctrl)
    } else {
        HWND(hh as *mut _)
    };
    if hwnd.0.is_null() {
        return;
    }
    if IsWindowVisible(hwnd).as_bool() {
        hide_hud_window(hwnd);
    } else {
        show_hud_window(ctrl, hwnd);
    }
}

pub unsafe fn on_tray_open_overlay() {
    let Some(ctrl) = OVERLAY_CTRL.get() else {
        return;
    };
    let hh = ctrl.hud_hwnd.load(Ordering::Relaxed);
    let hwnd = if hh == 0 {
        ensure_hud_window_created(ctrl)
    } else {
        HWND(hh as *mut _)
    };
    if !hwnd.0.is_null() {
        show_hud_window(ctrl, hwnd);
    }
}

pub unsafe fn on_tray_destroy(tray_hwnd: HWND) {
    let _ = UnregisterHotKey(tray_hwnd, HOTKEY_ID);
    if let Some(ctrl) = OVERLAY_CTRL.get() {
        let hh = ctrl.hud_hwnd.swap(0, Ordering::Relaxed);
        if hh != 0 {
            let hwnd = HWND(hh as *mut _);
            let _ = KillTimer(hwnd, HUD_REFRESH_TIMER_ID);
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe fn apply_hotkey_registration(ctrl: &OverlayController, tray_hwnd: HWND) {
    let _ = UnregisterHotKey(tray_hwnd, HOTKEY_ID);
    let s = ctrl.store.get();
    let paused = ctrl.paused_for_record.load(Ordering::Relaxed);
    let parsed_res = parse_hotkey_spec(&s.volume_overlay_hotkey);
    let canonical = parsed_res
        .as_ref()
        .map(|p| p.canonical.clone())
        .unwrap_or_else(|_| DEFAULT_OVERLAY_HOTKEY.to_string());

    if !s.volume_overlay_enabled || paused {
        let mut st = ctrl.status.lock().unwrap();
        st.enabled = s.volume_overlay_enabled;
        st.paused = paused;
        st.registered = false;
        st.active_hotkey = canonical;
        st.error.clear();
        return;
    }

    let parsed = match parsed_res {
        Ok(p) => p,
        Err(err) => {
            let mut st = ctrl.status.lock().unwrap();
            st.enabled = true;
            st.paused = false;
            st.registered = false;
            st.active_hotkey = s.volume_overlay_hotkey.clone();
            st.error = err;
            return;
        }
    };

    let reg = RegisterHotKey(
        tray_hwnd,
        HOTKEY_ID,
        HOT_KEY_MODIFIERS(parsed.modifiers),
        parsed.vk,
    );
    let mut st = ctrl.status.lock().unwrap();
    st.enabled = true;
    st.paused = false;
    st.active_hotkey = parsed.canonical.clone();
    match reg {
        Ok(()) => {
            st.registered = true;
            st.error.clear();
        }
        Err(e) => {
            st.registered = false;
            if e.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() {
                st.error = format!(
                    "Shortcut \"{}\" is already used by another app — choose a custom key",
                    parsed.canonical
                );
            } else {
                st.error = format!("Could not register \"{}\": {e}", parsed.canonical);
            }
        }
    }
}

#[derive(Clone, Debug)]
struct HudDeviceRow {
    id: String,
    name: String,
    subtitle: String,
    is_bluetooth: bool,
    is_mobile: bool,
    win_pct: i32,
    win_muted: bool,
    stage_db: f64,
    role: SpeakerRole,
    live_level: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Master,
    Device(usize),
}

#[derive(Clone, Copy)]
enum HudHitAction {
    Close,
    ModeToggle,
    MasterMute,
    MasterSlider,
    DeviceMute(usize),
    DeviceSlider(usize),
    Refresh,
    OpenApp,
}

struct HudHitRect {
    rect: RECT,
    action: HudHitAction,
}

struct HudState {
    mode_stage_db: bool,
    shown_at: Instant,
    master_volume: f64,
    master_mute: bool,
    hotkey_label: String,
    status_line: String,
    devices: Vec<HudDeviceRow>,
    hits: Vec<HudHitRect>,
    dragging: Option<DragTarget>,
    hover_idx: Option<usize>,
    scale: f32,
    width_px: i32,
    height_px: i32,
    work_h_dp: i32,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            mode_stage_db: false,
            shown_at: Instant::now(),
            master_volume: 1.0,
            master_mute: false,
            hotkey_label: DEFAULT_OVERLAY_HOTKEY.to_string(),
            status_line: String::new(),
            devices: Vec::new(),
            hits: Vec::new(),
            dragging: None,
            hover_idx: None,
            scale: 1.0,
            width_px: 388,
            height_px: 260,
            work_h_dp: 900,
        }
    }
}

thread_local! {
    static HUD_STATE: RefCell<HudState> = RefCell::new(HudState::default());
}

unsafe fn ensure_hud_window_created(ctrl: &OverlayController) -> HWND {
    let existing = ctrl.hud_hwnd.load(Ordering::Relaxed);
    if existing != 0 {
        return HWND(existing as *mut _);
    }

    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let cls_name = to_wide("CenterStageAudioVolumeHudWnd");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(hud_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: PCWSTR(cls_name.as_ptr()),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        ..Default::default()
    };
    RegisterClassW(&wc);

    let title = to_wide("CenterStage Quick Volume");
    let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        PCWSTR(cls_name.as_ptr()),
        PCWSTR(title.as_ptr()),
        WS_POPUP,
        0,
        0,
        388,
        260,
        None,
        None,
        hinst,
        None,
    ) else {
        return HWND(ptr::null_mut());
    };
    let corner_pref = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &corner_pref as *const _ as *const _,
        std::mem::size_of_val(&corner_pref) as u32,
    );
    ctrl.hud_hwnd.store(hwnd.0 as usize, Ordering::Relaxed);
    hwnd
}

unsafe fn dpi_scale_for_window(hwnd: HWND) -> f32 {
    let hdc = GetDC(hwnd);
    if hdc.is_invalid() {
        return 1.0;
    }
    let dpi = GetDeviceCaps(hdc, LOGPIXELSY);
    let _ = ReleaseDC(hwnd, hdc);
    if dpi > 0 {
        (dpi as f32 / 96.0).clamp(1.0, 2.5)
    } else {
        1.0
    }
}

fn lookup_stage_gain(map: &BTreeMap<String, f64>, dev_id: &str) -> Option<f64> {
    if dev_id.is_empty() {
        return None;
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(dev_id))
        .map(|(_, &v)| v.clamp(-24.0, 18.0))
}

fn build_hud_snapshot(
    s: &AppSettings,
    devs: &[AudioDeviceInfo],
    tel: &EngineTelemetry,
    master_mute: bool,
) -> (Vec<HudDeviceRow>, String, String) {
    let clean_devs = clean_available_speakers(devs);
    let split_fr = s
        .configured_speakers
        .iter()
        .any(|p| p.role == SpeakerRole::FrontLeft)
        && s.configured_speakers
            .iter()
            .any(|p| p.role == SpeakerRole::FrontRight);

    // Show only speakers participating in the user's active/selected setup so unselected default
    // or idle outputs do not clutter Quick Volume (falling back to all connected only if none match).
    let selected_devs: Vec<AudioDeviceInfo> = if !tel.active_speakers.is_empty() {
        clean_devs
            .iter()
            .filter(|dev| {
                tel.active_speakers
                    .iter()
                    .any(|a| a.device_id.eq_ignore_ascii_case(&dev.id))
            })
            .cloned()
            .collect()
    } else if s.device_configured && !s.configured_speakers.is_empty() {
        clean_devs
            .iter()
            .filter(|dev| {
                s.configured_speakers
                    .iter()
                    .any(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
                    || (s.enable_laptop_speaker && dev.is_laptop_hint && !dev.is_bluetooth)
            })
            .cloned()
            .collect()
    } else if s.device_configured && !s.enable_laptop_speaker {
        clean_devs
            .iter()
            .filter(|dev| !(dev.is_laptop_hint && !dev.is_bluetooth))
            .cloned()
            .collect()
    } else {
        clean_devs.clone()
    };
    let visible_devs = if selected_devs.is_empty() {
        clean_devs
    } else {
        selected_devs
    };

    let mut rows = Vec::with_capacity(visible_devs.len());
    for dev in visible_devs {
        let active_matches: Vec<_> = tel
            .active_speakers
            .iter()
            .filter(|a| a.device_id.eq_ignore_ascii_case(&dev.id))
            .collect();
        let role = active_matches
            .first()
            .map(|a| a.role)
            .or_else(|| {
                s.configured_speakers
                    .iter()
                    .find(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
                    .map(|p| p.role)
            })
            .unwrap_or(SpeakerRole::FrontLR);
        let role_label = if active_matches.is_empty()
            && !s
                .configured_speakers
                .iter()
                .any(|p| p.device_id.eq_ignore_ascii_case(&dev.id))
        {
            "Connected".to_string()
        } else {
            role.short_label().to_string()
        };
        let kind = if dev.is_mobile {
            "Mobile Wi-Fi"
        } else if dev.is_bluetooth {
            "Bluetooth"
        } else if dev.is_laptop_hint {
            "Built-in"
        } else {
            "Wired"
        };
        let def_tag = if dev.is_default { " · Default" } else { "" };
        let subtitle = format!("{kind} · {role_label}{def_tag}");

        let stage_db = lookup_stage_gain(&s.device_gains_db, &dev.id).unwrap_or_else(|| match role
        {
            SpeakerRole::Center => s.center_gain_db,
            SpeakerRole::FrontRight if split_fr => s.front_right_gain_db,
            SpeakerRole::RearLeft | SpeakerRole::SideLeft => s.rear_gain_db,
            SpeakerRole::RearRight | SpeakerRole::SideRight => s.rear_right_gain_db,
            SpeakerRole::Subwoofer => s.woofer_gain_db,
            _ => s.external_gain_db,
        });
        let live_level = active_matches.iter().map(|a| a.level).fold(0.0_f64, f64::max);

        rows.push(HudDeviceRow {
            id: dev.id.clone(),
            name: dev.name.clone(),
            subtitle,
            is_bluetooth: dev.is_bluetooth,
            is_mobile: dev.is_mobile,
            win_pct: dev.win_volume_pct.clamp(0, 100),
            win_muted: dev.win_muted,
            stage_db,
            role,
            live_level,
        });
    }

    let hotkey_label = canonicalize_hotkey_or_default(&s.volume_overlay_hotkey);
    let status_line = if master_mute {
        "Master Output Muted".to_string()
    } else if !tel.active_speakers.is_empty() && tel.estimated_latency_ms > 0.0 {
        format!(
            "Synced · {:.1} ms · {} active",
            tel.estimated_latency_ms,
            tel.active_speakers.len()
        )
    } else {
        format!("Live · {} speaker(s)", rows.len())
    };
    (rows, hotkey_label, status_line)
}

/// Computes `(visible_rows, row_h_dp, window_h_dp)` dynamically so 6+ devices (including Mobile)
/// always appear in Quick Volume without clipping off-screen.
fn compute_hud_layout_dp(total_rows: usize, work_h_dp: i32) -> (usize, i32, i32) {
    let row_h_dp: i32 = if total_rows >= 6 {
        54
    } else if total_rows >= 4 {
        62
    } else {
        68
    };
    let chrome_dp = 46 + 64 + 12 + 42 + 12;
    let avail_list_dp = (work_h_dp - 28 - chrome_dp).max(5 * (row_h_dp + 8));
    let max_fit = (avail_list_dp / (row_h_dp + 8)).clamp(5, 10) as usize;
    let visible_rows = total_rows.max(1).min(max_fit);
    let h_dp = chrome_dp + (visible_rows as i32) * (row_h_dp + 8);
    (visible_rows, row_h_dp, h_dp)
}

unsafe fn current_work_area_and_dp_height(scale: f32) -> (RECT, i32) {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1280,
        bottom: 720,
    };
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut work as *mut RECT as *mut _),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let work_h_dp = (((work.bottom - work.top).max(480) as f32) / scale.max(1.0)).round() as i32;
    (work, work_h_dp)
}

unsafe fn refresh_hud_state(ctrl: &OverlayController, hwnd: HWND, full_device_scan: bool) {
    if full_device_scan {
        ctrl.router.refresh_devices_async();
    }
    let devs = ctrl.router.cached_devices();
    let s = ctrl.store.get();
    let tel = ctrl.router.get_telemetry();
    let master_mute = ctrl.router.master_mute();
    let scale = dpi_scale_for_window(hwnd);
    let (work, work_h_dp) = current_work_area_and_dp_height(scale);

    let (rows, hotkey_label, status_line) = build_hud_snapshot(&s, &devs, &tel, master_mute);
    let (_, _, h_dp) = compute_hud_layout_dp(rows.len(), work_h_dp);
    let w_px = (392.0 * scale).round() as i32;
    let h_px = (h_dp as f32 * scale).round() as i32;

    let size_changed = HUD_STATE.with(|st_cell| {
        let mut st = st_cell.borrow_mut();
        let prev_h = st.height_px;
        st.master_volume = s.master_volume.clamp(0.0, 1.0);
        st.master_mute = master_mute;
        st.hotkey_label = hotkey_label;
        st.status_line = status_line;
        if st.dragging.is_none() || full_device_scan {
            st.devices = rows;
        } else {
            for r in &mut st.devices {
                if let Some(live) = tel
                    .active_speakers
                    .iter()
                    .find(|a| a.device_id.eq_ignore_ascii_case(&r.id))
                {
                    r.live_level = live.level;
                }
            }
        }
        st.scale = scale;
        st.width_px = w_px;
        st.height_px = h_px;
        st.work_h_dp = work_h_dp;
        prev_h != h_px
    });

    if size_changed && IsWindowVisible(hwnd).as_bool() {
        let margin = (14.0 * scale).round() as i32;
        let x = (work.right - w_px - margin).max(work.left + margin);
        let y = (work.bottom - h_px - margin).max(work.top + margin);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            w_px,
            h_px,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        );
    }
}

unsafe fn show_hud_window(ctrl: &OverlayController, hwnd: HWND) {
    refresh_hud_state(ctrl, hwnd, true);

    let (w, h) = HUD_STATE.with(|c| {
        let mut st = c.borrow_mut();
        st.shown_at = Instant::now();
        st.dragging = None;
        st.hover_idx = None;
        (st.width_px, st.height_px)
    });

    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1280,
        bottom: 720,
    };
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut work as *mut RECT as *mut _),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );

    let margin = (14.0 * HUD_STATE.with(|c| c.borrow().scale)).round() as i32;
    let x = (work.right - w - margin).max(work.left + margin);
    let y = (work.bottom - h - margin).max(work.top + margin);

    let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetTimer(hwnd, HUD_REFRESH_TIMER_ID, 220, None);
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn hide_hud_window(hwnd: HWND) {
    let _ = KillTimer(hwnd, HUD_REFRESH_TIMER_ID);
    let _ = ReleaseCapture();
    HUD_STATE.with(|c| {
        let mut st = c.borrow_mut();
        st.dragging = None;
        st.hover_idx = None;
    });
    let _ = ShowWindow(hwnd, SW_HIDE);
}

fn px(v_dp: i32, scale: f32) -> i32 {
    (v_dp as f32 * scale).round() as i32
}

unsafe fn mk_font(height_px: i32, bold: bool, semibold: bool) -> HFONT {
    let face = to_wide("Segoe UI");
    let weight = if bold {
        FW_BOLD.0 as i32
    } else if semibold {
        FW_SEMIBOLD.0 as i32
    } else {
        FW_NORMAL.0 as i32
    };
    CreateFontW(
        -height_px.max(10),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
        PCWSTR(face.as_ptr()),
    )
}

unsafe fn draw_round_box(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    r: RECT,
    radius: i32,
    fill: COLORREF,
    border: COLORREF,
) {
    let br = CreateSolidBrush(fill);
    let pen = CreatePen(PS_SOLID, 1, border);
    let old_b = SelectObject(hdc, HGDIOBJ(br.0));
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
    let _ = SelectObject(hdc, old_b);
    let _ = SelectObject(hdc, old_p);
    let _ = DeleteObject(HGDIOBJ(br.0));
    let _ = DeleteObject(HGDIOBJ(pen.0));
}

unsafe fn draw_circle(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    rad: i32,
    fill: COLORREF,
    border: COLORREF,
) {
    let br = CreateSolidBrush(fill);
    let pen = CreatePen(PS_SOLID, 1, border);
    let old_b = SelectObject(hdc, HGDIOBJ(br.0));
    let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
    let _ = Ellipse(hdc, cx - rad, cy - rad, cx + rad, cy + rad);
    let _ = SelectObject(hdc, old_b);
    let _ = SelectObject(hdc, old_p);
    let _ = DeleteObject(HGDIOBJ(br.0));
    let _ = DeleteObject(HGDIOBJ(pen.0));
}

unsafe fn draw_text_line(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    text: &str,
    mut rc: RECT,
    color: COLORREF,
    font: HFONT,
    flags: DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    let old_f = SelectObject(hdc, HGDIOBJ(font.0));
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, color);
    let _ = DrawTextW(
        hdc,
        &mut wide,
        &mut rc,
        flags | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
    );
    let _ = SelectObject(hdc, old_f);
}

unsafe fn paint_slider(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    track: RECT,
    ratio: f64,
    accent: COLORREF,
    muted: bool,
    scale: f32,
) {
    let cy = (track.top + track.bottom) / 2;
    let th = px(5, scale).max(4);
    let tr = RECT {
        left: track.left,
        top: cy - th / 2,
        right: track.right,
        bottom: cy + (th - th / 2),
    };
    draw_round_box(hdc, tr, th, COL_BG_WELL, COL_BORDER);

    let r = ratio.clamp(0.0, 1.0);
    let fill_x = tr.left + ((tr.right - tr.left) as f64 * r).round() as i32;
    let active_col = if muted { COL_TEXT_DIM } else { accent };
    if fill_x > tr.left + 2 {
        let fr = RECT {
            left: tr.left,
            top: tr.top,
            right: fill_x.min(tr.right),
            bottom: tr.bottom,
        };
        draw_round_box(hdc, fr, th, active_col, active_col);
    }

    let knob_r = px(6, scale).max(5);
    let kx = fill_x.clamp(tr.left + knob_r, (tr.right - knob_r).max(tr.left + knob_r));
    draw_circle(hdc, kx, cy, knob_r, COL_TEXT_MAIN, active_col);
}

unsafe fn paint_hud(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc_win = BeginPaint(hwnd, &mut ps);
    let mut cr = RECT::default();
    let _ = GetClientRect(hwnd, &mut cr);
    let w = (cr.right - cr.left).max(1);
    let h = (cr.bottom - cr.top).max(1);

    let mem_dc = CreateCompatibleDC(hdc_win);
    let bmp = CreateCompatibleBitmap(hdc_win, w, h);
    let old_bmp = SelectObject(mem_dc, HGDIOBJ(bmp.0));

    let bg_br = CreateSolidBrush(COL_BG_APP);
    let full_rc = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    let _ = FillRect(mem_dc, &full_rc, bg_br);
    let _ = DeleteObject(HGDIOBJ(bg_br.0));
    draw_round_box(
        mem_dc,
        RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
        14,
        COL_BG_APP,
        COL_BORDER,
    );

    HUD_STATE.with(|st_cell| {
        let mut st = st_cell.borrow_mut();
        st.hits.clear();
        let sc = (w as f32 / 392.0).clamp(0.85, 2.5);
        st.scale = sc;
        st.width_px = w;
        st.height_px = h;
        let pad = px(14, sc);

        let f_title = mk_font(px(14, sc), true, false);
        let f_sub = mk_font(px(11, sc), false, false);
        let f_bold_sm = mk_font(px(11, sc), false, true);
        let f_val = mk_font(px(12, sc), true, false);
        let f_pill = mk_font(px(10, sc), false, true);

        // 1. Header bar
        let hdr_top = px(10, sc);
        let hdr_h = px(28, sc);

        // Mini gold equalizer brand emblem
        let logo_x = pad;
        let logo_y = hdr_top + px(6, sc);
        let bar_heights = [7, 13, 10, 15, 8];
        for (bi, bh) in bar_heights.iter().enumerate() {
            let bx = logo_x + (bi as i32) * px(4, sc);
            let b_h = px(*bh, sc);
            let by = logo_y + (px(16, sc) - b_h) / 2;
            let bar_r = RECT {
                left: bx,
                top: by,
                right: bx + px(2, sc).max(2),
                bottom: by + b_h,
            };
            draw_round_box(
                mem_dc,
                bar_r,
                2,
                if bi % 2 == 1 { COL_AMBER } else { COL_GOLD },
                if bi % 2 == 1 { COL_AMBER } else { COL_GOLD },
            );
        }

        let title_rc = RECT {
            left: pad + px(24, sc),
            top: hdr_top,
            right: w - px(154, sc),
            bottom: hdr_top + hdr_h,
        };
        draw_text_line(
            mem_dc,
            "Quick Volume",
            title_rc,
            COL_TEXT_MAIN,
            f_title,
            DT_LEFT,
        );

        // Close X button
        let close_sz = px(22, sc);
        let close_rc = RECT {
            left: w - pad - close_sz,
            top: hdr_top + px(3, sc),
            right: w - pad,
            bottom: hdr_top + px(3, sc) + close_sz,
        };
        let close_hov = st.hover_idx == Some(st.hits.len());
        draw_round_box(
            mem_dc,
            close_rc,
            px(6, sc),
            if close_hov { COL_BG_HOVER } else { COL_BG_CTRL },
            COL_BORDER,
        );
        draw_text_line(mem_dc, "X", close_rc, COL_TEXT_MUTED, f_pill, DT_CENTER);
        st.hits.push(HudHitRect {
            rect: close_rc,
            action: HudHitAction::Close,
        });

        // Mode switcher pill: [Win %] vs [Stage dB]
        let mode_w = px(82, sc);
        let mode_rc = RECT {
            left: close_rc.left - px(8, sc) - mode_w,
            top: close_rc.top,
            right: close_rc.left - px(8, sc),
            bottom: close_rc.bottom,
        };
        let mode_hov = st.hover_idx == Some(st.hits.len());
        draw_round_box(
            mem_dc,
            mode_rc,
            px(11, sc),
            if mode_hov { COL_BG_HOVER } else { COL_BG_CTRL },
            if st.mode_stage_db { COL_AMBER } else { COL_GOLD },
        );
        draw_text_line(
            mem_dc,
            if st.mode_stage_db { "Stage dB" } else { "Windows %" },
            mode_rc,
            if st.mode_stage_db { COL_AMBER } else { COL_GOLD },
            f_pill,
            DT_CENTER,
        );
        st.hits.push(HudHitRect {
            rect: mode_rc,
            action: HudHitAction::ModeToggle,
        });

        // 2. Master Volume Card
        let mut cur_y = hdr_top + hdr_h + px(6, sc);
        let master_h = px(62, sc);
        let master_rc = RECT {
            left: pad,
            top: cur_y,
            right: w - pad,
            bottom: cur_y + master_h,
        };
        draw_round_box(mem_dc, master_rc, px(11, sc), COL_BG_CARD, COL_BORDER);

        draw_circle(
            mem_dc,
            master_rc.left + px(15, sc),
            master_rc.top + px(20, sc),
            px(4, sc),
            if st.master_mute { COL_RED } else { COL_GREEN },
            if st.master_mute { COL_RED } else { COL_GREEN },
        );
        let master_lbl_rc = RECT {
            left: master_rc.left + px(25, sc),
            top: master_rc.top + px(8, sc),
            right: master_rc.right - px(124, sc),
            bottom: master_rc.top + px(30, sc),
        };
        draw_text_line(
            mem_dc,
            "Master Volume",
            master_lbl_rc,
            COL_TEXT_MAIN,
            f_bold_sm,
            DT_LEFT,
        );

        let mute_btn_w = px(64, sc);
        let mute_btn_rc = RECT {
            left: master_rc.right - px(10, sc) - mute_btn_w,
            top: master_rc.top + px(9, sc),
            right: master_rc.right - px(10, sc),
            bottom: master_rc.top + px(29, sc),
        };
        let mm_hov = st.hover_idx == Some(st.hits.len());
        draw_round_box(
            mem_dc,
            mute_btn_rc,
            px(10, sc),
            if st.master_mute {
                COL_RED
            } else if mm_hov {
                COL_BG_HOVER
            } else {
                COL_BG_CTRL
            },
            if st.master_mute { COL_RED } else { COL_BORDER },
        );
        draw_text_line(
            mem_dc,
            if st.master_mute { "Unmute" } else { "Mute All" },
            mute_btn_rc,
            if st.master_mute { COL_ON_GOLD } else { COL_TEXT_MAIN },
            f_pill,
            DT_CENTER,
        );
        st.hits.push(HudHitRect {
            rect: mute_btn_rc,
            action: HudHitAction::MasterMute,
        });

        let master_pct_txt = format!("{:.0}%", (st.master_volume * 100.0).round());
        let master_val_rc = RECT {
            left: mute_btn_rc.left - px(52, sc),
            top: master_rc.top + px(8, sc),
            right: mute_btn_rc.left - px(8, sc),
            bottom: master_rc.top + px(30, sc),
        };
        draw_text_line(
            mem_dc,
            &master_pct_txt,
            master_val_rc,
            if st.master_mute { COL_RED } else { COL_GOLD },
            f_val,
            DT_RIGHT,
        );

        let master_track = RECT {
            left: master_rc.left + px(12, sc),
            top: master_rc.top + px(34, sc),
            right: master_rc.right - px(12, sc),
            bottom: master_rc.top + px(54, sc),
        };
        paint_slider(
            mem_dc,
            master_track,
            st.master_volume,
            COL_GOLD,
            st.master_mute,
            sc,
        );
        st.hits.push(HudHitRect {
            rect: master_track,
            action: HudHitAction::MasterSlider,
        });

        cur_y += master_h + px(10, sc);

        // 3. Connected Device Rows
        let (max_fit_rows, row_h_dp, _) = compute_hud_layout_dp(st.devices.len(), st.work_h_dp);
        let max_show = st.devices.len().min(max_fit_rows);
        let row_h = px(row_h_dp, sc);
        let row_gap = px(8, sc);

        if max_show == 0 {
            let empty_rc = RECT {
                left: pad,
                top: cur_y,
                right: w - pad,
                bottom: cur_y + row_h,
            };
            draw_round_box(mem_dc, empty_rc, px(10, sc), COL_BG_SUBCARD, COL_BORDER);
            draw_text_line(
                mem_dc,
                "No connected output speakers found",
                empty_rc,
                COL_TEXT_MUTED,
                f_sub,
                DT_CENTER,
            );
        } else {
            for idx in 0..max_show {
                let d_name = st.devices[idx].name.clone();
                let d_sub = st.devices[idx].subtitle.clone();
                let d_bt = st.devices[idx].is_bluetooth;
                let d_mob = st.devices[idx].is_mobile;
                let d_win_pct = st.devices[idx].win_pct;
                let d_win_muted = st.devices[idx].win_muted;
                let d_stage_db = st.devices[idx].stage_db;
                let acc = if d_mob {
                    COL_GREEN
                } else if d_bt {
                    COL_AMBER
                } else {
                    COL_GOLD
                };

                let r_rc = RECT {
                    left: pad,
                    top: cur_y,
                    right: w - pad,
                    bottom: cur_y + row_h,
                };
                draw_round_box(mem_dc, r_rc, px(10, sc), COL_BG_SUBCARD, COL_BORDER);

                let dot_col = if d_win_muted || st.master_mute {
                    COL_RED
                } else {
                    acc
                };
                draw_circle(
                    mem_dc,
                    r_rc.left + px(14, sc),
                    r_rc.top + px(15, sc),
                    px(3, sc).max(3),
                    dot_col,
                    dot_col,
                );

                let d_mute_w = px(52, sc);
                let d_mute_rc = RECT {
                    left: r_rc.right - px(10, sc) - d_mute_w,
                    top: r_rc.top + px(6, sc),
                    right: r_rc.right - px(10, sc),
                    bottom: r_rc.top + px(25, sc),
                };
                let dm_hov = st.hover_idx == Some(st.hits.len());
                draw_round_box(
                    mem_dc,
                    d_mute_rc,
                    px(9, sc),
                    if d_win_muted {
                        COL_RED
                    } else if dm_hov {
                        COL_BG_HOVER
                    } else {
                        COL_BG_CTRL
                    },
                    if d_win_muted { COL_RED } else { COL_BORDER },
                );
                draw_text_line(
                    mem_dc,
                    if d_win_muted { "Muted" } else { "Mute" },
                    d_mute_rc,
                    if d_win_muted {
                        COL_ON_GOLD
                    } else {
                        COL_TEXT_MAIN
                    },
                    f_pill,
                    DT_CENTER,
                );
                st.hits.push(HudHitRect {
                    rect: d_mute_rc,
                    action: HudHitAction::DeviceMute(idx),
                });

                let val_txt = if st.mode_stage_db {
                    format!("{:+.1} dB", d_stage_db)
                } else {
                    format!("{d_win_pct}%")
                };
                let val_rc = RECT {
                    left: d_mute_rc.left - px(58, sc),
                    top: r_rc.top + px(7, sc),
                    right: d_mute_rc.left - px(8, sc),
                    bottom: r_rc.top + px(27, sc),
                };
                draw_text_line(
                    mem_dc,
                    &val_txt,
                    val_rc,
                    if d_win_muted { COL_RED } else { acc },
                    f_val,
                    DT_RIGHT,
                );

                let name_rc = RECT {
                    left: r_rc.left + px(23, sc),
                    top: r_rc.top + px(6, sc),
                    right: val_rc.left - px(4, sc),
                    bottom: r_rc.top + px(24, sc),
                };
                draw_text_line(mem_dc, &d_name, name_rc, COL_TEXT_MAIN, f_bold_sm, DT_LEFT);

                let sub_rc = RECT {
                    left: r_rc.left + px(23, sc),
                    top: r_rc.top + px(22, sc),
                    right: val_rc.left - px(4, sc),
                    bottom: r_rc.top + px(36, sc),
                };
                draw_text_line(mem_dc, &d_sub, sub_rc, COL_TEXT_DIM, f_sub, DT_LEFT);

                let ratio = if st.mode_stage_db {
                    ((d_stage_db + 24.0) / 42.0).clamp(0.0, 1.0)
                } else {
                    (d_win_pct as f64 / 100.0).clamp(0.0, 1.0)
                };
                let track = RECT {
                    left: r_rc.left + px(12, sc),
                    top: r_rc.top + row_h - px(21, sc),
                    right: r_rc.right - px(12, sc),
                    bottom: r_rc.top + row_h - px(4, sc),
                };
                paint_slider(mem_dc, track, ratio, acc, d_win_muted, sc);
                st.hits.push(HudHitRect {
                    rect: track,
                    action: HudHitAction::DeviceSlider(idx),
                });

                cur_y += row_h + row_gap;
            }
        }

        // 4. Footer strip
        let foot_top = h - px(38, sc);
        let open_w = px(82, sc);
        let open_rc = RECT {
            left: w - pad - open_w,
            top: foot_top,
            right: w - pad,
            bottom: foot_top + px(24, sc),
        };
        let open_hov = st.hover_idx == Some(st.hits.len());
        draw_round_box(
            mem_dc,
            open_rc,
            px(11, sc),
            if open_hov { COL_AMBER } else { COL_GOLD },
            COL_GOLD,
        );
        draw_text_line(
            mem_dc,
            "Open App",
            open_rc,
            COL_ON_GOLD,
            f_pill,
            DT_CENTER,
        );
        st.hits.push(HudHitRect {
            rect: open_rc,
            action: HudHitAction::OpenApp,
        });

        let ref_w = px(60, sc);
        let ref_rc = RECT {
            left: open_rc.left - px(6, sc) - ref_w,
            top: foot_top,
            right: open_rc.left - px(6, sc),
            bottom: foot_top + px(24, sc),
        };
        let ref_hov = st.hover_idx == Some(st.hits.len());
        draw_round_box(
            mem_dc,
            ref_rc,
            px(11, sc),
            if ref_hov { COL_BG_HOVER } else { COL_BG_CTRL },
            COL_BORDER,
        );
        draw_text_line(
            mem_dc,
            "Refresh",
            ref_rc,
            COL_TEXT_MUTED,
            f_pill,
            DT_CENTER,
        );
        st.hits.push(HudHitRect {
            rect: ref_rc,
            action: HudHitAction::Refresh,
        });

        let status_txt = format!("{} · {}", st.hotkey_label, st.status_line);
        let status_rc = RECT {
            left: pad,
            top: foot_top,
            right: ref_rc.left - px(6, sc),
            bottom: foot_top + px(24, sc),
        };
        draw_text_line(mem_dc, &status_txt, status_rc, COL_TEXT_MUTED, f_sub, DT_LEFT);

        let _ = DeleteObject(HGDIOBJ(f_title.0));
        let _ = DeleteObject(HGDIOBJ(f_sub.0));
        let _ = DeleteObject(HGDIOBJ(f_bold_sm.0));
        let _ = DeleteObject(HGDIOBJ(f_val.0));
        let _ = DeleteObject(HGDIOBJ(f_pill.0));
    });

    let _ = BitBlt(hdc_win, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
    let _ = SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(HGDIOBJ(bmp.0));
    let _ = DeleteDC(mem_dc);
    let _ = EndPaint(hwnd, &ps);
}

fn pt_in_rect(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

fn hit_test(x: i32, y: i32) -> Option<(usize, HudHitAction, RECT)> {
    HUD_STATE.with(|st_cell| {
        let st = st_cell.borrow();
        for (i, h) in st.hits.iter().enumerate() {
            if pt_in_rect(h.rect, x, y) {
                return Some((i, h.action, h.rect));
            }
        }
        None
    })
}

fn apply_master_slider_value(ctrl: &OverlayController, ratio: f64, persist: bool) {
    let v = ratio.clamp(0.0, 1.0);
    let mut s = ctrl.store.get();
    s.master_volume = (v * 100.0).round() / 100.0;
    ctrl.router.update_settings(s.clone());
    ctrl.store.save(s, persist);
    HUD_STATE.with(|c| {
        let mut st = c.borrow_mut();
        st.master_volume = v;
    });
}

fn apply_device_slider_value(
    ctrl: &OverlayController,
    idx: usize,
    x: i32,
    track: RECT,
    persist: bool,
) {
    let (dev_id, dev_role, mode_stage_db, prev_pct, was_muted) = HUD_STATE.with(|c| {
        let st = c.borrow();
        if let Some(d) = st.devices.get(idx) {
            (d.id.clone(), d.role, st.mode_stage_db, d.win_pct, d.win_muted)
        } else {
            (String::new(), SpeakerRole::FrontLR, false, 100, false)
        }
    });
    if dev_id.is_empty() {
        return;
    }

    if mode_stage_db {
        let next_db = db_from_x(x, track);
        let mut s = ctrl.store.get();
        let split_fr = s
            .configured_speakers
            .iter()
            .any(|p| p.role == SpeakerRole::FrontLeft)
            && s.configured_speakers
                .iter()
                .any(|p| p.role == SpeakerRole::FrontRight);
        apply_laptop_makeup_to_settings(&mut s, &dev_id, dev_role, next_db, split_fr);
        ctrl.router.update_settings(s.clone());
        ctrl.store.save(s, persist);
        HUD_STATE.with(|c| {
            let mut st = c.borrow_mut();
            if let Some(d) = st.devices.get_mut(idx) {
                d.stage_db = next_db;
            }
        });
    } else {
        let next_pct = pct_from_x(x, track);
        if next_pct != prev_pct {
            let unmute = was_muted && next_pct > 0;
            ctrl.router
                .set_render_endpoint_volume_pct_async(dev_id, next_pct, unmute);
            let next_muted = if unmute { false } else { was_muted };
            ctrl.external_device_rev.fetch_add(1, Ordering::Relaxed);
            HUD_STATE.with(|c| {
                let mut st = c.borrow_mut();
                if let Some(d) = st.devices.get_mut(idx) {
                    d.win_pct = next_pct;
                    d.win_muted = next_muted;
                }
            });
        }
    }
}

unsafe fn handle_hud_mouse_wheel(ctrl: &OverlayController, hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let delta = ((wparam.0 >> 16) as u16) as i16;
    if delta == 0 {
        return;
    }
    let notches = if delta > 0 { 1 } else { -1 };
    let sx = ((lparam.0 & 0xFFFF) as u16) as i16 as i32;
    let sy = (((lparam.0 >> 16) & 0xFFFF) as u16) as i16 as i32;
    let mut wr = RECT::default();
    let _ = GetWindowRect(hwnd, &mut wr);
    let x = sx - wr.left;
    let y = sy - wr.top;

    // Identify whether cursor sits over master slider/card or a device row
    let target = HUD_STATE.with(|c| {
        let st = c.borrow();
        let mut dev_hit: Option<usize> = None;
        for h in &st.hits {
            if let HudHitAction::DeviceSlider(idx) = h.action {
                let band_top = h.rect.top - px(42, st.scale);
                let band_bot = h.rect.bottom + px(6, st.scale);
                if y >= band_top && y <= band_bot && x >= 0 && x <= st.width_px {
                    dev_hit = Some(idx);
                    break;
                }
            }
        }
        dev_hit
    });

    if let Some(idx) = target {
        let (dev_id, dev_role, mode_stage_db, prev_pct, prev_db, was_muted) = HUD_STATE.with(|c| {
            let st = c.borrow();
            if let Some(d) = st.devices.get(idx) {
                (d.id.clone(), d.role, st.mode_stage_db, d.win_pct, d.stage_db, d.win_muted)
            } else {
                (String::new(), SpeakerRole::FrontLR, false, 100, 0.0, false)
            }
        });
        if dev_id.is_empty() {
            return;
        }
        if mode_stage_db {
            let next_db = (prev_db + (notches as f64) * 1.0).clamp(-24.0, 18.0);
            let mut s = ctrl.store.get();
            let split_fr = s
                .configured_speakers
                .iter()
                .any(|p| p.role == SpeakerRole::FrontLeft)
                && s.configured_speakers
                    .iter()
                    .any(|p| p.role == SpeakerRole::FrontRight);
            apply_laptop_makeup_to_settings(&mut s, &dev_id, dev_role, next_db, split_fr);
            ctrl.router.update_settings(s.clone());
            ctrl.store.save(s, true);
            HUD_STATE.with(|c| {
                let mut st = c.borrow_mut();
                if let Some(d) = st.devices.get_mut(idx) {
                    d.stage_db = next_db;
                }
            });
        } else {
            let next_pct = (prev_pct + notches * 5).clamp(0, 100);
            let unmute = was_muted && next_pct > 0;
            ctrl.router
                .set_render_endpoint_volume_pct_async(dev_id, next_pct, unmute);
            let next_muted = if unmute { false } else { was_muted };
            ctrl.external_device_rev.fetch_add(1, Ordering::Relaxed);
            HUD_STATE.with(|c| {
                let mut st = c.borrow_mut();
                if let Some(d) = st.devices.get_mut(idx) {
                    d.win_pct = next_pct;
                    d.win_muted = next_muted;
                }
            });
        }
    } else {
        let cur = HUD_STATE.with(|c| c.borrow().master_volume);
        let next = (cur + (notches as f64) * 0.05).clamp(0.0, 1.0);
        apply_master_slider_value(ctrl, next, true);
    }
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_hud(hwnd);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mut wr = RECT::default();
            let _ = GetWindowRect(hwnd, &mut wr);
            let over_interactive = hit_test(pt.x - wr.left, pt.y - wr.top).is_some();
            if let Ok(cur) = LoadCursorW(None, if over_interactive { IDC_HAND } else { IDC_ARROW })
            {
                let _ = SetCursor(cur);
            }
            LRESULT(1)
        }
        WM_TIMER => {
            if wparam.0 == HUD_REFRESH_TIMER_ID {
                if let Some(ctrl) = OVERLAY_CTRL.get() {
                    refresh_hud_state(ctrl, hwnd, false);
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active_flag = (wparam.0 & 0xFFFF) as u32;
            if active_flag == WA_INACTIVE {
                let should_hide = HUD_STATE.with(|c| {
                    let st = c.borrow();
                    st.dragging.is_none() && st.shown_at.elapsed() >= Duration::from_millis(280)
                });
                if should_hide {
                    hide_hud_window(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                hide_hud_window(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_HOTKEY => {
            on_tray_hotkey(wparam.0 as i32);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = ((lparam.0 & 0xFFFF) as u16) as i16 as i32;
            let y = (((lparam.0 >> 16) & 0xFFFF) as u16) as i16 as i32;
            if let Some(ctrl) = OVERLAY_CTRL.get() {
                if let Some((_hi, act, track_rc)) = hit_test(x, y) {
                    match act {
                        HudHitAction::Close => hide_hud_window(hwnd),
                        HudHitAction::ModeToggle => {
                            HUD_STATE.with(|c| {
                                let mut st = c.borrow_mut();
                                st.mode_stage_db = !st.mode_stage_db;
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        HudHitAction::MasterMute => {
                            let next = !ctrl.router.master_mute();
                            ctrl.router.set_master_mute(next);
                            refresh_hud_state(ctrl, hwnd, false);
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        HudHitAction::MasterSlider => {
                            HUD_STATE.with(|c| c.borrow_mut().dragging = Some(DragTarget::Master));
                            let _ = SetCapture(hwnd);
                            apply_master_slider_value(ctrl, slider_ratio_from_x(x, track_rc), false);
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        HudHitAction::DeviceMute(idx) => {
                            let (dev_id, was_muted) = HUD_STATE.with(|c| {
                                c.borrow()
                                    .devices
                                    .get(idx)
                                    .map(|d| (d.id.clone(), d.win_muted))
                                    .unwrap_or_default()
                            });
                            if !dev_id.is_empty() {
                                ctrl.router
                                    .set_render_endpoint_mute_async(dev_id, !was_muted);
                                ctrl.external_device_rev.fetch_add(1, Ordering::Relaxed);
                                HUD_STATE.with(|c| {
                                    let mut st = c.borrow_mut();
                                    if let Some(d) = st.devices.get_mut(idx) {
                                        d.win_muted = !was_muted;
                                    }
                                });
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                        HudHitAction::DeviceSlider(idx) => {
                            HUD_STATE
                                .with(|c| c.borrow_mut().dragging = Some(DragTarget::Device(idx)));
                            let _ = SetCapture(hwnd);
                            apply_device_slider_value(ctrl, idx, x, track_rc, false);
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        HudHitAction::Refresh => {
                            show_hud_window(ctrl, hwnd);
                        }
                        HudHitAction::OpenApp => {
                            hide_hud_window(hwnd);
                            (ctrl.on_open_main)();
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = ((lparam.0 & 0xFFFF) as u16) as i16 as i32;
            let y = (((lparam.0 >> 16) & 0xFFFF) as u16) as i16 as i32;
            let drag = HUD_STATE.with(|c| c.borrow().dragging);
            if let Some(target) = drag {
                if let Some(ctrl) = OVERLAY_CTRL.get() {
                    let track_opt = HUD_STATE.with(|c| {
                        let st = c.borrow();
                        st.hits.iter().find_map(|h| match (target, h.action) {
                            (DragTarget::Master, HudHitAction::MasterSlider) => Some(h.rect),
                            (DragTarget::Device(i), HudHitAction::DeviceSlider(j)) if i == j => {
                                Some(h.rect)
                            }
                            _ => None,
                        })
                    });
                    if let Some(track_rc) = track_opt {
                        match target {
                            DragTarget::Master => {
                                apply_master_slider_value(
                                    ctrl,
                                    slider_ratio_from_x(x, track_rc),
                                    false,
                                );
                            }
                            DragTarget::Device(idx) => {
                                apply_device_slider_value(ctrl, idx, x, track_rc, false);
                            }
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
            } else {
                let new_hov = hit_test(x, y).map(|(i, _, _)| i);
                let changed = HUD_STATE.with(|c| {
                    let mut st = c.borrow_mut();
                    if st.hover_idx != new_hov {
                        st.hover_idx = new_hov;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let had_drag = HUD_STATE.with(|c| c.borrow_mut().dragging.take());
            if had_drag.is_some() {
                let _ = ReleaseCapture();
                if let Some(ctrl) = OVERLAY_CTRL.get() {
                    let s = ctrl.store.get();
                    ctrl.store.save(s, true);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if let Some(ctrl) = OVERLAY_CTRL.get() {
                handle_hud_mouse_wheel(ctrl, hwnd, wparam, lparam);
            }
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_ctrl_shift_period_and_canonical_variants() {
        let p = parse_hotkey_spec("Ctrl+Shift+.").expect("Ctrl+Shift+. valid");
        assert_eq!(p.canonical, "Ctrl+Shift+.");
        assert_eq!(p.vk, VK_OEM_PERIOD.0 as u32);
        assert_eq!(
            p.modifiers,
            MOD_NOREPEAT.0 | MOD_CONTROL.0 | MOD_SHIFT.0
        );

        let p2 = parse_hotkey_spec("  shift + ctrl + period ").unwrap();
        assert_eq!(p2.canonical, "Ctrl+Shift+.");

        let p3 = parse_hotkey_spec("alt + ctrl + v").unwrap();
        assert_eq!(p3.canonical, "Ctrl+Alt+V");

        let p4 = parse_hotkey_spec("F9").unwrap();
        assert_eq!(p4.canonical, "F9");
        assert!(p4.is_fn_key);

        let p5 = parse_hotkey_spec("Ctrl+Alt+Up").unwrap();
        assert_eq!(p5.canonical, "Ctrl+Alt+Up");
    }

    #[test]
    fn reject_bare_or_shift_only_printable_hotkeys_safely() {
        assert!(parse_hotkey_spec("").is_err());
        assert!(parse_hotkey_spec(".").is_err());
        assert!(parse_hotkey_spec("V").is_err());
        assert!(parse_hotkey_spec("Shift+S").is_err());
        assert!(parse_hotkey_spec("Shift+.").is_err());
        assert!(parse_hotkey_spec("Ctrl").is_err());
    }

    #[test]
    fn egui_key_capture_handles_ctrl_shift_period_and_custom_keys() {
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            format_egui_key_as_hotkey(egui::Key::Period, ctrl_shift).unwrap(),
            "Ctrl+Shift+."
        );
        let ctrl_alt = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            format_egui_key_as_hotkey(egui::Key::V, ctrl_alt).unwrap(),
            "Ctrl+Alt+V"
        );
        assert!(format_egui_key_as_hotkey(
            egui::Key::Period,
            egui::Modifiers {
                shift: true,
                ..Default::default()
            }
        )
        .is_err());
    }

    #[test]
    fn hud_snapshot_hides_unselected_default_laptop_speaker() {
        let mut s = AppSettings::default();
        s.device_configured = true;
        s.enable_laptop_speaker = false;
        s.configured_speakers = vec![
            crate::models::ConfiguredSpeakerPick {
                device_id: "bt-1".to_string(),
                device_name: "Headphones (2- X1)".to_string(),
                is_bluetooth: true,
                bt_mac: "11".to_string(),
                role: SpeakerRole::FrontLeft,
                output_bus: Default::default(),
            },
            crate::models::ConfiguredSpeakerPick {
                device_id: "bt-2".to_string(),
                device_name: "Headphones (BT SPEAKER)".to_string(),
                is_bluetooth: true,
                bt_mac: "22".to_string(),
                role: SpeakerRole::Center,
                output_bus: Default::default(),
            },
        ];
        let devs = vec![
            AudioDeviceInfo {
                id: "lap-1".to_string(),
                name: "Speakers (Realtek(R) Audio)".to_string(),
                flow: "render".to_string(),
                is_laptop_hint: true,
                is_default: true,
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-1".to_string(),
                name: "Headphones (2- X1)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
            AudioDeviceInfo {
                id: "bt-2".to_string(),
                name: "Headphones (BT SPEAKER)".to_string(),
                flow: "render".to_string(),
                is_bluetooth: true,
                bt_profile: "A2DP Stereo".to_string(),
                state_bits: 1,
                ..Default::default()
            },
        ];
        let mut tel = EngineTelemetry::default();
        tel.active_speakers = vec![
            crate::models::ActiveSpeakerStatus {
                device_id: "bt-1".to_string(),
                device_name: "Headphones (2- X1)".to_string(),
                role: SpeakerRole::FrontLeft,
                is_bluetooth: true,
                ..Default::default()
            },
            crate::models::ActiveSpeakerStatus {
                device_id: "bt-2".to_string(),
                device_name: "Headphones (BT SPEAKER)".to_string(),
                role: SpeakerRole::Center,
                is_bluetooth: true,
                ..Default::default()
            },
        ];
        let (rows_live, _, _) = build_hud_snapshot(&s, &devs, &tel, false);
        assert_eq!(rows_live.len(), 2);
        assert!(!rows_live.iter().any(|r| r.id == "lap-1"));

        let (rows_paused, _, _) = build_hud_snapshot(&s, &devs, &EngineTelemetry::default(), false);
        assert_eq!(rows_paused.len(), 2);
        assert!(!rows_paused.iter().any(|r| r.id == "lap-1"));
    }

    #[test]
    fn hud_snapshot_and_layout_show_six_devices_including_mobile() {
        let mut s = AppSettings::default();
        s.device_configured = true;
        s.enable_laptop_speaker = true;
        let devs = vec![
            AudioDeviceInfo { id: "hdmi".into(), name: "2 - SMART TV".into(), flow: "render".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "hp".into(), name: "Headphones (Realtek)".into(), flow: "render".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "lap".into(), name: "Speakers (Realtek)".into(), flow: "render".into(), is_laptop_hint: true, state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "bt1".into(), name: "Headphones (2- X1)".into(), flow: "render".into(), is_bluetooth: true, bt_profile: "A2DP Stereo".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "bt2".into(), name: "Headphones (X1)".into(), flow: "render".into(), is_bluetooth: true, bt_profile: "A2DP Stereo".into(), state_bits: 1, ..Default::default() },
            AudioDeviceInfo { id: "mobile:lg1".into(), name: "Lg (Mobile)".into(), flow: "render".into(), is_mobile: true, state_bits: 1, win_volume_pct: 40, ..Default::default() },
        ];
        let mut tel = EngineTelemetry::default();
        tel.active_speakers = devs
            .iter()
            .map(|d| crate::models::ActiveSpeakerStatus {
                device_id: d.id.clone(),
                device_name: d.name.clone(),
                is_bluetooth: d.is_bluetooth,
                ..Default::default()
            })
            .collect();
        let (rows, _, _) = build_hud_snapshot(&s, &devs, &tel, false);
        assert_eq!(rows.len(), 6);
        let mob = rows.iter().find(|r| r.id == "mobile:lg1").expect("Mobile row must appear in HUD");
        assert!(mob.is_mobile);
        assert!(mob.subtitle.contains("Mobile Wi-Fi"));

        let (vis_6, rh_6, h_6) = compute_hud_layout_dp(rows.len(), 720);
        assert_eq!(vis_6, 6);
        assert_eq!(rh_6, 54);
        assert!(h_6 <= 720 - 28);
    }
}
