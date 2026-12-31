# RigBuilder

A standalone **macOS, Windows 10/11 & Linux** guitar multi-effects rig host built with a **Rust** real-time audio core, **Neural Amp Modeler (NAM)** & **IR** loaders, **AU / VST3 / LV2** plugin hosting, a **Tauri v2** desktop UI, and an embedded **LAN web server** for iPad/phone remote control and cross-platform rig sync.

## About This Project

RigBuilder was built primarily for myself. After years of using hardware floor units and computer software for playing guitar, it represents my vision of what I want in my own standalone multi-effects guitar processor. It is a little complex, some things could certainly be laid out better, and it will continue to change as I test and use it at home and live.

Issues and Pull Requests are currently closed—I may open up the Discussions area later, but I'm sorry I don't have the time to respond to issues or pull requests right now. I'm sharing RigBuilder under the MIT License primarily for anyone who wants to give it a try, learn more about building real-time audio code in Rust, or fork it to mold it into your own custom rig builder.

## Screenshots

| Advanced Editor & NAM Signal Chain | Space Convolution Reverb (IR & EQ Visualizers) |
| :---: | :---: |
| ![RigBuilder Advanced Editor](docs/screenshots/editor-advanced.png) | ![RigBuilder Space Convolution Reverb](docs/screenshots/space-convolution.png) |
| **Basic UI & Tape Echo** | **Stage Performance Mode (`/perform`)** |
| ![RigBuilder Basic UI](docs/screenshots/editor-basic.png) | ![RigBuilder Performance Mode](docs/screenshots/performance-mode.png) |
| **Global 4-Band Parametric EQ (RTA & Q Handles)** | **Per-Slot EQ, Input/Output Gain & Block Mix** |
| ![RigBuilder Global EQ](docs/screenshots/global-eq.png) | ![RigBuilder Slot EQ](docs/screenshots/slot-eq.png) |

## Highlights

- **Real-Time Rust Audio Engine (`rig-dsp` + `rig-audio`)**
  - Lock-free 12-slot signal chain supporting **Straight** and placeable **Signal Splitter / Signal Mixer** parallel paths (with drag-and-drop insertion between blocks and touch/right-click `+Before` / `+After`).
  - Zero allocations on the audio callback thread, `x86_64` `FTZ | DAZ` denormal protection, 5 ms click-free bypass & rig crossfades, input noise gate, dedicated per-slot EQ / Input & Output Gain / Block Mix / Phase modal, Unity Match, 4-band Global Parametric EQ with RTA & Q handles, stereo L/R gain-staging meters (with toggleable meters-off mode), and soft-clip output guard.
  - **Direct ALSA full-duplex backend on Linux** (`SCHED_FIFO`, `mlockall MCL_ONFAULT`, WirePlumber `ReserveDevice1` handoff, atomic xrun recovery — ~5.3 ms round-trip at `2×128 @ 48 kHz`), **CoreAudio** on macOS, and **ASIO & WASAPI** (`THREAD_PRIORITY_TIME_CRITICAL`) on Windows 10/11 via `cpal`.
  - **14 Built-In Rust DSP Blocks**:
    - **Tube Amp / NAM** (`.nam` neural amp/pedal capture player)
    - **IR Cab Loader** (partitioned FFT `.wav` speaker cabinet IR loader)
    - **Space Convolution Reverb** (2-stage amortized partitioned stereo FFT convolver with `.wav`, `.aif`/`.aiff`, and `.sdir` loading, 7 built-in spaces including *Another World*, +1 octave **Shimmer**, stereo wet **Mod & Mod Rate**, Low/High Cut & Shelf EQ with live IR/EQ visualizers, and **Trails** spillover on bypass)
    - **Tape Echo** (unity-dry Mix taper, dual-band **Wow & Flutter** with 4-point cubic Hermite interpolation, warm tape saturation, Mono/Wide/Ping-Pong spread, **Trails** spillover, and **Tempo Sync** across 19 musical note fractions `1/1` through `1/64 triplet`)
    - **Looper** (up to **10-minute** stereo real-time looper droppable into any slot with **Record**, **Dub**, **Play**, **Stop**, **Clear**, **Loop Mix** level, click-free seam crossfades, live progress/overdub counter, and per-button MIDI Learn)
    - **Signal Splitter**, **Signal Mixer**, **Optical Comp**, **Tube Screamer**, **Clean Boost**, **Tone Shaper EQ**, **Dimension Chorus**, **Freeverb**, and **Volume Pedal**
  - Built-in **Chromatic YIN Tuner** and **Consolidated Local Capture Library** (`<data_dir>/{nam,irs,reverbs}`).

- **AU, VST3 & LV2 Plugin Hosting (`rig-plugins` + `rig-scan`)**
  - Crash-isolated out-of-process scanner (`rig-scan`) for macOS AU/VST3, Linux native & `yabridge` VST3 (`~/.vst3`, `/usr/lib/vst3`, `<data_dir>/plugins/vst3`), and dynamic `liblilv-0` LV2 plugins (`~/.lv2`, `/usr/lib/lv2`, `<data_dir>/plugins/lv2`).
  - Lock-free VST3 GUI controller & push-based parameter sync (`Open Plugin UI` works on macOS Cocoa and Linux X11/XWayland without contending with the RT audio thread; macOS AU/VST3 instantiation is marshaled onto the AppKit main thread).
  - Full plugin state persistence (base64 AU/VST3 chunks and LV2 port states inside `.rig.json`), global **Block Presets**, custom per-slot **Labels, Icons & Accent Colors**, cross-rig Copy/Paste, and factory preset switching.

- **Editor, Basic/Advanced UI, MIDI & Stage Performance Mode (`ui/`)**
  - **Basic** and **Advanced** UI modes with independently customizable visibility profiles (plus **Dark**, **High-Contrast Stage**, and **Sunlight Outdoor** themes).
  - **Autosaved Rig Drafts** (`drafts/<rig_id>.draft.json`) with unsaved-changes guard (`Save / Keep Draft / Discard`), 50-step coalescing **Undo / Redo** (`⌘Z` / `⇧⌘Z`), 1-click **A/B Compare**, **DI Loop** recording/auditioning, and **Cross-Platform LAN Sync & Backup** with automatic UDP peer discovery (`:8788`) and plugin substitution rules.
  - **MIDI Control**: Up to **16 Footswitches** & **2 Expression Pedals** (with Auto-Engage), 1-click slot corner MIDI Learn (`M`), direct MIDI CC `>0` = ON / `0` = OFF stomp mapping, MIDI Tuner show/hide sync, **MIDI CC 4-Tap Tempo** with live **Beat-Pulse LED**, and PC auto-recall.
  - **Performance Mode (`/perform`)** with giant rig readout, prev/next stepping (`←`/`→`), LED-bar Stomp/Scene pads, tap tempo button, full-screen Tuner (`T`), and scannable **LAN QR code** for iPad/phone control over Wi-Fi.
  - **Smart Desktop Startup**: When launching `rigbuilder-app` while a background `rig-server` (e.g. `systemd --user`) is already running, a startup dialog lets you **Connect to Existing Server** (zero audio interruption) or **Start New Server**.

## Install on macOS (Apple Silicon & Intel)

Pre-built **Universal (`arm64` + `x86_64`)** macOS builds are published on [GitHub Releases](https://github.com/supplanter64/RigBuilder/releases/latest). On first launch, RigBuilder automatically seeds bundled starter `.nam` captures, a speaker cabinet IR (`.wav`), a convolution reverb impulse (`.wav`), and ready-to-play guitar DI loops (`di/*.wav`) into `~/Library/Application Support/RigBuilder/` (never overwriting your own files) and wires them into two starter rigs.

### Option A — Homebrew Cask (Recommended)

```sh
brew install --cask supplanter64/tap/rigbuilder
```

The Homebrew cask downloads the Universal DMG and clears macOS Gatekeeper quarantine automatically after installation.

### Option B — Direct Universal DMG Download

1. Download `RigBuilder_<version>_universal.dmg` from [GitHub Releases](https://github.com/supplanter64/RigBuilder/releases/latest).
2. Open the DMG and drag **RigBuilder.app** into `/Applications` (or `~/Applications`).
3. Because RigBuilder is ad-hoc signed rather than notarized with a paid Apple Developer subscription, run this once in Terminal before first launch so macOS Gatekeeper does not quarantine the app:

```sh
xattr -cr /Applications/RigBuilder.app
```

*(If you dragged it to `~/Applications`, run `xattr -cr ~/Applications/RigBuilder.app` instead.)*

## Build from Source (macOS)

### Prerequisites
- Rust toolchain (pinned via `rust-toolchain.toml`)
- Node.js 20+ & npm
- Xcode Command Line Tools (`xcode-select --install`) and CMake (for building `vendor/rack` VST3 support)

### 1. Run the Tauri Desktop App (Recommended — supports native AU/VST3 plugin UI windows)

```sh
npm --prefix ui install
cargo build --bin rig-scan
npm --prefix ui exec tauri -- dev
```

Or build a standalone macOS `.app` bundle:

```sh
./ui/node_modules/.bin/tauri build --bundles app
```

### 2. Run as a Standalone Web Server (Browser / iPad / Headless)

```sh
npm --prefix ui run build
cargo build --release --bin rig-scan --bin rig-server
./target/release/rig-server
# Open http://localhost:8787 (Editor) or http://localhost:8787/perform (Performance Mode)
```

### 3. Run Automated Tests

```sh
cargo test --workspace
```

## Windows 10 / 11 Setup (x86_64 & ARM64)

RigBuilder runs natively on **Windows 10 (1809+)** and **Windows 11** with a built-in, zero-SDK **synchronous full-duplex ASIO 2.3** engine (`~2.7–5.3 ms` round-trip at `64–128` samples) plus **WASAPI** fallback, crash-isolated **VST3** scanning (`C:\Program Files\Common Files\VST3`, `%LOCALAPPDATA%\Programs\Common\VST3`, and `%APPDATA%\RigBuilder\plugins\vst3`), MIDI via WinMM, and Edge WebView2 (auto-bootstrapped on Windows 10 if not yet installed).

### Install via Pre-Built Installer

Download `RigBuilder_<version>_x64-setup.exe` (NSIS per-user installer), `RigBuilder_<version>_windows_x86_64_server.zip`, or `RigBuilder_<version>_windows_arm64.zip` from [GitHub Releases](https://github.com/supplanter64/RigBuilder/releases/latest) (x64 builds are published automatically by `.github/workflows/build-windows.yml`).

- **Audio Interface (Recommended: ASIO)**: Choose your interface's **`ASIO: <Driver Name>`** entry in **Audio Settings** (discovered automatically from `HKLM\SOFTWARE\ASIO`) for single-callback full-duplex low latency, or fall back to standard **WASAPI** devices.
- **LAN Remote Firewall**: When prompted by Windows Defender Firewall on first launch, allow RigBuilder on **Private networks** (TCP `8787` for the Web UI/sync and UDP `8788` for LAN peer discovery).

### Build from Source on Windows 10 / 11

#### Prerequisites
- [Rust toolchain](https://rustup.rs) (MSVC target `x86_64-pc-windows-msvc` or `aarch64-pc-windows-msvc`, pinned via `rust-toolchain.toml`)
- Visual Studio Build Tools (C++ Desktop workload) & CMake
- Node.js 20+ & npm (no external ASIO SDK or LLVM required — native ASIO 2.3 support is built in)

```powershell
npm --prefix ui install
npm --prefix ui run build
cargo build --release --bin rig-scan
Copy-Item -Force target\release\rig-scan.exe src-tauri\binaries\rig-scan-x86_64-pc-windows-msvc.exe
# Build desktop NSIS installer (includes built-in native ASIO + WASAPI):
.\ui\node_modules\.bin\tauri.cmd build --bundles nsis
```

## Linux Setup (Ubuntu Studio 26.04 LTS & CachyOS / Arch)

RigBuilder runs as either a **headless `systemd --user` server** (`rigbuilder-server.service`, controlled from any browser/iPad) or a **native KDE/Wayland/X11 desktop app** (`rigbuilder-app`).

### Cross-Compile & Deploy from macOS

Build x86_64 Linux binaries inside Docker (reuses the cached `rigbuilder-ubuntu26-desktop` builder image unless `--rebuild-image` is passed) and deploy over SSH/rsync:

```sh
./scripts/deploy-linux.sh user@your-linux-host.local
# Optional flags: --server-only, --no-deploy, --rebuild-image
```

The Ubuntu 26.04 binaries run cleanly on **Ubuntu Studio 26.04 LTS** and rolling **CachyOS / Arch** (`glibc >= 2.43`). On Ubuntu desktop systems, install `libwebkit2gtk-4.1-0` if using the native desktop window (`rigbuilder-app`).

### 1. Real-Time Audio & Direct ALSA

For glitch-free `2×128 @ 48 kHz` (`~5.3 ms` round-trip), choose **`Direct ALSA: <Your Interface> [hw:...,0]`** in RigBuilder's Audio settings. RigBuilder automatically asks WirePlumber to release the card (`ReserveDevice1`), promotes its duplex thread to `SCHED_FIFO (rtprio=85)`, and locks active pages with `mlockall(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT)`.

- **Ubuntu Studio 26.04**: Real-time limits (`rtprio=95`, `memlock=unlimited`) and `audio` group membership are configured out of the box.
- **CachyOS / Arch**: Install and enable `realtime-privileges` and add your user to the `realtime` and `audio` groups (`sudo pacman -S --needed realtime-privileges && sudo usermod -aG realtime,audio $USER`, then log out/in).
- **Exclusive hardware conflicts**: Stop any other exclusive ALSA host before starting `rigbuilder-server.service`.

### 2. Firewall Ports (LAN Remote & Automatic Sync Discovery)

On distros with `ufw` enabled by default (Ubuntu Studio, CachyOS), open TCP `8787` (Web UI, iPad remote, rig sync) and UDP `8788` (automatic LAN peer discovery):

```sh
sudo ufw allow 8787/tcp
sudo ufw allow 8788/udp
```

### 3. LV2 Plugins

RigBuilder dynamically loads `liblilv-0` at runtime when present — no compile-time dependency required:

- **Ubuntu / Ubuntu Studio**: `sudo apt install liblilv-0-0` (Ubuntu Studio ships with hundreds of LV2 plugins pre-installed)
- **CachyOS / Arch**: `sudo pacman -S --needed lilv guitarix`
- **macOS (optional)**: `brew install lilv`

Scanned paths: `~/.lv2`, `/usr/lib/lv2`, `/usr/local/lib/lv2`, and `<data_dir>/plugins/lv2`.

### 4. Windows VST3 Plugins via `yabridge` (Optional)

RigBuilder hosts native Linux VST3s (`~/.vst3`, `/usr/lib/vst3`) and bridged Windows VST3s via **yabridge**:

```sh
# On Arch / CachyOS:
sudo pacman -S --needed yabridge yabridgectl
yabridgectl add "$HOME/.wine/drive_c/Program Files/Common Files/VST3"
yabridgectl sync
```

To share a single `yabridge-host.exe` process across plugins, create `yabridge.toml` in `~/.vst3/yabridge/yabridge.toml`:

```toml
["*"]
group = "rigbuilder"
```

### 5. Safe Headless Reboot & Power Off (Linux Only)

On Linux hosts (Raspberry Pi OS, Ubuntu Studio, CachyOS), RigBuilder exposes **↻ Reboot Host** and **⏻ Power Off** controls in the Settings menu, Audio Settings modal, and Performance Mode (`⏻` button) — hidden on macOS and Windows. Before shutting down, RigBuilder flushes pending drafts, stops audio, and runs `sync` to protect the SD card / SSD.

- **Raspberry Pi OS**: Works out of the box via passwordless `sudo`.
- **Ubuntu Studio / Headless Mini PCs (without passwordless sudo)**: Allow `systemctl reboot` / `systemctl poweroff` cleanly via a single sudoers drop-in:
  ```sh
  echo "$USER ALL=(root) NOPASSWD: /usr/bin/systemctl poweroff, /usr/bin/systemctl reboot" | sudo tee /etc/sudoers.d/rigbuilder-power && sudo chmod 440 /etc/sudoers.d/rigbuilder-power
  ```

### 6. Standalone Wi-Fi Hotspot (Offline Gig Fallback, Linux Only)

On Linux hosts with NetworkManager (`nmcli`) and AP-capable Wi-Fi hardware, open **Live → Hotspot…** (or **⚙ Menu → Standalone Wi-Fi…**) to enable automatic offline Wi-Fi fallback:

- **Strict fallback guard**: Stays completely off while connected to your normal Wi-Fi (uses `connection.autoconnect no` so home/studio Wi-Fi always connects first on boot). Only activates after the configured wait delay (`10–60s`, default `20s`) with no Wi-Fi connected.
- **Stage access**: Broadcasts your chosen SSID & WPA2 password (default `RigBuilder` / `rigbuilder`) on `10.42.0.1`, updates LAN/Perform QR codes to `http://10.42.0.1:8787`, displays a **`📡 AP`** badge on the top bar, and provides a scannable `WIFI:` Join QR for iPads/phones.
- **Test Hotspot (3 min)**: Click **📡 Test Hotspot (3 min)** inside the dialog to test your AP at home without unplugging your router — RigBuilder broadcasts the hotspot immediately and automatically reverts to your regular Wi-Fi after 3 minutes (or sooner if you click **Stop Hotspot & Retry Wi-Fi**).
- **Return to Wi-Fi**: Click **Stop Hotspot & Retry Wi-Fi** (or disable the toggle) to tear down the AP cleanly and reconnect to saved Wi-Fi networks.

## Workspace Structure

```text
RigBuilder/
├── Cargo.toml                  # Rust workspace root
├── LICENSE                     # MIT License
├── rust-toolchain.toml         # Pinned Rust toolchain
├── assets/starter/             # Bundled first-launch starter NAM captures, cab IRs, reverb IRs & DI loops
├── scripts/deploy-linux.sh     # Docker cross-compile & SSH/rsync Linux x86_64 deploy script
├── scripts/deploy-pi.sh        # Native Raspberry Pi (aarch64) incremental build & deploy script
├── scripts/release-macos.sh    # One-command macOS Universal DMG, GitHub Release & Homebrew tap script
├── crates/
│   ├── rig-core/               # Rig/Setlist/Scene/MIDI/UI-profile model, Undo/Redo, drafts, JSON storage
│   ├── rig-dsp/                # Lock-free DSP graph, Tuner, Global EQ, NAM, IR Cab, OTA Compressor, Freeverb, Space Convolution, Tape Echo, Looper
│   ├── rig-plugins/            # AU, VST3 (rack) & LV2 (liblilv) host + crash-isolated rig-scan binary
│   ├── rig-audio/              # Direct ALSA duplex (Linux) + CoreAudio/PipeWire (cpal) + MIDI (midir)
│   └── rig-server/             # Embedded Axum HTTP/WS server, LAN QR, cross-platform sync & UDP peer discovery
├── src-tauri/                  # Tauri v2 desktop shell, startup server chooser & main-thread plugin GUI bridge
└── ui/                         # Vite + TypeScript Editor (/) & Performance Mode (/perform)
```

## Keyboard Shortcuts

- `←` / `→`: Previous / Next Rig
- `T`: Toggle full-screen Chromatic Tuner
- `⌘S` / `Ctrl+S`: Save active rig
- `⌘Z` / `⇧⌘Z` (or `Ctrl+Z` / `Ctrl+Shift+Z`): Undo / Redo (Editor)
- `⌘C` / `⌘V` / `⇧⌘V` / `⌘D`: Copy / Paste / Paste After / Duplicate selected slot
- `1`–`6`: Trigger Footswitch / Scene pads (Performance Mode)
- `Shift + Drag` on knobs: Fine parameter adjustment · `Double-click`: Reset to default

## Credits

- **supplanter64** — Architect, Engineer, and UX Designer

## License & Third-Party Notices

- RigBuilder's original source code is licensed under the **MIT License** — see [LICENSE](LICENSE).
- **VST3 Hosting (`vendor/rack`)**: Built on `rack` (MIT / Apache-2.0). When built on desktop platforms with VST3 support enabled, `vendor/rack/build.rs` fetches the **Steinberg VST3 SDK** at build time, which is dual-licensed by Steinberg under **GPLv3** or the **Proprietary Steinberg VST3 License**. If you redistribute pre-compiled binaries built with VST3 support, you must comply with one of those two Steinberg license options.
- **LV2 Hosting**: Dynamically loads `liblilv-0` (ISC License) at runtime if present on the host system.
- **Built-in Freeverb & OTA Compressor**: Based on Jezar at Dreampoint's public-domain Freeverb algorithm and the MIT-licensed STK / TooB Freeverb and TooB OTA Compressor circuit models (`rerdavies/ToobAmp`).
- **Third-Party Trademarks**: Audio plugin format and platform names referenced for technical compatibility (such as Audio Units, VST3, LV2, and Neural Amp Modeler) belong to their respective owners; no affiliation or endorsement is implied.
