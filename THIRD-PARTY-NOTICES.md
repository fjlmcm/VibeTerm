# Third-Party Notices

VibeTerm bundles or derives from the following third-party open-source software.

---

## MPL-2.0 Source Availability Notice

VibeTerm binaries statically link unmodified upstream Rust crates licensed under the
**Mozilla Public License 2.0 (MPL-2.0)**. Pursuant to Section 3.2 of the MPL-2.0,
the corresponding source code for each of these crates is publicly available at their
respective upstream repositories (exact pinned versions are recorded in
`src-tauri/Cargo.lock`), and the full text of the MPL-2.0 is available at
https://www.mozilla.org/en-US/MPL/2.0/.

| Crate(s) | License | Upstream Source |
|---|---|---|
| `symphonia`, `symphonia-bundle-mp3`, `symphonia-codec-pcm`, `symphonia-core`, `symphonia-format-riff`, `symphonia-metadata` | MPL-2.0 | https://github.com/pdeljanov/Symphonia |
| `option-ext` | MPL-2.0 | https://github.com/soc/option-ext |
| `cssparser`, `cssparser-macros` | MPL-2.0 | https://github.com/servo/rust-cssparser |
| `dtoa-short` | MPL-2.0 | https://github.com/servo/dtoa-short |
| `selectors` | MPL-2.0 | https://github.com/servo/stylo |

---

## Direct Runtime Dependencies Summary

### Rust (`src-tauri/`)

| Project / Crate | License | Upstream |
|---|---|---|
| `tauri` & official `tauri-plugin-*` (`clipboard-manager`, `dialog`, `notification`, `opener`, `process`, `single-instance`, `updater`) | MIT / Apache-2.0 | https://github.com/tauri-apps/tauri |
| `portable-pty` | MIT | https://github.com/wezterm/wezterm |
| `rodio` | MIT / Apache-2.0 | https://github.com/RustAudio/rodio |
| `tokio` | MIT | https://github.com/tokio-rs/tokio |
| `serde` / `serde_json` | MIT / Apache-2.0 | https://github.com/serde-rs/serde |
| `objc2`, `objc2-app-kit`, `objc2-foundation` (macOS) | MIT | https://github.com/madsmtm/objc2 |
| `window-vibrancy` (macOS) | MIT / Apache-2.0 | https://github.com/tauri-apps/window-vibrancy |
| `image` | MIT / Apache-2.0 | https://github.com/image-rs/image |
| `blake3` | CC0-1.0 / Apache-2.0 / Apache-2.0 WITH LLVM-exception | https://github.com/BLAKE3-team/BLAKE3 |
| `chrono` | MIT / Apache-2.0 | https://github.com/chronotope/chrono |
| `notify` | CC0-1.0 | https://github.com/notify-rs/notify |
| `tracing` / `tracing-subscriber` | MIT | https://github.com/tokio-rs/tracing |
| `thiserror` | MIT / Apache-2.0 | https://github.com/dtolnay/thiserror |
| `specta` | MIT | https://github.com/specta-rs/specta |
| `dirs`, `which`, `base64`, `getrandom`, `sysinfo` / `arboard` / `webview2-com` / `windows-sys` (Windows) | MIT / Apache-2.0 | crates.io |

### Frontend (`web/packages/`)

| Package | License | Upstream |
|---|---|---|
| `@xterm/xterm` & `@xterm/addon-*` (`fit`, `search`, `serialize`, `unicode-graphemes`, `web-links`, `webgl`) | MIT | https://github.com/xtermjs/xterm.js |
| `solid-js` | MIT | https://github.com/solidjs/solid |
| `lucide-solid` | ISC | https://github.com/lucide-icons/lucide |
| `@thisbeyond/solid-dnd` | MIT | https://github.com/thisbeyond/solid-dnd |
| `@tauri-apps/api` & `@tauri-apps/plugin-*` | MIT / Apache-2.0 | https://github.com/tauri-apps/tauri |

---

## ccusage

VibeTerm's agent usage logic — the 5-hour rolling **block** detection
(`vibeterm-agent-watch/src/claude/blocks.rs`, `.../codex/blocks.rs`) — is derived
from or inspired by **ccusage** by ryoppippi.

- Project: https://github.com/ryoppippi/ccusage
- License: MIT

```
MIT License

Copyright (c) 2025 ryoppippi

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

VibeTerm does **not** redistribute ccusage's code verbatim; only the 5-hour block
algorithm was ported. Model context-window sizes are derived from the model id by a
version rule in `claude/models.rs` — no external model table is bundled or fetched.

---

## Network Requests

VibeTerm checks for software updates from **Settings → Update**, and at startup
only when the user explicitly enables automatic update checks (`auto_check_updates`,
off by default). Version checks read this endpoint:

- `https://github.com/fjlmcm/VibeTerm/releases/latest/download/latest.json` — latest app version

These checks go through `tauri-plugin-updater` (a plain `GET`; the manifest is
signature-verified). Downloading and installing a signed update requires an explicit
user action.

Additionally, the optional **`pr-status`** statusline widget (off by default) invokes
the local GitHub CLI (`gh pr view`) to display pull-request status for the active
repository **only** when explicitly enabled by the user in statusline settings.

No telemetry or user data is uploaded, and there is no hidden background polling or
automatic installation. Agent status sniffing and usage reading are strictly read-only
and never touch your agent settings or business Git repositories. When the optional
Cross-Task AI Bridge & Fleet feature is enabled, VibeTerm binds a local authenticated
`127.0.0.1` loopback bridge and manages one reversible `vibeterm/SKILL.md` file
(tagged `managed-by: vibeterm`, never overwriting user-authored files and removed
automatically when disabled).

---

## Acknowledgements (inspiration / references)

Several parts of VibeTerm were informed by reading these projects — design and
approach only; no third-party code is redistributed:

- **ccusage** (ryoppippi, MIT) — usage aggregation, 5-hour block algorithm — https://github.com/ryoppippi/ccusage
- **Ghostty** (mitchellh, MIT) — click-to-move cursor, split zoom, OSC 133 command navigation & terminal ergonomics — https://github.com/ghostty-org/ghostty
- **agentboard** (backmeupplz, MIT) — declarative `--after` dependency unlocking, streaming `watch` events & self-documenting agent CLI protocol — https://github.com/backmeupplz/agentboard
- **WezTerm** (wez, MIT) — macOS clipboard file-URL handling — https://github.com/wez/wezterm
- **Tabby** (Eugeny, MIT) — window vibrancy & n-ary split recursion — https://github.com/Eugeny/tabby
- **Prowl** — process-level agent classification
- **CodexBar** — provider fallback-chain design
- **ccstatusline** — status bar widget design

## Assets & Fonts

- **JetBrains Mono** — referenced only as a system font fallback in the desktop app (not bundled in the application binary)
- **`@fontsource-variable/geist` & `@fontsource-variable/geist-mono`** — bundled in the landing site (`site/`) for display and monospace typography (SIL Open Font License 1.1)
- **Notification sounds** — sourced from **Pixabay** (Pixabay Content License)
- **Color themes** — Gruvbox, Nord, Tokyo Night, Catppuccin, Solarized and others; ANSI palettes credit their respective authors
