# Print reviews

Open **Runs → Open review** in the desktop app, or run the following from a terminal.

```sh
pmttm review --open                      # most recently started run
pmttm review "$id"                       # rebuild and print the local path
pmttm review "$id" --json                # id, path and warnings for a script
pmttm review "$id" -o inspection.html    # new portable file with embedded media
```

The recorder writes `pmttm-review.html` in the run directory after the print ends
and attempts to stitch a timelapse. It refreshes the page when you add a note to
a closed run. Reload an open tab to see changes. You can rebuild an older recording
or take a snapshot during printing. Opening the page works offline and requires
no model, printer connection or desktop application.

Both the CLI and the desktop use local files under `$PMTTM_DATA_DIR/runs/<id>/`.
The default is `$XDG_DATA_HOME/pmttm` or `~/.local/share/pmttm` for the data directory.
Use `pmttm review --data-dir /path/to/archive` to select a different directory
containing `runs/`. The daemon URL has no effect on this command. For automation,
use the run ID from `pmttm runs --json` to avoid targeting a newer print by accident.

## Contribute to the page

Use `pmttm note "$id" "..." --author ...` for a dated observation. Use a review
contribution for instructions, measurements, diagrams or events at particular
times in the print. Each contributor owns a named JSON file. For example, the
following command adds a checklist to an existing recording.

```sh
pmttm review "$id" --set 30-inspection --open <<'JSON'
{
  "sections": [
    {
      "heading": "Inspection",
      "text": "Check the corners for lift. Measure the slot at both ends."
    }
  ]
}
JSON
```

`--set NAME` validates standard input before creating or replacing
`review.d/NAME.json`. Use letters, digits, hyphens and underscores in names.
An invalid update preserves the existing file. You can pipe output from a
script directly to this command. It leaves `run.json`, operator notes, telemetry
and recordings alone.

Alternatively, write optional `review.json` and/or `review.d/*.json` inside the
run directory and rebuild. pmttm reads `review.json` first and the other files in
filename order. The last supplied project, title and subtitle win individually.
Sections and clips append in order. Markers join the timeline in elapsed order.
A malformed file is skipped with a warning on the page and in the CLI. Use
separate files for independently updated data, such as `10-design`, `20-slicer`
and `30-inspection`. To withdraw a contribution, move its file out of
`review.d` and rebuild. Keep original content in these files, since the HTML
is generated again on each update.

## Content format

All top-level fields are optional. This example assumes two media files have
already been placed in an `assets/` directory inside the run.

```json
{
  "project": "Workshop storage · Revision C",
  "title": "Drawer insert",
  "subtitle": "PLA · 0.20 mm layers",
  "markers": [
    {"at_s": 76.5, "label": "Inspection", "text": "First perimeter complete."}
  ],
  "sections": [
    {
      "heading": "Fit after cooling",
      "text": "The divider now slides into the front slot.",
      "image": {
        "path": "assets/fit.jpg",
        "alt": "Divider seated in the front slot",
        "caption": "After cooling on the sheet"
      },
      "table": {
        "columns": ["Feature", "Design", "Measured"],
        "rows": [["Front slot", "3.2 mm", "3.1 mm"], ["Rear slot", "3.2 mm", "3.2 mm"]]
      },
      "links": [{"label": "Project notes", "url": "https://example.org/insert"}]
    },
    {
      "heading": "Layer change",
      "at_s": 105,
      "text": "Check the back corner in the side view."
    }
  ],
  "clips": [
    {
      "label": "Side view",
      "path": "assets/side.mp4",
      "start_s": 45,
      "duration_s": 120,
      "caption": "Real time, left side of the plate."
    }
  ]
}
```

- A section requires a `heading`. Combine plain `text`, `image` (path and alt text,
  optional caption), `table`, `links` and a jump button using `at_s`. Add more
  sections for more photos. Table cells are strings and each row must have one
  cell per column. Text preserves line breaks. HTML and script tags display literally.
- Media paths start at the run directory, even for files in `review.d`. Use regular
  files inside the run. Supported image formats are JPEG, PNG, WebP, GIF and SVG.
  SVG diagrams display as images. Browser playback depends on the codecs in
  your MP4 or WebM. Web links use HTTP or HTTPS and open only when selected.
- `at_s` and `start_s` are seconds after `run.started_at_ms`. `pmttmd` can record
  stall-resilient normal-speed video directly with `--record-video` (or
  `PMTTM_RECORD_VIDEO=true`, optional `--record-video-fps` and
  `--record-video-stall-secs`), writing `video/segment_NNN.mp4` and
  `video.ndjson`; those segments and any camera stall gap markers are added to
  the review automatically. For additional cameras or external clips, supply the
  measured `duration_s` and give each continuous recording its own clip entry.
  Gaps temporarily fall back to the closest photo while preserving your video
  selection across the gap.

## Reading and sharing a review

Select a note, a marker or the plot to inspect the corresponding print time.
The nearest telemetry sample and nearest frame can have different timestamps.
Switch between temperature, fans, Z and progress when available. Z includes
setup and parking moves. Last progress is the last percentage reported by the
printer, which can precede the final state.

The 12 fps timelapse plays at a uniform frame rate. Time on the chart follows
the original capture times in `frames.ndjson`. Older recordings use estimated
times from JPEG modification dates. Preserve file timestamps when copying those
runs. If some timelapse frames are missing, playback uses proportional timing.

The usual page references the run's media in place. For a standalone copy,
use `-o NEW.html`. This embeds photos, clips and the timelapse once per file,
which can make the export large. Export refuses to replace an existing file.
The copy freezes notes and telemetry at export time. It includes all recorded
notes and the referenced media, so review them before sharing. The local
download links return the original JSON and telemetry files. A portable copy
exports the parsed records and omits unreadable telemetry lines.
