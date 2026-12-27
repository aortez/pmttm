# pmttm — Print Me To The Moon

Local Rust companion daemon (`pmttmd`), CLI (`pmttm`), and native `eframe` desktop workbench (`pmttm-desktop`) with embedded Playtime Operator Chat (`playtime-chat-ui`) for the Original Prusa CORE One+.

See [docs/plan.md](docs/plan.md) for the milestone plan.

## Quick start

```bash
# Build everything
cargo build --release --workspace

# Run daemon against mock printer (no hardware required)
cargo run -p pmttmd -- --mock --data-dir /tmp/pmttm-mock

# Run daemon against a live Prusa CORE One+ (reads API key from ~/.config/prusa/prusalink)
pmttmd --printer-url http://prusalink.local --camera-rtsp rtsp://camera.local:554/live

# Launch the native desktop workbench (connects to http://127.0.0.1:7431)
pmttm-desktop --chat-profile <your-vl-profile>
# Or preview the embedded Operator Chat offline with zero GPU hold:
pmttm-desktop --chat-demo

# CLI commands (defaults to http://127.0.0.1:7431)
pmttm status
pmttm snapshot -o snap.jpg
pmttm files
pmttm runs
pmttm review --open                  # latest local run
pmttm review <run-id> -o print.html  # portable snapshot with media
```

## Print reviews

Choose **Runs → Open review** in the workbench or use `pmttm review`. Each recording gets
an offline HTML page with its media, notes and telemetry. Add project-specific content
from a script or by hand. The [review guide](docs/review.md) covers timed markers, images,
measurement tables, links, extra video and single-file exports.

## Storage & systemd

- Runs are stored under `$PMTTM_DATA_DIR/runs/` (default `$XDG_DATA_HOME/pmttm/runs/` or `~/.local/share/pmttm/runs/`).
- User service unit: [systemd/pmttmd.service](systemd/pmttmd.service). Configure `PMTTM_PRINTER_URL` and optional `PMTTM_CAMERA_RTSP` in `~/.config/pmttm/env`, then manage with `systemctl --user status pmttmd.service`.
- Embedded Operator Chat uses the `--preset pmttm` preset from [playtime](https://github.com/aortez/playtime).
