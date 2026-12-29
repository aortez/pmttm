# pmttm — Print Me To The Moon

Local Rust companion stack for the Original Prusa CORE One+:

- **`pmttmd`** — background daemon wrapping PrusaLink, an on-demand Buddy3D RTSP camera cache, safety-gated print control, optional Buddy UDP metrics, automated print-health watching, and automatic run/timelapse/video recording.
- **`pmttm`** — CLI for status, snapshots, zero-heat bed inspection, PrusaSlicer `.bgcode` slicing, uploads, safety arming, run notes, and offline print reviews.
- **`pmttm-desktop`** — native `eframe` desktop workbench with live camera, temperature plot, USB files, recorded runs, and optional docked [Playtime](https://github.com/aortez/playtime) Operator Chat.

![pmttm-desktop live workbench](docs/workbench.png)

## Quick start

Requires Rust `1.94+` (pinned in [rust-toolchain.toml](rust-toolchain.toml)) and `ffmpeg` on `PATH` for RTSP camera capture and timelapse stitching.

```bash
# Build everything
cargo build --release --workspace

# Try it without hardware (simulated printer + mock camera)
cargo run -p pmttmd -- --mock --data-dir /tmp/pmttm-mock

# Run against a live printer (reads PrusaLink API key from ~/.config/prusa/prusalink)
# Optional flags: --record-video (normal-speed MP4 segments), --metrics-bind (Buddy UDP metrics),
#                 --vision-check-url/--vision-check-model (periodic VLM anomaly checks),
#                 --auto-pause-on-critical (opt-in auto-pause on confirmed critical alerts)
pmttmd \
  --printer-url http://prusalink.local \
  --camera-rtsp rtsp://camera.local:554/live \
  --record-video \
  --metrics-bind 0.0.0.0:8514

# Launch the desktop workbench (connects to http://127.0.0.1:7431)
pmttm-desktop --chat-closed              # monitor without loading a chat model
pmttm-desktop --chat-demo                # offline Operator Chat preview (no GPU hold)
pmttm-desktop --chat-profile <profile>   # live Playtime Operator Chat on demand
```

### Common CLI commands

All commands talk to `http://127.0.0.1:7431` by default (override with `--url` or `PMTTM_URL`) and support `--json`.

```bash
pmttm status
pmttm snapshot -o snap.jpg
pmttm arm && pmttm inspect-bed --snapshot bed.jpg   # zero-heat XY park to clear gantry view
pmttm files
pmttm slice bracket.stl --config profile.ini        # slice STL/3MF to .bgcode via PrusaSlicer CLI
pmttm slice plate.3mf --upload                      # slice + upload to USB (never auto-starts)
pmttm upload model.bgcode                           # upload only (never auto-starts)
pmttm arm --bed-clear && pmttm start <usb-path> --bed-clear
pmttm runs
pmttm review --open                                 # open latest offline print review
pmttm ack <alert-id>                                # acknowledge an active print-health alert
pmttm check                                         # run on-demand VLM check (--vision-check-url)
```

## Storage & systemd

- Recorded runs live under `$PMTTM_DATA_DIR/runs/` (default `$XDG_DATA_HOME/pmttm/runs/` or `~/.local/share/pmttm/runs/`), including `telemetry.ndjson`, `frames/`, optional `video/segment_NNN.mp4` (`video.ndjson`), and health alerts in `alerts.ndjson` (rendered as timeline markers in `pmttm-review.html`).
- Print-health alerts are notification-only by default; `--auto-pause-on-critical` opts into pausing (never cancelling) on sustained critical telemetry faults or 2 consecutive distinct-frame critical VLM verdicts. Acknowledging an alert dismisses notifications without disabling opt-in auto-pause.
- `pmttm-desktop` persists preferences (default Playtime profile, PrusaSlicer `.ini`/executable, daemon URL, and startup toggles) in `$XDG_CONFIG_HOME/pmttm/desktop.json` (or `~/.config/pmttm/desktop.json`), editable via **Settings** or overridden per launch with CLI flags. Entering a `.stl`/`.3mf`/`.obj`/`.step` path in **USB PRINT FILES** switches the action button to **Slice & Upload** (upload only, never auto-starts).
- `pmttm slice` defaults to binary G-code (`.bgcode`) via `--binary-gcode`, accepts repeatable `--config <profile.ini>` (`PMTTM_SLICER_CONFIG`) or installed PrusaSlicer presets (`--printer-profile`/`--print-profile`/`--material-profile`), supports `--slicer <bin>` (`PMTTM_SLICER_BIN`), and isolates `--datadir` automatically when loading standalone `.ini` profiles.
- User service template: [systemd/pmttmd.service](systemd/pmttmd.service). Put `PMTTM_PRINTER_URL` and optional `PMTTM_CAMERA_RTSP` / `PMTTM_METRICS_BIND` in `~/.config/pmttm/env`, then manage with `systemctl --user status pmttmd.service`.

## Further docs

- [docs/review.md](docs/review.md) — offline HTML print reviews, custom JSON contributions (`review.d/`), and portable single-file exports.
- [docs/plan.md](docs/plan.md) — architecture overview and milestone roadmap.
