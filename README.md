<div align="center">
  <img src="assets/claudemonitor-hero.png" alt="ClaudeMonitor — Claude and Codex usage limits in the Windows taskbar" width="900" />
  <p>
    <a href="https://github.com/kelpikz/ClaudeMonitor/releases/latest">Download for Windows</a>
    ·
    <a href="#installation-windows">Installation</a>
    ·
    <a href="https://github.com/kelpikz/ClaudeMonitor/issues">Report an issue</a>
  </p>
  <p>
    <img src="https://img.shields.io/badge/platform-Windows%2010%2F11-0078D4?logo=windows&logoColor=white" alt="Windows 10/11" />
    <img src="https://img.shields.io/github/license/kelpikz/ClaudeMonitor" alt="MIT license" />
    <img src="https://img.shields.io/badge/tests-335%20passing-2ea043" alt="335 tests passing" />
  </p>
</div>

ClaudeMonitor is a native Windows system-tray app written in Rust that tracks your **Claude**, **OpenAI Codex**, and **Google Gemini** usage limits at a glance. One tray icon covers all providers — colored by the worst state across your limits and showing the `%` remaining on the window that will run out first. Left-click it for a live **Usage Card** with your 5-hour and 7-day limits and a burn-rate forecast, or keep the optional stacked taskbar label visible next to your clock.

<table align="center">
  <tr>
    <td align="center" width="25%"><strong>📦 Portable native exe</strong><br />One statically-linked Rust exe.<br />No installer or runtime required.</td>
    <td align="center" width="25%"><strong>🔐 Uses your CLIs</strong><br />Queries the local Claude Code, Codex<br />and Antigravity CLIs you already signed into.</td>
    <td align="center" width="25%"><strong>📊 Forecasts &amp; history</strong><br />Left-click usage card, burn-rate<br />forecast, history chart &amp; project costs.</td>
    <td align="center" width="25%"><strong>🧪 Tested</strong><br />Automated Rust test suite<br />covering core, I/O, Win32 &amp; UI.</td>
  </tr>
</table>

## Preview

<p align="center">
  <img src="assets/claudemonitor-preview.png" alt="ClaudeMonitor showing usage in the Windows taskbar" width="775" />
</p>

## Features

- **Tray icon with `%` remaining badge:** Colored by the most severe state across enabled providers and windows, showing the remaining percentage on whichever limit will exhaust first.
- **Left-click Usage Card:** Fluent Direct2D flyout anchored to the clicked monitor showing the 5-hour and 7-day limits, reset times, and a burn-rate forecast (`"Empty at ..."` or `"Lasts until reset"`). Choose one of three designs in **Settings…** → **Card**: Slim bars, Numbers, or Boxes. Rest the pointer on the taskbar label to see the same card, or click the label to keep it open. A right click on the label opens the tray menu.
- **Stacked taskbar usage label:** Per-pixel alpha Direct2D/DirectWrite label embedded in the Windows taskbar with automatic sibling-widget avoidance (such as TrafficMonitor) and Explorer-restart recovery.
- **Desktop alerts & quiet hours:** Configurable low-limit thresholds, window-reset alerts, and local quiet hours.
- **Lean CLI auto-refresh:** On by default for each enabled provider — automatically renews expired tokens and wakes idle 5-hour windows with a small CLI request (which counts toward your allowance). For Gemini, the idle wake is off by default because each Antigravity CLI run uses more allowance. Turn either switch off or customize model, effort, and cooldown in **Settings…** → **Providers**, or use **Copy command** and **Run now**.
- **Usage history & per-project breakdown:** 24-hour / 7-day allowance history chart and 30-day per-project session, token, and estimated cost breakdown from local CLI logs (everything stays on your PC).

## Installation (Windows)

ClaudeMonitor is distributed as a portable 64-bit Windows executable for **Windows 10 and Windows 11**. It statically links the Visual C++ runtime and does not require an installer or separate runtime.

1. Install [Claude Code](https://docs.anthropic.com/en/docs/claude-code/overview) (`claude` on `PATH`) and sign in once. ClaudeMonitor queries Claude Code directly through its local CLI protocol; it never asks for an API key.
   To track Codex as well, install the [Codex CLI](https://developers.openai.com/codex/cli), run `codex login`, and enable Codex under **Settings…** → **Providers** (Codex tracking is off by default so users without Codex keep a clean green status).
   To track Gemini, install the [Antigravity CLI](https://antigravity.google) (`agy` on `PATH`), run `agy` and sign in once, and enable Gemini under **Settings…** → **Providers** (also off by default). ClaudeMonitor shows the Gemini limits of your Antigravity plan.
2. Download `ClaudeMonitor.exe` from the [latest GitHub release](https://github.com/kelpikz/ClaudeMonitor/releases/latest).
3. Place the executable in a permanent folder, such as `%LOCALAPPDATA%\ClaudeMonitor`, and double-click it.
4. Look for the ClaudeMonitor icon in the Windows notification area. Right-click it, open **Settings…**, and enable **Start with Windows** if you want it to launch automatically at sign-in.

   **Settings…** is a 7-tab Fluent dialog following Windows light/dark mode:
   - **General** — startup, poll interval, amber/red thresholds, and log folder shortcut.
   - **Providers** — Claude, Codex, and Gemini enable switches, auto-refresh (token renewal, idle wake, cooldown, model, effort, Copy command, Run now), usage page links, and 30-day local token/cost totals.
   - **Alerts** — low-limit warning levels, window reset alerts, and quiet hours.
   - **Taskbar** — toggle the taskbar label, inspect its placement status, and drag providers and values to change their order, to hide them, or to show them again.
   - **Card** — design of the usage card (Slim bars, Numbers, or Boxes), with a live picture of each one.
   - **Usage** — 24-hour / 7-day allowance history chart.
   - **Projects** — 30-day per-project token and estimated cost breakdown.

   Settings changes take effect on **OK** or **Apply**; **Cancel** discards pending edits.

On first launch, ClaudeMonitor creates its config file at `%APPDATA%\claudemonitor\config.toml`. Logs are stored at `%APPDATA%\claudemonitor\claudemonitor.log` (rotating, 1 MB × 3 files).

### Updating or uninstalling

To update, quit ClaudeMonitor from the tray menu, replace `ClaudeMonitor.exe` with the newer release, and launch it again. Your settings, history, and logs in `%APPDATA%\claudemonitor` are preserved.

To uninstall, open **Settings…** → **General**, turn off **Start with Windows**, click **OK**, and quit the app. Then delete `ClaudeMonitor.exe` (and optionally `%APPDATA%\claudemonitor`).

If Windows SmartScreen warns about an unsigned release, verify that the executable came from the official GitHub release page (and check its published SHA-256 hash) before choosing **More info** → **Run anyway**.

## Development

Requires **Rust 1.95+** (`x86_64-pc-windows-msvc` target) and Visual Studio 2022 Build Tools with the Windows 10/11 SDK (`rc.exe` and `winsqlite3.lib`). Use `rust\cargo-msvc.cmd` from shells that do not have `vcvars64.bat` loaded on `PATH` (it also enables `+crt-static` so builds have no `VCRUNTIME140.dll` dependency).

| Command | What it does |
| --- | --- |
| `rust\cargo-msvc.cmd test --workspace --manifest-path rust/Cargo.toml -j 3` | Run the full Rust workspace test suite |
| `rust\cargo-msvc.cmd clippy --workspace --all-targets --manifest-path rust/Cargo.toml -- -D warnings` | Run Clippy across all crates and tests |
| `cargo fmt --all --manifest-path rust/Cargo.toml` | Format the Rust workspace |
| `rust\cargo-msvc.cmd build --release --manifest-path rust/Cargo.toml -p claudemonitor-app` | Build `ClaudeMonitor.exe` in release mode |
| `ClaudeMonitor.exe poll` | Fetch all providers once via CLI protocols, print JSON, and exit |

Logs are written to `%APPDATA%\claudemonitor\claudemonitor.log`. Set `RUST_LOG` (for example `RUST_LOG=warn,claudemonitor_app=debug`) to override the default `INFO` level.

## License & Attribution

ClaudeMonitor is licensed under the [MIT License](LICENSE).
The Settings window UI is built with [Slint](https://slint.dev) under the Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0.

<p>
  <a href="https://slint.dev">
    <img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="160" />
  </a>
</p>
