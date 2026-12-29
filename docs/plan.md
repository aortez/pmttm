# pmttm — Print Me To The Moon

Local Rust companion stack for the Original Prusa CORE One+ (PrusaLink + Buddy3D Camera RTSP) to kick off prints safely, record run telemetry and timelapses automatically, and embed Playtime Operator Chat in a native workbench UI.

## Milestones

### Milestone 1 — Daemon, Recorder, and CLI (`pmttm-core`, `pmttmd`, `pmttm-cli`)
- **`pmttmd`** (`127.0.0.1:7431` default, `systemd --user` service):
  - Wraps PrusaLink `/api/v1` (`X-Api-Key` from `~/.config/prusa/prusalink`) and optional Buddy3D Camera RTSP.
  - On-demand hot camera frame cache (`/api/v1/camera/snapshot.jpg` + `/api/v1/camera/mjpeg`) that disconnects cleanly when idle.
  - Safety gate: starts disarmed; starting or resuming a print requires explicit arming + bed-clear confirmation. Pause and emergency stop are always allowed.
  - Automatic print-run recorder: detects any print (whether started via `pmttm`, PrusaSlicer, or the printer screen), saves `run.json`, sampled `telemetry.ndjson`, layer-change (`axis_z`) + interval JPEG snapshots, and stitches a compact `timelapse.mp4` on completion.
  - Deterministic `--mock` backend for offline unit/integration tests and UI development.
  - Data directory: `$PMTTM_DATA_DIR` (defaults to `$XDG_DATA_HOME/pmttm` or `~/.local/share/pmttm`).
- **`pmttm-cli`**: terminal control, snapshots, `.bgcode` upload/start, run inspection, and run notes.

### Milestone 2 — Native Desktop Workbench (`pmttm-desktop`)
- `eframe 0.34` desktop app following the `mouse-desktop` workbench pattern.
- Left-side docked `playtime_chat_ui::ChatPanel` (`ChatDock`) with lazy Strata/llama-server GPU-hold lifecycle, `Print armed` toggle, emergency `STOP`, inline snapshots, and durable notes/memory.
- Live Buddy3D camera feed, nozzle/bed temperature & fan telemetry strip/plot, USB file browser with `.bgcode` thumbnails + upload/start dialog, and a Runs gallery with timelapse playback and outcome notes.

### Milestone 3 — Playtime Preset (`--preset pmttm` in `playtime`)
- Domain preset in `playtime` (`playtime-chat` + `playtime-chat-ui`) talking to `pmttmd`:
  - Read-only tools: `get_status`, `look` (returns live camera JPEG), `list_files`, `list_runs`, `get_run`, `add_run_note`.
  - Confirm-gated / armed tools: `start_print`, `pause_print`, `resume_print`, `stop_print`.

### v2 Additions
- Stall-resilient segmented normal-speed MP4 recording (`--record-video`) with review timeline gap markers.
- Automated print-health watcher (telemetry + optional periodic VLM checks) with alert UI and opt-in `--auto-pause-on-critical`.
- STL / 3MF → PrusaSlicer CLI `.bgcode` slicing hook (`pmttm slice` and `pmttm-desktop` **Slice & Upload**).
- Future: OpenPrintTag NFC spool telemetry once printer firmware is upgraded to `8.0.0+`.
