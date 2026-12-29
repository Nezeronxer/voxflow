# VoxFlow 3.0 app

Tauri 2 + React 19 desktop app for macOS ARM64, Windows x64 and Linux x64. Product,
installation and license details live in the repository-root
[README](../README.md).

## Local frontend QA

```bash
npm ci
npm test
npm run build
npm audit --audit-level=high
```

The browser build contains a deterministic local demo bridge for visual and
interaction QA. Native Tauri builds continue to use the Rust command/event
bridge; no demo data is selected in that runtime.

## Rust QA

From the repository root:

```bash
cargo fmt --manifest-path voxflow/src-tauri/Cargo.toml --all -- --check
cargo clippy --locked --manifest-path voxflow/src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path voxflow/src-tauri/Cargo.toml --lib
python3 script/check_versions.py --tag v3.0.6
```

## Packaging

Do not publish a binary from plain `cargo build --release`: use the Tauri build
so the compiled frontend is embedded and the correct platform config is merged.
Runtime resources are intentionally ignored in Git and must come from the
checksum-verified release scripts/workflows.

From the repository root, run `installer\build-motion.cmd` before compiling
`installer\VoxFlow.iss` with Inno Setup 6.7.1. The x86 DirectComposition helper
runs inside Setup only. It synchronizes the file icon and progress bar with the desktop
compositor. Setup retains the progress-driven fallback if no compatible device is available.
The Windows workflow tests both this helper and the installer lifecycle.

- Tag release orchestrator: `.github/workflows/release.yml`
- Windows reusable/manual artifact builder: `.github/workflows/build-installer.yml`
- macOS ARM64 reusable/manual artifact builder: `.github/workflows/release-macos-arm64.yml`
- Linux x64 reusable/manual artifact builder (deb, rpm, AppImage, Arch): `.github/workflows/release-linux.yml`
- Cross-platform PR gate: `.github/workflows/ci.yml`

The platform builders never publish a release independently. The tag
orchestrator verifies all artifact sets and their checksums in a draft, then
publishes the shared GitHub Release only after the complete set is present.

Windows uses the existing per-user Inno installer after `tauri build
--no-bundle`. macOS produces a thin ARM64 app/DMG with the checksum-pinned
Silero VAD resource. With no Apple secrets it is completely ad-hoc sealed and
strict-verified. With a Developer ID certificate plus one complete Apple ID or
App Store Connect notarization credential set, the same workflow produces and
verifies Developer ID signed, notarized, and stapled artifacts. Partial secret
sets fail instead of silently publishing an untrusted artifact.

## Linux

Linux x64 ships as `.deb`, `.rpm`, `.AppImage` and `.pkg.tar.zst` (Arch/Manjaro). The
packages come from the release page; `deb`/`rpm` pull in webkit2gtk-4.1, GTK 3,
gtk-layer-shell, ALSA and the Ayatana AppIndicator tray library automatically.
ONNX Runtime (GigaAM, Parakeet, Silero VAD) is linked statically by the `ort`
crate, so nothing extra is installed for it. NVIDIA/CUDA acceleration (built-in
AI only) is Windows-only.

Data lives in `~/.local/share/VoxFlow` (`$XDG_DATA_HOME`), autostart is a
`~/.config/autostart/*.desktop` entry written by the Settings toggle. The tray
icon needs an AppIndicator host (GNOME: the "AppIndicator and KStatusNotifierItem
Support" extension).

### Build dependencies

```bash
# Debian / Ubuntu / Mint
sudo apt install build-essential cmake pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev libgtk-layer-shell-dev \
  libayatana-appindicator3-dev librsvg2-dev libasound2-dev libssl-dev libx11-dev \
  libxtst-dev libxi-dev libevdev-dev libwayland-dev patchelf
# Fedora / RHEL
sudo dnf install gcc-c++ cmake pkgconf-pkg-config webkit2gtk4.1-devel gtk3-devel gtk-layer-shell-devel \
  libayatana-appindicator-gtk3-devel librsvg2-devel alsa-lib-devel openssl-devel \
  libX11-devel libXtst-devel libXi-devel libevdev-devel wayland-devel patchelf
# Arch / Manjaro
sudo pacman -S --needed base-devel cmake webkit2gtk-4.1 gtk3 gtk-layer-shell libayatana-appindicator \
  librsvg alsa-lib openssl libx11 libxtst libxi libevdev wayland patchelf
# openSUSE
sudo zypper install gcc-c++ cmake pkg-config webkit2gtk3-devel gtk3-devel gtk-layer-shell-devel \
  libayatana-appindicator3-devel librsvg-devel alsa-devel libopenssl-devel \
  libX11-devel libXtst-devel libXi-devel libevdev-devel wayland-devel patchelf
```

Then `./script/build_linux_runtime.sh` once, and `npx tauri build` in `voxflow/`.

### Optional runtime tools

VoxFlow works without them but loses the feature in brackets. A missing tool
produces an error naming the package for your distribution.

| Tool | Package (apt / dnf / pacman / zypper) | For |
|---|---|---|
| `xprop` | x11-utils / xorg-x11-utils / xorg-xprop / xprop | X11: active window, Ctrl+Shift+V in terminals |
| `pactl` | pulseaudio-utils / pulseaudio-utils / libpulse / pulseaudio-utils | mute system output while dictating (PulseAudio and PipeWire) |
| `hyprctl` | included with Hyprland | Check the original window and paste the finished dictation |
| `wtype` | wtype (all four) | Wayland typing and shortcuts on Sway, Hyprland and river |
| `ydotool` | ydotool (all four) | Wayland text insertion on GNOME and KDE (needs `ydotoold` and access to `/dev/uinput`) |

### X11

XRecord handles the global hotkey. Hold it to talk or double-tap to latch.
After processing, VoxFlow inserts the final text automatically and shows it in the overlay. Turn off «Автоматическая вставка» in Settings to confirm or cancel each insertion.
VoxFlow uses Ctrl+V or, with `xprop` and a recognized terminal, Ctrl+Shift+V.
The final text stays on the clipboard. Press Esc during recording or processing to cancel.

### Wayland

Wayland deliberately forbids global key capture and synthetic input, so:

- **Hotkey.** VoxFlow reads `/dev/input/event*` directly (hold to talk works).
  This needs membership in the `input` group:
  `sudo usermod -aG input $USER`, then log out and in. Without it the app tells
  you so and keeps running. Fallback that needs no permissions: bind a system
  shortcut to a command, a second `voxflow` start only forwards the command to
  the running instance:
  - `voxflow --toggle` starts/stops dictation (any desktop environment);
  - `voxflow --start` and `voxflow --stop` for compositors with press and
    release bindings (Hyprland `bind` + `bindr`, Sway `bindsym` +
    `--release`) give hold to talk;
  - `voxflow --cancel` aborts a dictation.
  For an AppImage use `/path/to/VoxFlow.AppImage --toggle`. The XDG
  GlobalShortcuts portal is not used.
- **Automatic paste.** Only the final text appears in the field and overlay.
  If the AI service fails or its response fails validation, VoxFlow inserts the
  result of local formatting and dictionary corrections and displays a short notice.
- **Hyprland.** For clipboard paste, VoxFlow uses `hyprctl` to check the active
  process and window before sending Ctrl+V or Ctrl+Shift+V to a recognized terminal.
  If focus has moved to another window, the processed text stays on the clipboard
  for manual paste. The check cannot distinguish fields inside the same window.
- **Other Wayland sessions.** Install `wtype` on Sway or river, or `ydotool` on
  GNOME or KDE. Window and terminal detection may be unavailable. Keep the target field
  focused until insertion finishes. Single-line dictation can also use the `type` method.
- **Overlay.** On compositors with layer-shell support, the overlay stays above
  other windows without taking keyboard focus. Drag its edge to reposition it.
  On X11 and GNOME, positioning depends on the window manager.

### Updates

To verify and install the Arch package from the release directory containing the
package and its matching `SHA256SUMS-linux.txt`, run:

```sh
grep -E '^[0-9a-f]{64}  VoxFlow-3\.0\.2-linux-x64\.pkg\.tar\.zst$' SHA256SUMS-linux.txt | sha256sum --check - &&
  sudo pacman -U ./VoxFlow-3.0.6-linux-x64.pkg.tar.zst
```

The AppImage replaces itself with the verified release asset
(`VoxFlow-<version>-linux-x64.AppImage`) and restarts. On Arch, the updater verifies the pacman package and runs `pacman -U` through polkit. For `deb`/`rpm` the
Settings button opens the release page: install the new package with `apt`,
`dnf` or `zypper`.

## Recognition routes

- In automatic model selection, GigaAM v3 handles Russian and Parakeet TDT v3 handles English.
- Users can select one of the 20 additional recognizers in [the catalog](src/asr-catalog.json). Each entry declares its supported languages.
- The optional final recognizer uses transcribe.cpp 0.6.0 (requires CMake and a C++ compiler).
  Windows and Linux x64 load the matching ggml CPU module at runtime. On Linux keep
  the ASR libraries in resources/asr-linux beside the executable during development.
  A packaged Linux install uses /usr/lib/VoxFlow/resources/asr-linux. On Windows the
  transcribe and ggml DLLs ship beside voxflow.exe. macOS ARM64 links statically.
  The fast models still prepare the local preview. Downloadable GGUF entries are pinned
  to the [Handy catalog](https://github.com/cjpais/Handy/blob/main/src-tauri/src/catalog/catalog.json)
  and GGML weights to [whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp).
  File hashes, licenses and revisions are in src/asr-catalog.json. Weights are separate downloads.
  Select a compatible language explicitly for Canary 1B v2.
- Cloud STT/rewrite: optional BYOK; local fallback preserves the selected local
  router.

### Проверка распознавания в 3.0

Для проверки капсулы и вставки на Windows, macOS и Linux запустите CI вручную
на нужной ветке. Тесты используют отдельный каталог, две синтетические фразы на русском
и [английский образец whisper.cpp](https://github.com/ggml-org/whisper.cpp/blob/master/samples/jfk.wav).
Они проверяют распознавание, отсутствие черновиков, прокрутку, однократную автоматическую вставку и совпадение текста в поле и плашке.

Для сравнения моделей в Linux и macOS укажите тестовый каталог данных с подкаталогом
`models` и папку WAV с файлами `ru-*.wav` и `en-*.wav`. Команда выполняется из `voxflow/src-tauri`.

```sh
VOXFLOW_TEST_DATA_DIR=/path/to/test-profile VOXFLOW_ASR_TEST=/path/to/wav \
  cargo test --locked --lib catalog_wav -- --ignored --nocapture
```

Фильтр `VOXFLOW_ASR_MODEL` ограничивает тест одним идентификатором модели.
Команда выводит распознанные фразы в терминал. Используйте открытые тестовые записи.
Индикатор в приложении использует данные Handy для семейства модели на FLEURS.
Пять, четыре, три и две полоски соответствуют ошибке не более 4,5 %, 6 %, 8 % и 12 %.
При большей ошибке остаётся одна полоска. В авторежиме учитывается худшая из доступных оценок.
