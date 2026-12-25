
# Tuidal

A terminal music player for Tidal, built with Rust and ratatui. Streams lossless audio directly in your terminal with album art support via the Kitty graphics protocol.

![tuidal screenshot](./img/2026-03-30-233237_hyprshot.png)
![tuidal screenshot](./img/2026-03-30-233249_hyprshot.png)
![tuidal screenshot](./img/2026-03-30-233255_hyprshot.png)
![tuidal screenshot](./img/2026-03-30-233310_hyprshot.png)

## Features

- 🎵 Stream FLAC lossless and HiRes audio (up to 24-bit/192 kHz)
- 🖼️ Album art rendered inline (Kitty terminal)
- 🔍 Search tracks
- 📋 Queue management
- 📚 Library — playlists, mixes, favorites
- ⚡ Non-blocking UI with async background operations
- 🔑 Browser or code login (your password never reaches tuidal)

---

## Requirements

### System

- [Rust](https://rustup.rs/) (edition 2024)
- [mpv](https://mpv.io/) — audio playback
- [Python 3.10+](https://www.python.org/) with [tidalapi](https://github.com/EbbLabs/python-tidal)
- [Kitty terminal](https://sw.kovidgoyal.net/kitty/) — for album art (optional)

### Python dependency

```bash
pip install tidalapi
```

---

## Installation

```bash
git clone https://github.com/youruser/tuidal
cd tuidal
cargo build --release
```

Copy `tidal.py` to the same directory as the binary:

```bash
cp tidal.py target/release/
```

Or run directly from the project root with `cargo run`.

---

## NixOS

Enter a development shell with all dependencies:

```bash
nix-shell -p rustup mpv pkg-config openssl
```

For Python with tidalapi, use a virtual environment (see below) or add it to your shell:

```nix
# shell.nix
{ pkgs ? import <nixpkgs> {} }:
pkgs.mkShell {
  buildInputs = with pkgs; [
    rustup
    mpv
    pkg-config
    openssl
    python3
  ];
  PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
}
```

Then install tidalapi inside the shell:

```bash
pip install tidalapi --break-system-packages
```

Or use a virtual environment (recommended on NixOS):

```bash
python3 -m venv ~/my_python
~/my_python/bin/pip install tidalapi
```

### Python Executable Path (`TUIDAL_PYTHON_PATH`)

By default, tuidal uses `python3` as the executable. You can specify a custom Python interpreter **without modifying the code** by setting the environment variable `TUIDAL_PYTHON_PATH` before running tuidal.

**Example:**

```bash
export TUIDAL_PYTHON_PATH="/home/youruser/my_python/bin/python3"
cargo run # or ./target/release/tuidal
```

If not set, tuidal defaults to running `python3` from your system PATH. This makes tuidal portable across environments, virtualenvs, and OS distributions.

---

## Tidal Authentication

tuidal never sees your password: you log in on Tidal's own page. The session is saved to `~/.config/tidal-tui/tidalapi_session.json`.

### Browser login (lossless and HiRes)

1. Run tuidal and press `L`. Your browser opens Tidal's login page
2. Log in. You end up on a "page not found" page, which is expected
3. Copy that page's address, paste it into tuidal and press `Enter`

`L` also works while you are logged in, to switch an older session over.

### Code login (AAC only)

Press `D` for a short code to enter at `link.tidal.com`, or run `python3 tidal.py auth start`. This is handy when you can't copy an address between browser and terminal, but Tidal may only serve AAC 320 kbps to these sessions.

### Check if you are logged in

```bash
python3 tidal.py auth poll
```

If logged in:
```json
{"authenticated": true}
```

If not logged in:
```json
{"authenticated": false, "pending": false}
```

Sessions are reused automatically on subsequent runs. If the session expires, press `L` inside the TUI.

---

## Usage

```
cargo run
# or after build:
./target/release/tuidal
```

### Keybindings

| Key | Action |
|-----|--------|
| `/` or `s` | Search |
| `Enter` | Play selected |
| `Space` | Pause / Resume |
| `n` / `p` | Next / Previous track (`n` loads New Releases on Library tab; `>` always skips next) |
| `←` / `→` | Seek backward / forward |
| `+` / `-` | Volume up / down |
| `Tab` | Cycle tabs (Search → Queue → Now → Library) |
| `i` | Load library (on Library tab) |
| `F` | Load favorite tracks |
| `A` | Load favorite albums |
| `N` | Load New Releases mix (from any tab) |
| `z` / `c` | Toggle shuffle / Cycle repeat mode |
| `r` | Start track radio |
| `` ` `` | Cycle language (ES/EN/DE/RO) |
| `?` | Toggle keyboard shortcuts help overlay |
| `j` / `k` or `↓` / `↑` | Navigate list |
| `1` | Quality: HiRes FLAC 24bit |
| `2` | Quality: FLAC 16bit/44.1kHz |
| `3` | Quality: AAC 320kbps |
| `L` | Log in with the browser (lossless) |
| `D` | Log in with a code (AAC only) |
| `Esc` | Cancel the login or close help |
| `q` | Quit |

---

## Project Structure

```
tuidal/
├── src/
│   ├── main.rs       # Entry point, event loop
│   ├── app.rs        # Application state and background tasks
│   ├── ui.rs         # Terminal UI rendering (ratatui)
│   ├── session.rs        # Tidal login, token refresh and API requests
│   ├── tidal.rs          # Tidal client — playback, and tidal.py for the rest
│   ├── player.rs         # mpv subprocess wrapper (Unix IPC socket)
│   ├── api.rs            # Local Axum HTTP API server (port 7837)
│   ├── i18n.rs           # Localization (ES, EN, DE, RO)
│   ├── log.rs            # Cache-scoped debug logger
│   └── media_controls.rs # OS media keys & Now Playing (souvlaki)
├── raycast/              # Raycast extension
├── tidal.py              # Python bridge to tidalapi
└── Cargo.toml
```

---

## How It Works

tuidal is being moved from a Python bridge to Rust:

```
Rust TUI  ──login, playback──────────────►  Tidal API
(ratatui) ──search, library──►  tidal.py ──►  Tidal API
                               (tidalapi)
```

Login, token refresh and playback talk to Tidal directly from Rust (`src/session.rs`). Search and library calls still go through `tidal.py` and [tidalapi](https://github.com/EbbLabs/python-tidal), using one-shot CLI arguments and JSON on stdout.

Both sides share the same session file. Rust refreshes the token before it starts `tidal.py`, so only one process ever uses the refresh token.

---

## Local HTTP API

Tuidal automatically hosts a local REST API on port `7837` that allows you to interface with the player programmatically without interacting with the terminal UI. You can use this for scripting (like `curl`) or writing widgets for your status bar:

- `GET http://localhost:7837/status` - Returns a JSON object with the current player status, including track name, playtime, and queue.
- `POST http://localhost:7837/play-pause` - Toggles playback.
- `POST http://localhost:7837/next` - Skips to the next track.
- `POST http://localhost:7837/previous` - Goes to the previous track.
- `POST http://localhost:7837/volume?level=80` - Sets the volume to 80.
- `POST http://localhost:7837/volume-up` / `volume-down` - Adjusts the volume incrementally.
- `POST http://localhost:7837/seek-forward` / `seek-backward` - Seeks through the current track.

*(Check out `src/api.rs` for all the available routes, including search, queue management, and library access. Requests with non-localhost `Host`, any `Origin`, or non-`none` `Sec-Fetch-Site` headers are rejected with `403 Forbidden` to prevent browser CSRF/DNS rebinding.)*

---

## Notes

- Audio quality depends on your Tidal subscription. If HiRes is unavailable for a track, tuidal automatically falls back to Lossless, then High.
- Album art requires the Kitty terminal. In other terminals, a placeholder is shown.
- This project uses tidalapi, an unofficial Tidal API client. Use it only for personal use and in accordance with Tidal's terms of service.

---