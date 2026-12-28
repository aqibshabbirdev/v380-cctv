# V380 CCTV — a self-hosted app for V380 cameras

A small, self-contained home-CCTV app for **V380** IP cameras (tested on the
**V380 E12**). It talks to the camera directly over your LAN — **no vendor app
and no cloud account needed** — and serves a clean web interface for live view,
pan/tilt/zoom, recording, snapshots and motion detection.

The camera's protocol was reverse-engineered, so everything runs on your own
machine and your video never leaves your network (unless *you* add remote access
via Tailscale, see below).

![status: works](https://img.shields.io/badge/status-working-brightgreen)

<p align="center">
  <a href="docs/reel.mp4"><img src="docs/reel.gif" alt="V380 CCTV demo reel" width="300"></a>
  <br><sub>Click for the full-quality video (with voice-over).</sub>
</p>

## Features

- **Live view** in the browser (H.264 → HLS, low latency).
- **PTZ control** — pan, tilt (on cameras that support it).
- **Camera controls** — IR/white light, day/night mode, image flip, siren.
- **Auto-recording** — one 30-minute clip for every half hour, starting on the
  hour and half hour, auto-deleted after a few days. It stays one clip when the
  camera drops off the Wi-Fi or the app restarts in between: the last picture
  stands still until the next one, and the clip shows how many minutes are
  missing. A crash or power cut costs only the last few seconds, and you can
  watch the running clip before it is complete.
- **Recordings gallery** — browse by day, tap a clip to play (full seek bar,
  HTTP range support), download or delete.
- **Snapshots** — one click saves a still to the server.
- **Motion tracker** — flags movement from the video.
- **Remote access** — works great behind [Tailscale](https://tailscale.com/) so
  you can watch from anywhere, privately.
- **Auto-start** on boot via systemd user services.

> **Audio is not supported.** On this camera the microphone stream comes through
> as silence over the LAN, and the "enable audio" command could not be
> determined without capturing the official app's traffic. Video works fully.

## Requirements

- Linux (tested on Ubuntu). Should work on other Linux distros.
- [Rust](https://rustup.rs/) (to build the app).
- `ffmpeg` with `ffprobe` (for HLS live streaming and recording).
- Python 3 + Pillow (only for the optional motion tracker):
  `pip install pillow`
- A V380 camera on the **same LAN**, with a password set in the V380 app.

## Setup

```bash
# 1. Clone
git clone https://github.com/aqibshabbirdev/v380-cctv.git
cd v380-cctv

# 2. Build
cd v380rs && cargo build --release && cd ..

# 3. Scan your LAN for cameras (prints device id + IP)
./v380rs/target/release/v380rs discover

# 4. Create your config from the example and fill in your camera
cp cameras.example.json cameras.json
chmod 600 cameras.json          # keep your password private
# edit cameras.json: set the device id, ip, and your camera password

# 5. Run
./v380rs/target/release/v380rs --port 8089
```

Then open **http://localhost:8089/** in your browser.

More cameras can be added from the page itself: **+ Add camera** scans your Wi-Fi,
checks the password with the camera and saves it in `cameras.json`.

### cameras.json

```json
{
  "12345678": { "user": "admin", "password": "YOUR_CAMERA_PASSWORD" },
  "cameras": [
    { "name": "home", "ip": "192.168.1.50", "dev": 12345678 }
  ]
}
```

- The top-level key (`"12345678"`) is your camera's **device id as a string**
  and must match the `dev` number in `cameras`. Both come from `discover`.
- `cameras.json` holds your password — it is **git-ignored** and must never be
  committed.

## Auto-start on boot (systemd user services)

Templates are in [`deploy/`](deploy/). Edit the paths in them first
(replace `/path/to/v380-cctv` with your clone location), then:

```bash
cp deploy/v380.service deploy/v380-tracker.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now v380.service v380-tracker.service
loginctl enable-linger "$USER"   # start even before you log in
```

After a rebuild, just run `./start.sh` to restart the services.

## Remote access (optional)

Install [Tailscale](https://tailscale.com/) on the host and your phone/laptop.
The app binds to `0.0.0.0`, so once both devices are on your tailnet you can open
`http://<host-tailscale-ip>:8089/` from anywhere. Your video still never touches
a third-party server.

## Command-line options

```
v380rs discover         # scan the LAN and print cameras (device id, ip, mac)
v380rs --port 8089      # serve the web UI on this port (default 8089)
v380rs --no-record      # live view only, don't record to disk
v380rs --clip-minutes 10  # length of each recorded clip (default 30)
```

`V380_BASE` (env var) sets the working folder where `cameras.json`, `rec/` and
`web/` live. It defaults to the current directory.

## Project layout

| Path | What it is |
|------|-----------|
| `v380rs/` | The Rust app: discovery, V380 protocol, PTZ, web server, recording. |
| `v380rs/src/proto.rs` | V380 LAN protocol (login, AES, stream, media framing). |
| `v380rs/src/flv.rs` | Passes each frame to ffmpeg with its real capture time. |
| `v380rs/src/clips.rs` | The recorded files: parts, and the clips made of them. |
| `v380rs/src/discovery.rs` | UDP camera scan. |
| `tracker.py` | Optional motion detection. |
| `v380.py` | Standalone Python reference client for the V380 protocol. |
| `deploy/` | systemd service templates for auto-start. |
| `cameras.example.json` | Config template (copy to `cameras.json`). |

## Compatibility

Developed and tested against the **V380 E12** (firmware `AppV380E12_V2.6.8.4`,
newer "v32" protocol on TCP 8800). Other V380 models on the same firmware
generation are likely to work; older firmware may use a different protocol.

## License

MIT — see [LICENSE](LICENSE). This project is not affiliated with V380 or its
makers; "V380" is used only to describe compatibility.
