# CenterStage Audio

**CenterStage Audio** is a 100% native **Rust** desktop application for Windows that turns multiple wired, built-in, and Bluetooth speakers into a synchronized surround-sound stage — with **no browser dependencies**, **no HTML/JS/C#/PowerShell**, and **no Windows driver or registry modifications**.

Use it to dedicate your laptop's built-in speakers to crisp Center dialogue while wide Left/Right effects play on external stereo speakers, plus optional Bluetooth rear surround speakers and a subwoofer (LFE).

---

## Key Features

- **Speaker Setup Profile Picker (`src/profile_picker.rs`) & Multi-Device Wizard (`src/device_setup.rs`)**
  - Opens on launch (configurable via toggle) with visual layout cards: **Auto Detect**, **Combine All (Mono)**, **Stereo (2.0)** (with optional Center), **5.1 Surround**, **7.1 Surround**, and **Custom Stage**.
  - Supports stacking multiple speakers on the same channel, splitting stereo endpoints onto **Left Only**, **Right Only**, or **Both (L+R)** buses (`OutputBus`), and automatic Bluetooth A2DP diagnostics/activation with duplicate role conflict detection.
- **Dynamic Connected-Only UI**
  - Defaults to a compact, zero-scroll **Simple View** layout showing only **actively connected** speaker cards and live level meters — disconnected or standby devices stay tucked inside **Speakers & Sync**.
  - Adaptive speaker stage reflows automatically as wired or Bluetooth devices connect or disconnect.
  - Uses custom vector icons, stacked `Label / Value` sliders (double-click to reset), pill toggles, and confirmation steps before swapping speakers, applying routing presets, or resetting defaults.
- **Live Center-Fill & BT-First Synchronization (WASAPI Loopback)**
  - Captures Windows playback audio via WASAPI loopback, including automatic reversible **BT-first Live sync** (via Windows' user-mode `IPolicyConfigWin7` API) when full-range Bluetooth audio (`Mono All`, `Front L/R`, `Mirror All`) is combined with faster wired/laptop speakers, restoring the original default device on stop or exit.
  - Extracts Center dialogue using a real-time **512-pt Radix-2 STFT FFT** processor (`CenterExtractor`) with **Dialogue Clarity EQ** (`high-pass`, `presence` bell, `low-pass`), fractional/integer delay lines, rear surround filtering, **8th-order Butterworth acoustic-resonance Subwoofer (LFE)** crossover (`strict_sub_only`), soft limiting, and clean peak limiting (`CleanPeakLimiter`).
- **Cinema 5.1 + Native Video Player**
  - Plays discrete multichannel files (`.mp4`, `.mkv`, `.mov`, `.avi`, `.webm`, `.ts`, `.m2ts`, `.wmv`, `.wav`, `.mp3`, `.flac`, `.m4a`, `.aac`, `.ac3`, `.eac3`, `.dts`) via `ffmpeg`/`ffprobe` or the built-in WAV decoder.
  - Includes a native video viewport, `.srt`/`.vtt` subtitles, fullscreen mode, audio track switching, and routing presets (**Strict 5.1 Split**, **Mirror All**, **Front L/R Only**, **Swap L <-> R**) plus an expandable 5.1/7.1 percentage routing matrix.
  - Automatically folds missing channels cleanly when optional Bluetooth speakers disconnect.
- **Sync & Calibration (`Test & Sync`)**
  - Plays isolated channel test tones (`FL`, `FC`, `FR`, `SL`, `SR`, `LFE`, `SYNC`), includes a **30-second microphone-assisted Test & Auto-Sync** pass that measures frequency accuracy, channel separation, glitch/drift metrics, and Bluetooth-to-laptop latency alignment, plus pan sweep testing.
- **Native Windows Integration**
  - GPU-accelerated `eframe`/`egui` (`glow`) interface with custom obsidian/cyan/amber brand icon embedded in the executable and window title bar.
  - Single-instance named mutex and Win32 system tray menu (**Open CenterStage Window**, **Mute Output**, **Pause / Resume Engine**, **Exit CenterStage Audio**).
  - Unified configuration auto-saved to `data/settings.json`.

---

## Quick Start

1. Run **`CenterStageAudio.exe`** (or `cargo run --release`).
2. Complete the **Device Setup** wizard to pick your wired and Bluetooth speakers, assign roles, verify each speaker with its test tone, and save.
3. Play any browser video, music, or local movie — CenterStage routes dialogue, stereo effects, and optional surround/subwoofer channels automatically.

### Command-Line Flag

- `CenterStageAudio.exe --smoke-test` — starts the audio engine briefly, prints telemetry (`SMOKE_SETTINGS`, `SMOKE_RUNNING`, `SMOKE_STATUS`, detected devices, sample rate, latency, and `test` mode verification), and exits.

---

## Navigation Overview

| View | Tabs | Purpose |
| --- | --- | --- |
| **Simple View** *(default)* | `Mixer`, `Cinema 5.1`, `Test & Sync` | Daily listening with live connected speakers, quick controls, media playback, and channel tests |
| **Advanced** | `Mixer`, `Advanced Settings`, `Speakers & Sync`, `Tuning & EQ`, `Cinema 5.1`, `Test & Sync` | Role overrides, multi-Bluetooth options, per-device delay alignment, STFT Center Extractor & interactive EQ graph, and 5.1/7.1 routing matrix |

---

## Keyboard Shortcuts

| Key | Context | Action |
| --- | --- | --- |
| `Space` | `Cinema 5.1` (media loaded) | Play / Pause media |
| `Space` | Other tabs (no control focused) | Pause / Resume live audio engine |
| `M` | Any tab (no control focused) | Toggle Master Mute |
| `Left` / `Right` | Media loaded | Seek `-10s` / `+10s` |
| `F` | Media loaded | Toggle fullscreen video |
| `Esc` | Fullscreen video | Exit fullscreen |

---

## Prerequisites & Building from Source

### Requirements

- **Windows 10 / 11** (uses Win32 WASAPI, Bluetooth, Registry, Dialogs, and Tray APIs).
- **Rust toolchain:** `stable-x86_64-pc-windows-gnu` (pinned in `rust-toolchain.toml` and `.cargo/config.toml`).
- **MinGW-w64 (`dlltool.exe`, optional `windres.exe`):** Required on `PATH` for the `windows-gnu` target (for example, WinLibs POSIX MSVCRT installed via `winget`). `build.rs` automatically runs `windres.exe` when found on `PATH` or under `%LOCALAPPDATA%\Microsoft\WinGet\Packages\*WinLibs*\mingw64\bin` to embed `assets/centerstage.ico` into the `.exe`.
- **Optional — FFmpeg (`ffmpeg.exe` & `ffprobe.exe`):** Required on `PATH` for decoding compressed video and multichannel audio formats in **Cinema 5.1**. Uncompressed `.wav` files decode natively in Rust.

### Commands

```powershell
# Run unit tests
cargo test

# Build optimized release binary
cargo build --release --target x86_64-pc-windows-gnu

# Copy binary to project root (stop any running instance first)
Copy-Item .\target\x86_64-pc-windows-gnu\release\CenterStageAudio.exe .\CenterStageAudio.exe -Force

# Optional headless engine check
.\CenterStageAudio.exe --smoke-test
```

---

## Project Structure

```text
.
├── Cargo.toml / Cargo.lock / rust-toolchain.toml
├── .cargo/config.toml          # Default target: x86_64-pc-windows-gnu
├── build.rs                    # Embeds assets/app.rc & icon via windres.exe
├── assets/
│   ├── app.rc
│   ├── centerstage.ico
│   ├── centerstage.svg
│   └── favicon.ico
├── src/
│   ├── main.rs                 # Entry point, single-instance mutex, --smoke-test, Win32 tray
│   ├── app_ui.rs               # eframe/egui Simple & Advanced UI, stage, meters, EQ, matrix
│   ├── profile_picker.rs       # Startup speaker layout picker & per-channel placement UI
│   ├── device_setup.rs         # Multi-device wired/BT scan, A2DP diagnostics & setup wizard
│   ├── audio_router.rs         # Real-time routing engine, clock-drift/delay sync, telemetry
│   ├── core_audio.rs           # WASAPI device enumeration, BT/A2DP metadata & helpers
│   ├── dsp.rs                  # Radix-2 STFT CenterExtractor, EQ, crossovers, delay, limiters
│   ├── media_decoder.rs        # FFmpeg/FFprobe & native WAV multichannel decoder
│   ├── video_player.rs         # Native video frame & subtitle rendering support
│   ├── models.rs               # Speaker roles, routing matrix, EQ & AppSettings schemas
│   ├── settings_store.rs       # Persistent JSON storage (data/settings.json)
│   └── brand_icon.rs           # Canonical vector logo & window/tray icon generation
└── data/settings.json          # Local auto-saved settings (gitignored)
```

---

## Notes & Troubleshooting

- **Bluetooth shows connected without audio:** Click **Reconfigure Speakers** in the footer to open the **Device Setup** wizard and check whether Windows started the A2DP audio profile. Use the in-app enable button or **Open Sound Settings** if needed. Some Bluetooth adapters only allow one active A2DP audio stream at a time; disconnecting or disabling unused Bluetooth speakers avoids conflicts.
- **No separate system driver required:** CenterStage operates purely in user mode via Windows WASAPI and never installs custom audio drivers. During BT-first Live sync, it temporarily sets your Bluetooth speaker as the default Windows playback device via the user-mode `IPolicyConfigWin7` COM API and restores your original speaker automatically when playback stops or the app exits.
