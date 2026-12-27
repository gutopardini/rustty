<div align="center">

<img src="assets/brand/rustty-lockup.svg?v=5" alt="Rustty" width="280">

A performance-focused CLI for LLMs on **Linux** and **macOS (Apple Silicon)**. Written in Rust, drawn on the GPU (Vulkan / Metal), with the NPU on the roadmap.

<img src="docs/rustty-glass.png?v=5" alt="Rustty in Glass mode" width="820">

</div>

Rustty is a native terminal for Linux and Apple Silicon Macs, built for the model CLIs that stay open all day: Claude, Codex, Kiro, Antigravity, Cursor, and Grok Build. The cell grid is rendered with Vulkan on Linux and Metal on macOS. Glyphs live in VRAM, the parser stays off the present path, and only the rows that changed are uploaded. On Linux, scrollback is staged in an Intel NPU buffer when the device is present. The next step is to run search on that processor once a compiled command graph is in place.

## Run

Each tab is its own shell. The starting directory is `cwd` in `~/.config/rustty/ui.conf`.

```bash
rustty
```

The gear in the title bar, or `Ctrl+,`, opens font, size, and theme. The choice is stored in the same file.

<div align="center">

<img src="docs/rustty-appearance.png?v=3" alt="Appearance panel with Glass mode on and the Ink style" width="820">

</div>

The same panel turns on **Glass mode**. The window becomes translucent and the desktop behind it is blurred natively: on Linux through the Wayland `ext-background-effect-v1` protocol (GNOME 51 and Plasma 6.7), and on macOS through the native AppKit window backdrop (`NSVisualEffectView`). The bottom tab bar adopts compact, Chrome-inspired tabs on Linux (with concave curves connecting the active tab seamlessly to the terminal) and a flat native-style tab bar on macOS, with subtle dividers, a `+` new-tab button, smooth title overflow fade, and hover tooltips. The shapes are drawn in a shader. Text and explicit colors stay opaque. With Glass mode off, the window is opaque.

With Glass mode on, **Look** in that panel opens the glass controls. `[-]` and `[+]` change the value for the style on screen, and the window follows at once. **Restore default** puts every glass value back. The same values are stored in `ui.conf`. A pair there is the dark theme, then the light theme.

`TERM` is `xterm-256color`. `TERM_PROGRAM` is `rustty-kitty`, so Codex can see that Kitty graphics are available and draw `/pets` in the session.

## The screen

The window is a grid of cells, not a texture of the whole frame. A dirty row is the unit of upload. Box drawing and Nerd Font symbols are rasterized to meet the cell edge, so prompts stay aligned. Images from the Kitty graphics protocol, including Codex pets, are composited on the GPU with the alpha of the PNG.

<div align="center">

<img src="docs/rustty-agents.png?v=3" alt="Tabs for Claude, Codex, Antigravity, and Cursor Agent" width="820">

</div>

While Claude, Codex, Kiro, Antigravity, Cursor, or Grok Build is in the foreground, the tab shows that icon. Otherwise it shows Rustty. The unified `grok`, `agent`, and `cursor-agent` binary uses the Grok mark. An older Cursor CLI install still uses the cube. The title bar mirrors the active tab's icon and title.

## Tab activity & notifications

Each tab in the bottom bar shows whether it is idle, working, or waiting for attention, tinted with the foreground agent's brand color (the same palette as **AI Limits**; copper for a plain shell):

- **Working:** a thin glowing accent bar slides side to side along the bottom edge of the tab while a foreground command or agent is actively running (detected from OSC title spinners, PTY activity, or explicit `OSC 9;4` progress — which renders as a determinate progress bar). The animation runs only while a tab is working and drops to zero frames when idle.
- **Done / Attention:** when a background tab (or a tab in an unfocused window) finishes a task or signals attention via `OSC 9`, `OSC 99`, `OSC 777`, `BEL`, or a completed work burst, the bottom edge bar fills solidly across the tab with a soft upward glow and brightens the tab label until you view it.
- **Clickable desktop notifications (Linux):** the same completion event sends a native D-Bus notification (`org.freedesktop.Notifications`) referencing the agent, tab number, and tab title (for example, `Claude · Aba 2 — rustty`). Clicking the notification raises Rustty natively on Wayland via `xdg-activation-v1` (with `focus_window` fallback on X11), jumps straight to that tab, and dismisses the notification. Viewing or closing the tab dismisses any pending notification automatically.

## AI Limits

Next to the settings gear sits a colored three-layer icon (`Ctrl+Shift+L`). Its color reflects the lowest remaining quota at a glance — cyan/lavender when healthy, amber below 45%, coral below 20% — without opening the popover. Clicking it opens a floating overlay directly below the top bar, rendered on the GPU above the grid: frosted glass with an iridescent rim in Glass mode, or a flat elevated card matching the active theme when Glass mode is off.

<div align="center">

<img src="docs/rustty-limits.png?v=5" alt="AI Limits popover in Glass mode showing Claude, Codex, Gemini, and Cursor quotas" width="820">

</div>

Each row shows the agent's icon and a bar tinted with that icon's dominant palette color. Providers with two rolling windows combine them into a single row: the weekly (`7d`) limit on the main bar and the five-hour (`5h`) limit on a thin bar underneath. Click a row to inspect both values, click `↻` (or press `R`) to refresh, or press `Esc` to close. The addon can be turned off in **Appearance** (`limits=off` in `ui.conf`).

Collection stays off the render path and does not poll in the background:

- **Built-in local readers:** reads `7d` and `5h` rate limits from the tail of the latest Codex session (`~/.codex/sessions`), local context usage from Antigravity and Claude Code, and Grok Build's plan limit from `grok usage` (weekly or monthly `usedPercent`, shown as what is left). An older Cursor CLI transcript still supplies a context estimate when that command is not available. Antigravity's `/usage` view is captured when it is on screen. While closed, Rustty only checks file metadata (`stat`) every 30 seconds and re-reads only when a source changes.
- **Automatic `7d` + `5h` bridges for Claude Code and Antigravity (`agy`):** both CLIs pipe live rate-limit JSON to a `statusLine` command on each turn. Install the bundled scripts to mirror them into `~/.config/rustty/limits.json`:

```bash
install -Dm755 scripts/claude-limits-bridge.py "$HOME/.config/rustty/claude-limits-bridge.py"
install -Dm755 scripts/agy-limits-bridge.py "$HOME/.config/rustty/agy-limits-bridge.py"
```

Then add `statusLine` to `~/.claude/settings.json`:

```json
"statusLine": {
  "type": "command",
  "command": "python3 ~/.config/rustty/claude-limits-bridge.py"
}
```

And to `~/.gemini/antigravity-cli/settings.json` (`stack_with_default: true` keeps the default bar intact):

```json
"statusLine": {
  "type": "command",
  "command": "python3 ~/.config/rustty/agy-limits-bridge.py",
  "enabled": true,
  "padding": 0,
  "stack_with_default": true
}
```

- **Custom entries (`~/.config/rustty/limits.json`):** any script or hook can write entries (`id`, `label`, `percent` or `used_percent`, `color`, `agent`, `resets_at`, and optional `sub` for a nested `5h` bar). An optional `limits_cmd=...` key in `ui.conf` runs on demand when refreshing (with a 30-second cooldown and 4-second timeout).

## The NPU

`rustty-probe` reports the GPU device (Vulkan on Linux, Metal on macOS) and, on Linux when present, the Intel NPU. Lines that leave the screen are hashed and written into a buffer mapped on that processor. The firmware does not run a graph until a compiled `RTY1` command buffer is submitted. That graph is the planned path for scrollback search. Until then, the index stays on the CPU and the screen stays on the GPU.

`rustty-bench` measures the parser.

## Keys

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+T` / `⌘T` (macOS) | open a tab |
| `Alt+Shift+T` / `⌘Shift+T` (macOS) | reopen the last closed tab |
| `Ctrl+Shift+W`, `Ctrl+Shift+Q` / `⌘W` (macOS) | close the tab |
| right-click `+` or tab bar | reopen closed tabs & tab actions menu |
| `Ctrl+Shift+←` / `→` | previous / next tab |
| `Ctrl+PageUp` / `PageDown` | previous / next tab |
| `Ctrl+Shift+1` … `9` | jump to a tab |
| `Shift+PageUp` / `PageDown` | scroll the scrollback |
| drag | select text; the selection is copied when the button is released |
| drag a tab | move that tab along the bar |
| double-click / triple-click | select a word / the line |
| `Ctrl+Shift+C` / `⌘C` (macOS) | copy the selection |
| `Ctrl+Shift+V` / `⌘V` (macOS) | paste |
| `Ctrl+F` / `⌘F` (macOS) | find in tab |
| middle-click | paste the primary selection |
| drag & drop files (Linux) | insert shell-escaped paths into the active session |
| right-click link or path (Linux) | open the **Open with…** context menu |
| `Ctrl+,` | appearance |
| `Ctrl+Shift+L` | AI limits |
| `Ctrl+Shift+M` | mobile companion (Tailscale PWA & QR) |
| `Copilot` / `Right Ctrl` | push-to-talk voice (tap to lock hands-free, release to send) |

The close button on the title bar asks before it closes the window when more than one tab is open. One tab closes immediately.

<div align="center">

<img src="docs/rustty-close.png?v=3" alt="Confirmation before closing three open tabs" width="820">

</div>

Anything else goes to the shell.

A click on an `http://` or `https://` address opens it in the browser. A click on a file path opens that file in the default application for its type. A trailing `:line` or `:line:column` is ignored, and a relative path is resolved from the shell's directory. An application that is already open receives the target. A new window appears only when none is open.

On Linux, right-clicking any detected file path, directory, or URL opens a floating **Open with…** menu populated from the desktop's XDG MIME handlers (`gio` / `.desktop` entries), letting you pick which installed application launches the target, toggle **Always use for `<mime>`** to update per-type defaults (`xdg-mime default`), open the containing folder for files, or copy the resolved path/link. Dropping files or folders onto the window on Wayland inserts their POSIX shell-escaped paths directly into the active session (respecting bracketed paste).

## Tab & session restore

Rustty persists per-window tab state (order, active tab, working directories via OSC 7 and process inspection, custom labels, and active LLM CLI session IDs) plus a 25-entry recently closed tab stack:

- **Reopen closed tabs:** press `Alt+Shift+T` (`⌘Shift+T` on macOS) or right-click `+` / the tab bar to reopen closed tabs in their original position, pick from **Recently closed**, or duplicate/rename/close tabs.
- **Session & crash restore:** configure **Restore tabs** in **Appearance** (`restore=crash|always|off` in `ui.conf`):
  - `crash` *(default)*: starts clean after a normal exit and shows a non-blocking **Restore** banner after an abrupt crash.
  - `always`: automatically reopens tabs from the previous session on launch, and automatically resumes active Claude (`claude --resume`), Codex (`codex resume`), and Antigravity (`agy --resume`) conversations in their working directories.
  - `off`: disables disk persistence across restarts (in-session reopen still works).
- Pass `--no-restore` (or `RUSTTY_NO_RESTORE=1`) to bypass restoration for a single launch.

## Mobile PWA (Tailscale + Web Push)

Rustty embeds a self-contained Mobile PWA for **Android** and **iOS (16.4+)** with zero external relays or app store installs:

- **Top-bar Mobile button & guided 3-step wizard:** click the smartphone icon next to **AI Limits** (or press `Ctrl+Shift+M`, enable **Mobile PWA** in **Appearance** `Ctrl+,`, set `remote=on` in `ui.conf`, or launch with `--remote`). Its tint reflects status at a glance: neutral when off, copper while setup is pending, and emerald green when Tailscale HTTPS is live.
  1. **Step 1/3 — Tailscale:** checks whether Tailscale is installed and running, with a direct download link and `[Check]` button.
  2. **Step 2/3 — HTTPS:** configures `tailscale serve --bg --https=8443 http://127.0.0.1:<port>` (default `7681`) for automatic Let's Encrypt TLS on your tailnet. On Linux, it offers a 1-click Polkit **`[Authorize]`** button (`pkexec tailscale set --operator=$USER`) alongside `[Copy cmd]`, `[Open Tailscale]` with automatic approval polling, and `[Skip (HTTP, no Push)]` fallback.
  3. **Step 3/3 — Pair & QR:** renders a crisp Unicode half-block QR code (automatically switching between vertical and side-by-side layout for short windows), live mobile peer online/offline status from `tailscale status`, a `QR: [Pair] [Android] [iOS]` switcher with store download QR codes for Tailscale, and `[Copy]`, `[Rotate]`, `[Test]` / `[HTTPS]`, and `[Off]` controls.
- **Native Mobile PWA experience:** install to your home screen via the in-app **`↓`** button on Android (WebAPK with a full-bleed Liquid Glass adaptive icon and matching `#0b0d12` splash screen) or **Share → Add to Home Screen** on iOS 16.4+.
- **Live sessions & AI Limits:** browse open tabs with live status and agent badges, inspect **AI Limits**, tap **`↻`** to refresh/update, and open new tabs filtered strictly to AI CLIs installed on the host machine (synced to both desktop and phone).
- **Real terminal grid without desktop resize:** streams server-side rendered HTML directly from Rustty's `vte`-parsed `Term` grid (truecolor, text attributes, alt-screen isolation, copper block cursor, zero Kitty APC/DCS leakage) without ever modifying the desktop PTY size (`TIOCSWINSZ`). Toggle between **Terminal** and soft-wrapped **Leitura** mode, resize text (`A-`/`A+`), tap quick keys (`Sim`, `Não`, `Esc`, `Tab`, `Ctrl+C`, arrows), or send typed/dictated replies from the keyboard-aware composer.
- **End-to-end encrypted Web Push:** pure-Rust RFC 8292 VAPID ES256 + RFC 8291 `aes128gcm` push notifications alert you when background or unfocused tabs finish or request attention, with automatic pruning of expired subscriptions and a `[Test]` button in the desktop popover.
- **Security & zero-bloat architecture:** pure-Rust blocking HTTP/1.1 + RFC 6455 WebSocket on background threads (no `tokio`, no `openssl`), zero allocation or lock overhead on the GPU render and PTY hot paths when disabled, bound strictly to `127.0.0.1` (or the Tailscale `100.x.y.z` IP only during explicit HTTP fallback — never `0.0.0.0`), and protected by a 128-bit bearer token stored with `0o600` permissions in `~/.local/state/rustty/remote/token` (rotatable in one click).

See [docs/mobile-pwa-spec.md](docs/mobile-pwa-spec.md) for the full technical architecture, API reference, security model, and wizard state machine.

## Roadmap

Planned features and open areas for feedback and contributions:

- **NPU scrollback search:** run scrollback search on the Intel NPU once a compiled `RTY1` command buffer graph is integrated.
- **Voice dictation & local NPU/GPU transcription:** add a top-bar microphone toggle (plus keyboard shortcut) with PipeWire audio capture, a live GPU waveform pill, and local speech-to-text (Whisper on the Intel NPU via OpenVINO, with Vulkan GPU/CPU or configurable backend fallback) that inserts editable text directly into the active AI CLI or shell via bracketed paste.

## Install on macOS

Open `Rustty.dmg`, drag **Rustty.app** to **Applications**, then open it from Finder.
This preview targets Apple Silicon Macs. The app in the disk image is ad hoc signed for local testing.

Use `⌘T` to open a tab, `⌘W` to close it, and `⌘C` / `⌘V` for the clipboard.
The macOS window uses native window controls and shows the active directory in the
title for a plain shell. The tab bar (with the active tab and `+` button) is always shown.
Rustty uses Menlo by default. Set `RUSTTY_SYMBOL_FONT` to a Nerd Font symbols file
when running from a shell, or place `SymbolsNerdFontMono-Regular.ttf` in
`~/Library/Fonts` to use its glyphs when launching from Finder.
On macOS, Glass mode uses the native window backdrop for blur. In **Look**, **Tint**
controls how much of that backdrop shows through the terminal background. The blur
follows the system's transparency settings. Intel NPU integration and clickable desktop
notifications are Linux features.

To build the disk image on an Apple Silicon Mac, install the Xcode Command Line
Tools, Rust, `pkg-config`, `dmgbuild`, and a FreeType build with static libraries available.
Set `PKG_CONFIG_PATH` to the folder containing its `freetype2.pc` if necessary.

```bash
./packaging/macos/build-dmg.sh
```

The script writes `target/macos-dist/Rustty.dmg` by default. Pass an output path
as the first argument to override it.

## Install on Linux

You need Rust, `pkg-config`, Vulkan, and FreeType.

```bash
git clone https://github.com/gutopardini/rustty && cd rustty
cargo build --release --bin rustty
install -Dm755 target/release/rustty "$HOME/.local/bin/rustty"
install -Dm644 assets/brand/rustty-icon.svg "$HOME/.local/share/icons/hicolor/scalable/apps/rustty.svg"
install -Dm644 packaging/linux/rustty.desktop "$HOME/.local/share/applications/rustty.desktop"
```

`~/.local/bin` needs to be on the `PATH` of the graphical session.

## License

MIT.
