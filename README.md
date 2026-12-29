<p align="center">
  <img src="assets/centerstage.svg" alt="CenterStage Audio Logo" width="84" />
</p>

<h1 align="center">CenterStage Audio</h1>

<p align="center">
  A 100% native <strong>Rust</strong> desktop audio console for Windows that combines built-in laptop speakers, wired stereo speakers, subwoofers, Bluetooth speakers, and wireless earbuds into a synchronized multi-channel soundstage with zero custom audio driver installation required by default.
</p>

<p align="center">
  <a href="#user-interface">Screenshots</a> &bull;
  <a href="#key-features">Key Features</a> &bull;
  <a href="#market-comparison">Market Comparison</a> &bull;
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

**CenterStage Audio** turns everyday mixed speakers into a cohesive room soundstage: dedicate your laptop's built-in speakers to crisp **Center** dialogue while wide **Front L/R** effects play over external wired speakers, extend surround width with **Bluetooth Rear L/R** speakers or **wireless earbuds**, and isolate deep physical bass onto an acoustic-resonance **Subwoofer (LFE)** output — or lock every speaker together in synchronized **Combine All (Mono)** mode.

Built end-to-end in native **Rust** with GPU-accelerated `eframe`/`egui` (`glow`) and Win32 WASAPI/COM APIs, CenterStage Audio runs without Electron, Chromium, C#, or mandatory kernel virtual audio drivers.

---

## User Interface

### Studio Mixer Console

![CenterStage Audio Mixer Console](docs/screenshots/mixer.png)

### Speaker Setup Profile Picker

![CenterStage Audio Speaker Setup Profile Picker](docs/screenshots/profile-picker.png)

### Cinema 5.1 Player and Channel Routing

![CenterStage Audio Cinema 5.1 and Routing](docs/screenshots/cinema-51.png)

### Adaptive Calibration and Test Suite

![CenterStage Audio Test and Sync](docs/screenshots/test-sync.png)

---

## Key Features

- **Guided Onboarding, Profile Picker (`src/profile_picker.rs`) & Hardware Wizard (`src/device_setup.rs`)**
  - First-launch guided stepper (`01 Choose Speakers` -> `02 Adaptive Test & Sync` -> `03 Open Mixer`) plus anytime quick **Instructions** access and **Skip to Dashboard**.
  - Visual room layout picker supporting **Auto Detect**, **Combine All (Mono)**, **Stereo (2.0)** (with optional dedicated **Center** channel), **5.1 Surround**, **7.1 Surround**, and **Custom Stage**.
  - Place multiple physical speakers onto the same role or split a 2-channel stereo endpoint onto **Both (L+R)**, **Left Only (L)**, or **Right Only (R)** (`OutputBus`), with live A2DP vs HFP probing and duplicate conflict checks.
- **Dynamic Connected-Only Mixer & Dedicated `Channels` Console (`src/app_ui.rs`)**
  - Warm obsidian and brushed champagne-gold studio console with responsive sidebar navigation, circular master volume gauge, dynamic speaker cards, idle/live waveform strip, and live per-output dB meters showing only actively connected speakers.
  - Dedicated **Channels** tab for controlling per-device Windows hardware volume (`0-100%`), per-device mute, one-click `Set All Windows 100%`, and independent CenterStage channel gain trims.
- **Live Center-Fill, Slowest-BT Default & Optional Virtual Master Bridge (`src/audio_router.rs`, `src/core_audio.rs`)**
  - Captures system/browser playback over WASAPI loopback using zero kernel drivers in default mode: automatically picks the **slowest active full-range Bluetooth endpoint** (highest calibrated air offset, e.g. a room BT speaker ahead of faster earbuds) as temporary Windows Default via `IPolicyConfigWin7`, aligns faster wired/BT devices with `FractionalDelayLine`, and restores your original Windows playback device automatically on pause, stop, or exit.
  - Adaptive ASRC clock-drift tracking (`Ultra-Low`, `Balanced`, `Smooth`), instant bypass when Bluetooth disconnects, and an optional **Virtual Master Output Bridge** mode (auto-detecting a user-installed signed virtual cable such as VB-Audio Virtual Cable when syncing 2-3 independent Bluetooth speakers directly under one virtual master bus).
- **Adaptive Early-Lock Test & Live BT Delay Fine-Tune (`Test & Sync`)**
  - Scales test duration automatically (`6.0-45.0 s`) based on active channels and Bluetooth devices instead of waiting on a rigid timer.
  - Evaluates microphone-captured chirp bursts incrementally and locks early per Bluetooth device as soon as `>= 3` verified rounds agree within `<= 4.0 ms` total spread (`+/- 2.0 ms`), while fast-bailing after 3 missed rounds on quiet in-ear earbuds with guided hints.
  - Includes isolated per-pad chimes (`FL`, `FC`, `FR`, `SL`, `SR`, `LFE`, `SYNC`), surround orbit sweep, **Sync Clap**, and a live **BT Delay Fine-Tune** (`0.0-420.0 ms` + `-5 / +5 ms`) bar right next to `Sync Clap` for effortless earbud tuning by ear.
- **Real-Time Studio DSP Pipeline (`src/dsp.rs`)**
  - Dual center extractors (**Fast Center** zero-lookahead and **512-pt Radix-2 STFT** spectral focus), **Dialogue Clarity EQ** (`High-Pass`, `Vocal Presence`, `Low-Pass` with interactive draggable curve), rear surround spatial filtering, soft limiting, and clean peak limiting (`CleanPeakLimiter`).
  - Dedicated **8th-order Butterworth (`-48 dB/oct`) acoustic-resonance Subwoofer LFE filter** (`strict_sub_only`) delivering tight sub-bass punch while rejecting mids and vocals from woofer speakers.
- **Cinema 5.1 / 7.1 Media Player (`src/media_decoder.rs`, `src/video_player.rs`)**
  - Plays multichannel video and audio containers (`.mkv`, `.mp4`, `.mov`, `.avi`, `.ac3`, `.eac3`, `.dts`, `.flac`, `.wav`, `.mp3`, and related FFmpeg-supported formats; native Rust WAV reader for uncompressed PCM/EXTENSIBLE WAV) with `.srt`/`.vtt` subtitles and fullscreen playback.
  - Routing preset cards (**Strict 5.1 Split**, **Mirror All**, **Front L/R Only**, **Swap L <-> R**), expandable 7x8 percentage routing matrix editor, and automatic stem folding for fewer connected speakers.
- **Native Windows Integration (`src/main.rs`, `src/brand_icon.rs`)**
  - Single-instance named mutex, Win32 system tray menu (**Open CenterStage Window**, **Mute Output**, **Pause / Resume Engine**, **Exit CenterStage Audio**), embedded multi-size application icon (`assets/centerstage.ico`), `--smoke-test` CLI diagnostic mode, and atomic JSON persistence in `data/settings.json`.

---

## Market Comparison

Most existing Windows audio tools solve **one narrow piece** of the problem (virtual mixing, EQ on one speaker, gaming stream routing, or manual stereo cloning) while leaving consumers to troubleshoot Bluetooth latency echoes, speaker placement, bass isolation, and channel separation by hand.

### Side-by-Side Feature Matrix

| Capability | CenterStage Audio | VoiceMeeter (Banana / Potato) | VB-Cable / VAC + Audio Repeater | Windows Stereo Mix / Win11 Shared Audio | Equalizer APO | Dolby Access / SteelSeries Sonar | PairPlay / WaveSync / SynchCast | AudioRelay / SoundSeeder |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **Mandatory kernel driver install** | No (zero-driver default; optional bridge) | Yes (virtual audio drivers) | Yes (virtual audio cable driver) | No | APO hook per endpoint | Spatial / virtual endpoints | No (WASAPI loopback) | Optional virtual driver / client app |
| **Automated mic latency calibration** | **Yes (Adaptive Early-Lock `<= 4.0 ms`)** | No (manual ms typing) | No (manual ms config) | No (0 sync on Stereo Mix) | No | No | No (manual sliders) | Partial (network buffer heuristics) |
| **Live BT-vs-Wired & Multi-BT align** | **Yes (Slowest-BT auto default + BT Fine-Tune)** | Manual Out A1-A5 delay ms | Manual per-repeater buffer | Mixed BT+wired unsupported | Single endpoint focus | Single physical output focus | Manual stereo delay (`0-500 ms`) | Wi-Fi/phone focus, not BT cinema |
| **Continuous clock-drift ASRC** | **Yes (live ppm compensation)** | Partial hardware clock lock | No | No | No | No | Varies / static buffer | Network resync |
| **Dedicated Center voice extraction** | **Yes (STFT spectral + Dialogue EQ)** | Basic pan/mono fold | No | No | Manual scripts only | Virtual surround downmix | No (stereo mirror only) | No |
| **8th-order strict Subwoofer LFE DSP** | **Yes (`-48 dB/oct` Butterworth LFE)** | Basic EQ / crossover filters | No | No | Manual biquad scripting | Headphone/AVR profile only | No | No |
| **5.1 / 7.1 room layout & L/R split** | **Yes (2.0 / 5.1 / 7.1 / Custom + Matrix)** | Bus matrix (A1-A5, manual) | No | No | Channel copy scripting | Virtual 7.1 to single device | Stereo clone only | Stereo network sync only |
| **Built-in 5.1 Video & Subtitle Player** | **Yes (discrete multichannel + `.srt`/`.vtt`)** | No | No | No | No | No | No | Audio player / mirror only |
| **Tech stack & resource footprint** | **100% Native Rust (`eframe`/`glow`)** | Native C/C++ + kernel driver | Native C/C++ driver + scripts | Windows OS built-in | Native C++ APO | Electron / WebView / OEM suites | Desktop / UWP wrappers | Java / Mobile-PC runtime |

### Why CenterStage Audio Stands Out

1. **Solves Mixed Bluetooth + Laptop + Wired Timing Automatically (`VoiceMeeter`, `PairPlay`, `WaveSync`, `SynchCast`, `Stereo Mix`)**
   - Manual utilities like **PairPlay**, **WaveSync**, **SynchCast**, and **VoiceMeeter** leave you playing a metronome by ear and guessing millisecond offsets whenever Bluetooth hardware reconnects or buffers change.
   - **Windows Stereo Mix** introduces severe echo between laptop speakers (`~5-20 ms`) and Bluetooth A2DP (`~180-320 ms`), while **Windows 11 Shared Audio** restricts broadcasting to compatible Bluetooth LE Audio accessories.
   - **CenterStage Audio** automatically measures hardware chirps via your microphone with **Adaptive Early-Lock calibration**, promotes the slowest full-range Bluetooth speaker to Windows Default cleanly, keeps faster speakers and earbuds aligned via `FractionalDelayLine`, and continuously compensates for Bluetooth oscillator drift (`ppm`).
2. **True Multi-Speaker Room Stage vs. Single-Device Suites (`Dolby Access`, `SteelSeries Sonar`, `Equalizer APO`)**
   - **Dolby Access** optimizes spatial virtualization for a single pair of headphones or one HDMI AVR, **SteelSeries Sonar** routes app stems into one primary Windows playback endpoint, and **Equalizer APO** is an expert-level scriptable filter tool that lacks multi-device loopback clock sync or live BT timing alignment.
   - **CenterStage Audio** treats separate everyday hardware (laptop speakers + 3.5 mm desktop speakers + Bluetooth cubes/earbuds + mini subwoofer) as one synchronized surround stage with dedicated Center speech clarity and pure-bass LFE filtering.
3. **Zero Mandatory Drivers, Yet Optional Bridge Power (`VB-Cable`, `VAC`)**
   - Standalone **VB-Cable** / **Virtual Audio Cable** users must install kernel drivers and wire **Audio Repeater** windows manually. CenterStage Audio works cleanly right out of the box with zero driver installation, and if a power user installs VB-Audio Virtual Cable for multi-BT virtual master routing, CenterStage detects it automatically and restores the original Windows speaker on Pause or Exit.
4. **Where Competitors Still Fit Best**
   - **VoiceMeeter Potato** remains ideal for broadcasters needing multi-PC VBAN/ASIO DAW patching and OBS virtual microphone buses; **Dolby Access** remains unmatched when feeding an official Dolby Atmos bitstream to a single certified AVR or Atmos headset. For **everyday multi-speaker combining, synced Bluetooth + wired playback, clear dialogue on laptop speakers, and home-theater split on Windows**, **CenterStage Audio** delivers an all-in-one native workflow no single-purpose utility matches.

---

## Navigation Overview

| View Mode | Available Screens | Purpose |
| --- | --- | --- |
| **Simple View** *(default)* | `Mixer`, `Channels`, `Cinema 5.1`, `Test & Sync` | Daily live mixing on connected speakers, hardware/channel volume management, multichannel video playback, and adaptive sync calibration |
| **Advanced** | `Overrides`, `Speakers & Sync`, `Tuning & EQ` *(plus all Simple tabs)* | Role lock overrides, multi-Bluetooth settings, optional Virtual Master Bridge, delay trims, STFT Center Extractor & draggable EQ curve, and 7x8 routing matrix |
| **Utilities** *(bottom rail)* | `Settings`, `Instructions`, `About` | Toggle Advanced view, reopen the 3-step onboarding walkthrough, and inspect system/audio diagnostics |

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

- **OS:** Windows 10 or Windows 11 (`x86_64`) using Win32 WASAPI, Bluetooth, COM, Dialogs, Registry, and Tray APIs.
- **Rust Toolchain:** `stable-x86_64-pc-windows-gnu` (configured via `rust-toolchain.toml` and `.cargo/config.toml`).
- **MinGW-w64 (`dlltool.exe`, `windres.exe`):** Required on `PATH` (for example via WinGet `WinLibs`) for linking GNU targets and embedding `assets/centerstage.ico` via `build.rs`.
- **Optional — FFmpeg (`ffmpeg.exe` and `ffprobe.exe`):** Required on `PATH` (or alongside the executable) for compressed movie/surround formats in **Cinema 5.1**. Uncompressed `.wav` files decode natively in Rust.

### Commands

```powershell
# Run compile checks across all targets
cargo check --all-targets

# Run unit tests
cargo test

# Build optimized release executable
cargo build --release --target x86_64-pc-windows-gnu

# Copy release binary to project root (ensure running instance is closed first)
Stop-Process -Name CenterStageAudio -Force -ErrorAction SilentlyContinue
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
├── README.md                   # Documentation, features, and market comparison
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
│   ├── app_ui.rs               # Studio UI, Channels tab, onboarding, Live meters, EQ & BT fine-tune
│   ├── profile_picker.rs       # Launch speaker layout picker and per-channel bus placement
│   ├── device_setup.rs         # Hardware/A2DP discovery wizard and conflict resolution
│   ├── audio_router.rs         # Real-time WASAPI audio routing, ASRC drift sync & adaptive auto-sync
│   ├── core_audio.rs           # WASAPI enumeration, channel-count inference, BT A2DP/COM helpers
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

- **User-Mode Operation by Default:** CenterStage Audio installs zero kernel drivers and modifies no Windows driver binaries. During BT-first Live loopback sync, it switches the default Windows playback device using Windows' standard user-mode `IPolicyConfigWin7` COM interface and restores your original speaker automatically when playback pauses, stops, or exits.
- **Bluetooth Multi-Stream Behavior:** Many laptop Bluetooth adapters limit simultaneous active classic A2DP connections (typically 1 to 2 concurrent speakers). Live loopback automatically promotes your slowest full-range Bluetooth speaker to Windows Default while delaying faster speakers/earbuds inside CenterStage, or you can enable the optional **Virtual Master Output Bridge** with a signed virtual cable (e.g. VB-Audio Virtual Cable) when routing multiple independent Bluetooth receivers together.

---

## License

Licensed under the **MIT License**. See [LICENSE](LICENSE) for full terms.
