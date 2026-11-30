<div align="center">

<img src="assets/brand/navalia-1024.png" width="110" alt="Navalia icon" />

# Navalia

A macOS-inspired dock with an optional menu bar for Windows 10 and 11.

<img src="https://img.shields.io/badge/Stack-Rust%20%2B%20Tauri-38bdf8?style=flat-square" alt="Stack: Rust and Tauri" />
<img src="https://img.shields.io/badge/version-0.2.6-2b2d34?style=flat-square" alt="Source version: 0.2.6" />
<img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-2b2d34?style=flat-square" alt="Platform: Windows 10 and 11 x64" />
<img src="https://img.shields.io/github/last-commit/projectGloria/Navalia?style=flat-square&amp;color=38bdf8" alt="Last commit" />

<br /><br />

<img src="assets/banner.svg" alt="Navalia banner" width="100%" />

<br /><br />

[Features](#features) • [Screenshots](#screenshots) • [How it works](#how-it-works) • [Installation](#installation) • [Usage](#usage) • [Configuration](#configuration) • [Troubleshooting](#troubleshooting)

</div>

## About

Navalia hides the Windows taskbar and draws its own dock and optional menu bar using Rust, Win32, Direct2D, and Windows composition. A separate Tauri 2 Settings app uses React and the Microsoft Edge WebView2 Runtime. Settings changes apply while the dock is running, and a watchdog restores the Windows taskbar if the dock exits unexpectedly.

## Features

- **Dock layout.** Place the dock on the bottom, left, or right edge. Adjust icon size, spacing, and hover magnification, or turn on edge auto-hide.
- **App and file shortcuts.** Pin and reorder apps, group pinned apps, open Windows jump lists, and drag files onto apps, Downloads, or the Recycle Bin. Add a shortcuts folder to browse its contents from the dock.
- **Window controls.** Switch to a running app or click the active app to minimize it. Use the Genie animation for minimize and restore, and optionally give minimized windows their own live thumbnails.
- **Menu bar.** Show the clock, network, volume, and battery along the bottom of the primary display. Enable media controls, CPU and memory usage, network speed, or battery levels for compatible mice and headsets.
- **AI Tools widget.** Show available plan usage for Claude Code, Codex, Antigravity, Gemini CLI, OpenCode Go, and Z.ai GLM. Choose providers, the refresh interval, and whether to show only running clients.
- **Appearance.** Follow Windows or choose a light, dark, or glass theme. Set a separate menu bar theme, browse wallpaper previews, and choose from six pixel-art mascots.

## Screenshots

<p align="center">
  <img src="assets/screenshots/screenshot-settings.png" alt="Navalia Settings Dock page with position, size, spacing, and magnification controls" width="720" />
  <br />
  <em>The Dock page in Navalia Settings.</em>
</p>

## How it works

```mermaid
flowchart LR
    A["Start Navalia"] --> B["Load preferences and start the taskbar watchdog"]
    B --> C["Track Windows apps and render the dock"]
    D["Change a preference in Settings"] --> E["Save config.json and notify the dock"]
    E --> F["Reload preferences"]
    F --> C
    C --> G{"Menu bar enabled?"}
    G -- "Yes" --> H["Render the menu bar and enabled widgets"]
    G -- "No" --> I["Continue with the dock alone"]
    C -- "On exit" --> J["Restore the Windows taskbar"]
```

## Installation

### Windows installer

Run the x64 installer, then open **Navalia** from the Start menu. The installer runs per user. Settings requires the Microsoft Edge WebView2 Runtime. [Download Navalia 0.2.6](https://github.com/projectGloria/Navalia/releases/download/v0.2.6/Navalia_0.2.6_x64-setup.exe) · [Latest release](https://github.com/projectGloria/Navalia/releases/latest)

### Run from source

Use Windows with the Rust MSVC toolchain, Visual Studio C++ Build Tools, and WebView2. The Settings CI uses Node.js 24 and pnpm 11.

Run the dock from the repository root:

```powershell
cargo run -p navalia
```

Keep it running and start Settings from a second terminal:

```powershell
pnpm --dir apps/settings install --frozen-lockfile
pnpm --dir apps/settings tauri dev
```

For workspace checks, build the Settings frontend before running Cargo. The Tauri crate embeds `apps/settings/dist`.

```powershell
pnpm --dir apps/settings test
pnpm --dir apps/settings build
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

## Usage

- Right-click an empty area of the dock and choose **Navalia Settings…**. Open **Dock** to change position, icon size, magnification, or auto-hide. Open **Menu bar** to choose which controls are shown.
- To keep a running app in the dock, right-click it and choose **Keep in Dock**. To group pinned apps, drag one onto another. Click the group to open it.
- Open **Windows** to adjust the **Genie effect** or enable **Show minimized windows**. Open **System** to turn on **Open Navalia at login**.
- Choose **Quit Navalia** from the dock context menu to close the dock and return to the Windows taskbar.

## Configuration

Navalia stores its preferences in `%APPDATA%\Navalia\config.json`. Settings and the dock share the same file. The defaults are defined in [navalia-config](crates/navalia-config/src/lib.rs).

| Setting | Default |
| --- | --- |
| Dock position | Bottom |
| Icon and magnified size | 48 px and 77 px |
| Genie effect | On, with Fast speed |
| Separate minimized-window thumbnails | Off |
| Menu bar | On |
| Appearance and language | Follow Windows |

**System** controls automatic GitHub update checks and installation. **AI Tools** can use existing local sign-in sessions to request plan usage from the selected providers or their local services. Navalia does not save those credentials. Wallpaper previews are bundled, and full-size wallpapers download from GitHub when selected. Navalia checks their size and SHA-256 before use.

## Troubleshooting

- **The Windows taskbar is still hidden.** Run `.\navalia.exe --restore` from the installed app directory in PowerShell, or `cargo run -p navalia -- --restore` from the repository root. This closes the dock and restores the taskbar.
- **The Genie animation is absent.** Enable **Genie effect** in Navalia’s **Windows** page and **Animation effects** in Windows. Navalia follows the system animation preference.
- **Glass looks solid.** On Windows 11, check Windows transparency effects and Energy Saver. Windows 10 uses solid surfaces for the glass themes.
- **The local Settings build cannot find its frontend.** Run `pnpm --dir apps/settings build` before building or testing the Rust workspace.
- **The dock fails to start.** Check `%LOCALAPPDATA%\Navalia\navalia.log` for startup and rendering errors.
