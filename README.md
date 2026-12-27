<p align="center">
  <img src="assets/centerstage.svg" alt="CenterStage Audio Logo" width="84" />
</p>

<h1 align="center">CenterStage Audio</h1>

<p align="center">
  A 100% native <strong>Rust</strong> desktop audio console for Windows that combines built-in laptop speakers, wired stereo speakers, subwoofers, and Bluetooth A2DP speakers into a synchronized multi-channel stage with zero custom audio driver installations.
</p>

<p align="center">
  <a href="#user-interface">Screenshots</a> &bull;
  <a href="#key-features">Key Features</a> &bull;
  <a href="#navigation-overview">Navigation</a> &bull;
  <a href="#building-from-source">Build from Source</a> &bull;
  <a href="#project-structure">Project Structure</a> &bull;
  <a href="#license">License</a>
</p>

<p align="center">
  Developed by <a href="https://github.com/vijayakumardevforge"><strong>vijayakumardevforge</strong></a> and <a href="https://github.com/RajKumar-008"><strong>RajKumar-008</strong></a>
</p>

---

## Overview

**CenterStage Audio** lets you dedicate your laptop's built-in speakers to crisp Center dialogue while wide Left/Right effects play over external wired speakers, optional Bluetooth rear surround channels, and an acoustic-resonance Subwoofer (LFE) output — or combine every connected speaker into a synchronized mono/stereo stage.

Written end-to-end in native **Rust** using GPU-accelerated `eframe`/`egui` (`glow`) and Win32 WASAPI APIs with no browser runtime, HTML/JS UI, C#, or third-party virtual audio drivers.

---

## User Interface

### Studio Mixer Console
![CenterStage Audio Mixer Console](docs/screenshots/mixer.png)

### Speaker Setup Profile Picker
![CenterStage Audio Speaker Setup Profile Picker](docs/screenshots/profile-picker.png)

### Cinema 5.1 Player and Channel Routing
![CenterStage Audio Cinema 5.1 and Routing](docs/screenshots/cinema-51.png)

### 30-Second Calibration and Test Suite
![CenterStage Audio Test and Sync](docs/screenshots/test-sync.png)

---

## Key Features

- **Speaker Setup Profile Picker (`src/profile_picker.rs`) & Multi-Device Wizard (`src/device_setup.rs`)**
  - Launch workflow with visual layout cards: **Auto Detect**, **Combine All (Mono)**, **Stereo (2.0)** (with optional Center channel), **5.1 Surround**, **7.1 Surround**, and **Custom Stage**.
  - Assign multiple speakers to the same channel, or split a 2-channel stereo endpoint onto **Both (L+R)**, **Left Only (L)**, or **Right Only (R)** buses (`OutputBus`).
  - Automatic wired and Bluetooth A2DP discovery, HFP telephony vs A2DP readiness checks, in-app A2DP activation helper, and duplicate role conflict detection.
- **Dynamic Connected-Only Studio UI (`src/app_ui.rs`)**
  - Warm obsidian and brushed champagne-gold desktop theme with responsive left navigation rail, circular master volume rotary gauge, dynamic connected-speaker cards, live level meters, idle/live waveform display, and vector icons.
  - Shows only actively connected speakers and live channel meters on the **Mixer** view while keeping standby/disconnected configuration tucked inside **Speakers & Sync**.
- **Live Center-Fill & BT-First Loopback Sync (`src/audio_router.rs`, `src/core_audio.rs`)**
  - Captures Windows system and browser playback via WASAPI loopback with automatic reversible **BT-first Live sync** (temporarily routes full-range audio to Bluetooth first via Windows' user-mode `IPolicyConfigWin7` COM API, delays faster wired/laptop speakers to match, and restores your original Windows default speaker on stop or exit).
  - Adaptive ASRC clock-drift tracking, dynamic delay alignment (`Ultra-Low`, `Balanced`, `Smooth`), and instant bypass when Bluetooth devices disconnect.
- **Real-Time DSP Pipeline (`src/dsp.rs`)**
  - Dual center dialogue extractors (**Fast Center** zero-lookahead and **512-pt Radix-2 STFT FFT** spectral focus), interactive **Dialogue Clarity EQ** (`High-Pass`, `Vocal Presence` bell, `Low-Pass`), rear surround spatial filtering, soft limiting, and clean peak limiting (`CleanPeakLimiter`).
  - Dedicated **8th-order Butterworth acoustic-resonance Subwoofer (LFE)** low-pass crossover (`strict_sub_only`) that isolates deep bass impact while blocking vocals and mids from woofer outputs.
- **Cinema 5.1 / 7.1 Media Player (`src/media_decoder.rs`, `src/video_player.rs`)**
  - Plays multichannel video and audio formats (`.mkv`, `.mp4`, `.mov`, `.avi`, `.webm`, `.ts`, `.m2ts`, `.wmv`, `.ac3`, `.eac3`, `.dts`, `.flac`, `.wav`, `.mp3`, `.m4a`, `.aac`) with native `.srt`/`.vtt` subtitles, fullscreen video mode, and audio track switching.
  - Includes visual routing preset cards (**Strict 5.1 Split**, **Mirror All**, **Front L/R Only**, **Swap L <-> R**), an expandable 7x8 percentage routing matrix editor, and automatic stem folding when surround speakers are unavailable.
- **30-Second Calibration & Channel Diagnostics (`Test & Sync`)**
  - Plays isolated speaker chimes (`FL`, `FC`, `FR`, `SL`, `SR`, `LFE`, `SYNC`), surround orbit sweeps, and front pan sweeps.
  - Runs an automated 30-second microphone-assisted test measuring per-channel frequency accuracy, SNR, Bluetooth glitch health, and multi-round Bluetooth-to-wired latency alignment.
- **Native Windows Integration (`src/main.rs`, `src/brand_icon.rs`)**
  - Single-instance named mutex, Win32 system tray menu (**Open Console**, **Mute Output**, **Pause / Resume**, **Exit**), embedded multi-size application icon (`assets/centerstage.ico`), and auto-saved JSON configuration in `data/settings.json`.

---

## Navigation Overview

| View Mode | Available Screens | Purpose |
| --- | --- | --- |
| **Simple View** *(default)* | `Mixer`, `Cinema 5.1`, `Test & Sync` | Daily live mixing for actively connected speakers, movie/multichannel playback, and channel/latency calibration |
| **Advanced** | `Overrides`, `Speakers & Sync`, `Tuning & EQ` (plus all Simple tabs) | Protected role overrides, multi-Bluetooth toggle, per-channel delay nudging, STFT Center Extractor & draggable EQ curve, and raw routing matrix |

---

## Keyboard Shortcuts

| Shortcut | Context | Action |
| --- | --- | --- |
| `Space` | `Cinema 5.1` (media loaded) | Play / Pause loaded video or audio |
| `Space` | Other screens (no input focused) | Pause / Resume audio engine |
| `M` | Any screen (no input focused) | Toggle Master Mute |
| `Left` / `Right` | Media loaded | Seek `-10s` / `+10s` |
| `F` | Media loaded | Toggle fullscreen video viewport |
| `Esc` | Fullscreen video | Exit fullscreen |

---

## Building from Source

### Prerequisites

- **OS:** Windows 10 or Windows 11 (x86_64) using Win32 WASAPI, Bluetooth, COM, Dialogs, Registry, and Tray APIs.
- **Rust Toolchain:** `stable-x86_64-pc-windows-gnu` (configured via `rust-toolchain.toml` and `.cargo/config.toml`).
- **MinGW-w64 (`dlltool.exe`, `windres.exe`):** Required on `PATH` (or via WinGet `WinLibs`) for linking GNU targets and embedding `assets/centerstage.ico` via `build.rs`.
- **Optional — FFmpeg (`ffmpeg.exe` and `ffprobe.exe`):** Required on `PATH` (or alongside the executable) for compressed movie/surround formats in **Cinema 5.1**. Uncompressed `.wav` files decode natively in Rust.

### Commands

```powershell
# Run compile checks across all targets
cargo check --all-targets

# Run unit tests
cargo test --bin CenterStageAudio

# Build optimized release executable
cargo build --release --target x86_64-pc-windows-gnu

# Copy release binary to project root (ensure running instance is closed first)
Copy-Item .\target\x86_64-pc-windows-gnu\release\CenterStageAudio.exe .\CenterStageAudio.exe -Force

# Optional headless engine verification
.\CenterStageAudio.exe --smoke-test
```

---

## Project Structure

```text
.
├── Cargo.toml                  # Package metadata and dependencies
├── Cargo.lock                  # Locked dependency versions
├── LICENSE                     # MIT License
├── README.md                   # Documentation and UI showcase
├── build.rs                    # Windows resource & icon embedding via windres.exe
├── rust-toolchain.toml         # Pinned stable-x86_64-pc-windows-gnu toolchain
├── .cargo/config.toml          # Default Windows GNU target configuration
├── assets/
│   ├── app.rc                  # Win32 resource manifest referencing centerstage.ico
│   ├── centerstage.ico         # Multi-size 16-256px application icon
│   ├── centerstage.svg         # Vector SVG brand emblem
│   └── favicon.ico             # Companion multi-size icon
├── docs/
│   └── screenshots/            # UI screenshots displayed in README
│       ├── mixer.png
│       ├── profile-picker.png
│       ├── cinema-51.png
│       └── test-sync.png
├── src/
│   ├── main.rs                 # Entry point, single-instance mutex, --smoke-test, Win32 tray
│   ├── app_ui.rs               # Main studio UI, theme tokens, meters, EQ graph, routing UI
│   ├── profile_picker.rs       # Launch speaker layout picker and per-channel bus placement
│   ├── device_setup.rs         # Hardware/A2DP discovery wizard and conflict resolution
│   ├── audio_router.rs         # Real-time WASAPI audio routing, ASRC sync & 30s calibration
│   ├── core_audio.rs           # WASAPI enumeration, Bluetooth A2DP probes, COM default helpers
│   ├── dsp.rs                  # STFT/fast center extraction, Clarity EQ, 8th-order LFE & limiters
│   ├── media_decoder.rs        # FFmpeg/FFprobe and native WAV multichannel decoder
│   ├── video_player.rs         # Native video texture sync and SRT/VTT subtitle parser
│   ├── models.rs               # AppSettings, speaker roles, routing matrix & telemetry schemas
│   ├── settings_store.rs       # Thread-safe atomic persistence to data/settings.json
│   └── brand_icon.rs           # Programmatic 4x MSAA icon/SVG generator & asset verifier
└── data/settings.json          # Machine-local runtime settings (gitignored)
```

---

## Technical Notes

- **User-Mode Operation Only:** CenterStage Audio installs zero kernel drivers and modifies no Windows driver binaries. During BT-first Live loopback sync, it switches the default Windows playback device using Windows' standard user-mode `IPolicyConfigWin7` COM interface and restores your original speaker automatically when playback pauses, stops, or exits.
- **Bluetooth Multi-Stream Behavior:** Many laptop Bluetooth adapters restrict simultaneous active A2DP audio streams (typically 1 to 2 concurrent speakers). Live browser/YouTube loopback sync is best suited to 1 full-range Bluetooth speaker paired with wired/laptop speakers, while **Cinema 5.1 / Media** mode aligns discrete wired and Bluetooth channels directly via independent software delay lines.

---

## License

Licensed under the **MIT License**. See [LICENSE](LICENSE) for full terms.
