#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_ui;
mod audio_router;
mod brand_icon;
mod core_audio;
mod device_setup;
mod dsp;
mod hotkey_overlay;
mod media_decoder;
mod mobile_bridge;
mod models;
mod profile_picker;
mod settings_store;
mod video_player;

use std::env;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use eframe::egui;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    FindWindowW, GetCursorPos, GetMessageW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, ShowWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT,
    MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SW_RESTORE, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK,
    WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

use crate::app_ui::{CenterStageApp, FilePickerFn};
use crate::audio_router::AudioRouter;
use crate::core_audio::to_wide;
use crate::settings_store::SettingsStore;

const APP_WINDOW_TITLE: &str = "CenterStage Audio";
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_REQUEST_EXIT: u32 = WM_APP + 2;
const CMD_OPEN_CONSOLE: usize = 1001;
const CMD_MUTE_OUTPUT: usize = 1002;
const CMD_TOGGLE_ENGINE: usize = 1003;
const CMD_EXIT: usize = 1004;
const CMD_QUICK_OVERLAY: usize = 1005;

struct TrayCtx {
    router: Arc<AudioRouter>,
}

static TRAY_CTX: OnceLock<TrayCtx> = OnceLock::new();
static TRAY_HWND: OnceLock<usize> = OnceLock::new();

fn main() {
    let args: Vec<String> = env::args().collect();
    let smoke_test = args.iter().any(|a| a == "--smoke-test");

    if smoke_test {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    // Single-instance named mutex
    let mutex_name = to_wide("Local\\CenterStageAudio_SingleInstance_v1");
    let _mutex_handle = unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())) };
    let already_running = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
    if already_running && !smoke_test {
        focus_existing_window();
        return;
    }

    let base_dir = find_base_dir();
    let store = Arc::new(SettingsStore::new(&base_dir));
    let startup_settings = store.get();
    let router = AudioRouter::new(startup_settings);

    if smoke_test {
        run_smoke_test(&store, &router);
        router.stop();
        return;
    }

    let _ = TRAY_CTX.set(TrayCtx {
        router: Arc::clone(&router),
    });
    hotkey_overlay::init_overlay_controller(
        Arc::clone(&store),
        Arc::clone(&router),
        focus_existing_window,
    );

    router.start();
    let tray_thread = thread::spawn(run_win32_tray_loop);

    let open_media: FilePickerFn = Arc::new(|| {
        show_open_file_dialog(
            "Select Movie / Video / Audio File (Stereo or Dolby 5.1)",
            "Movies & Audio\0*.mp4;*.mkv;*.mov;*.avi;*.webm;*.ts;*.m2ts;*.wmv;*.wav;*.mp3;*.flac;*.m4a;*.aac;*.ac3;*.eac3;*.dts\0All Files\0*.*\0\0",
        )
    });

    let open_sub: FilePickerFn = Arc::new(|| {
        show_open_file_dialog(
            "Select Subtitle File (.srt or .vtt)",
            "Subtitles\0*.srt;*.vtt\0All Files\0*.*\0\0",
        )
    });

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_WINDOW_TITLE)
            .with_icon(brand_icon::egui_window_icon())
            .with_inner_size([1280.0, 730.0])
            .with_min_inner_size([980.0, 620.0]),
        ..Default::default()
    };

    let base_ui = base_dir.clone();
    let store_ui = Arc::clone(&store);
    let router_ui = Arc::clone(&router);

    let _ = eframe::run_native(
        APP_WINDOW_TITLE,
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(CenterStageApp::new(
                cc,
                base_ui,
                store_ui,
                router_ui,
                open_media,
                open_sub,
            )))
        }),
    );

    if let Some(&hwnd_raw) = TRAY_HWND.get() {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw as *mut _),
                WM_REQUEST_EXIT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
    let _ = tray_thread.join();
    router.stop();
}

fn find_base_dir() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("data").is_dir() || dir.join("test-media").is_dir() {
                return dir.to_path_buf();
            }
            if let Some(p1) = dir.parent() {
                if p1.join("data").is_dir() || p1.join("test-media").is_dir() {
                    return p1.to_path_buf();
                }
                if let Some(p2) = p1.parent() {
                    if p2.join("data").is_dir() || p2.join("test-media").is_dir() {
                        return p2.to_path_buf();
                    }
                }
            }
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn run_smoke_test(store: &SettingsStore, router: &Arc<AudioRouter>) {
    router.start();
    let mut t = router.get_telemetry();
    for _ in 0..25 {
        if t.running || !t.error.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        t = router.get_telemetry();
    }
    println!("SMOKE_SETTINGS={}", store.file_path_str());
    println!("SMOKE_RUNNING={}", t.running);
    println!("SMOKE_STATUS={}", t.status);
    println!("SMOKE_EXT={}", t.external_device_name);
    println!("SMOKE_LAP={}", t.center_device_name);
    println!("SMOKE_CAP={}", t.capture_device_name);
    println!("SMOKE_SR={}", t.sample_rate);
    println!("SMOKE_LAT_MS={}", t.estimated_latency_ms);
    println!("SMOKE_ERR={}", t.error);

    router.set_tester(true, "sync", 0.0, 0.0);
    let mut t2 = router.get_telemetry();
    for _ in 0..25 {
        if t2.mode == "test" {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        t2 = router.get_telemetry();
    }
    println!("SMOKE_SPLIT_MODE={}", t2.mode);
    println!("SMOKE_SPLIT_STATUS={}", t2.status);
    println!("SMOKE_SPLIT_ERR={}", t2.error);
    println!("SMOKE_SPLIT_LAT_MS={}", t2.estimated_latency_ms);
    router.set_tester(false, "none", 0.0, 0.55);
    router.set_mode("live");
    thread::sleep(Duration::from_millis(250));
}

fn focus_existing_window() {
    let title_w = to_wide(APP_WINDOW_TITLE);
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title_w.as_ptr())) {
            if !hwnd.0.is_null() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }
}

fn close_app_window() {
    let title_w = to_wide(APP_WINDOW_TITLE);
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title_w.as_ptr())) {
            if !hwnd.0.is_null() {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn show_open_file_dialog(title: &str, filter_double_null: &str) -> String {
    let mut file_buf = vec![0u16; 1024];
    let title_w = to_wide(title);
    let filter_w: Vec<u16> = filter_double_null.encode_utf16().collect();

    let mut ofn = OPENFILENAMEW::default();
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = PCWSTR(filter_w.as_ptr());
    ofn.lpstrFile = windows::core::PWSTR(file_buf.as_mut_ptr());
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = PCWSTR(title_w.as_ptr());
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    unsafe {
        if GetOpenFileNameW(&mut ofn).as_bool() {
            let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
            String::from_utf16_lossy(&file_buf[..end])
        } else {
            String::new()
        }
    }
}

fn run_win32_tray_loop() {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls_name = to_wide("CenterStageAudioTrayWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let title = to_wide("CenterStageAudioTray");
        let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            PCWSTR(cls_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            hinst,
            None,
        ) else {
            return;
        };
        let _ = TRAY_HWND.set(hwnd.0 as usize);

        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = brand_icon::create_win32_tray_icon();
        let tip = to_wide("CenterStage Audio — Pure Rust Engine");
        let tip_len = tip.len().min(nid.szTip.len());
        nid.szTip[..tip_len].copy_from_slice(&tip[..tip_len]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        hotkey_overlay::on_tray_created(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let evt = lparam.0 as u32;
            if evt == WM_LBUTTONDBLCLK {
                focus_existing_window();
            } else if evt == WM_RBUTTONUP {
                show_tray_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if let Some(ctx) = TRAY_CTX.get() {
                match id {
                    CMD_OPEN_CONSOLE => focus_existing_window(),
                    CMD_QUICK_OVERLAY => hotkey_overlay::on_tray_open_overlay(),
                    CMD_MUTE_OUTPUT => ctx.router.set_master_mute(!ctx.router.master_mute()),
                    CMD_TOGGLE_ENGINE => {
                        if ctx.router.is_running() {
                            ctx.router.stop_async();
                        } else {
                            ctx.router.start_async();
                        }
                    }
                    CMD_EXIT => {
                        close_app_window();
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            hotkey_overlay::on_tray_hotkey(wparam.0 as i32);
            LRESULT(0)
        }
        hotkey_overlay::WM_UPDATE_HOTKEY => {
            hotkey_overlay::on_tray_update_hotkey(hwnd);
            LRESULT(0)
        }
        hotkey_overlay::WM_OPEN_VOLUME_OVERLAY => {
            hotkey_overlay::on_tray_open_overlay();
            LRESULT(0)
        }
        WM_REQUEST_EXIT | WM_DESTROY => {
            hotkey_overlay::on_tray_destroy(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };
    let open_w = to_wide("Open CenterStage Window");
    let hud_w = to_wide("Quick Volume Overlay");
    let mute_w = to_wide("Mute Output");
    let eng_w = to_wide("Pause / Resume Engine");
    let exit_w = to_wide("Exit CenterStage Audio");

    let is_muted = TRAY_CTX.get().map(|c| c.router.master_mute()).unwrap_or(false);
    let mute_flags = MF_STRING | if is_muted { MF_CHECKED } else { MF_UNCHECKED };

    let _ = AppendMenuW(hmenu, MF_STRING, CMD_OPEN_CONSOLE, PCWSTR(open_w.as_ptr()));
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_QUICK_OVERLAY, PCWSTR(hud_w.as_ptr()));
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hmenu, mute_flags, CMD_MUTE_OUTPUT, PCWSTR(mute_w.as_ptr()));
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_TOGGLE_ENGINE, PCWSTR(eng_w.as_ptr()));
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_EXIT, PCWSTR(exit_w.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(hmenu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
    let _ = DestroyMenu(hmenu);
}
