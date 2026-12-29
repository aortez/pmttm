"use strict";
const $ = id => document.getElementById(id);
const { run, samples, frames, content, warnings, timelapse_fps: fps, estimated_times: estimated, videos = [], video_markers = [], alert_markers = [] } =
    JSON.parse($("review").textContent);
const archive = $("media") && new Map(Object.entries(JSON.parse($("media").textContent)));
const cache = new Map();

// Portable pages decode only the clip or frame being viewed, reassembling
// bounded base64 blocks so multi-hundred-MB recordings stay well under browser
// per-string length limits.
function media(path) {
    if (!archive) return "./" + path.split("/").map(encodeURIComponent).join("/");
    if (cache.has(path)) return cache.get(path);
    const [id, type, parts = 1] = archive.get(path);
    const chunks = [];
    for (let p = 0; p < parts; p++) {
        const node = $(p === 0 ? "file-" + id : "file-" + id + "-" + p);
        const raw = node.textContent;
        for (let i = 0; i < raw.length; i += 65536) {
            const part = raw.slice(i, i + 65536);
            chunks.push(Uint8Array.fromBase64 ? Uint8Array.fromBase64(part)
                : Uint8Array.from(atob(part), c => c.charCodeAt(0)));
        }
        node.remove();
    }
    const url = URL.createObjectURL(new Blob(chunks, { type }));
    cache.set(path, url);
    return url;
}

function add(parent, tag, text = "", className = "") {
    const element = document.createElement(tag);
    element.textContent = text;
    element.className = className;
    parent.append(element);
    return element;
}
function choice(group, label, choose) {
    const button = add(group, "button", label);
    button.onclick = () => {
        for (const b of group.children) b.setAttribute("aria-pressed", b === button);
        choose();
    };
    return button;
}
function stamp(s) {
    const sec = Math.max(0, Math.floor(s));
    const pad = v => String(v).padStart(2, "0");
    const mins = Math.floor(sec / 60);
    return (mins >= 60 ? Math.floor(mins / 60) + ":" + pad(mins % 60) : mins) + ":" + pad(sec % 60);
}
const relative = ms => (ms - run.started_at_ms) / 1000;
const lastVideoEnd = videos.length ? Math.max(...videos.map(v => v.start_s + v.duration_s)) : 0;
const duration = Math.max(0, run.ended_at_ms != null ? relative(run.ended_at_ms)
    : Math.max(run.duration_s || 0, samples.length ? relative(samples.at(-1).timestamp_ms) : 0, frames.at(-1)?.at_s || 0, lastVideoEnd));
const clamp = t => Math.max(0, Math.min(t, duration));
function nearest(list, t, time) {
    let best = 0;
    for (let i = 1; i < list.length; i++) {
        if (Math.abs(time(list[i]) - t) < Math.abs(time(list[best]) - t)) best = i;
    }
    return best;
}

function summary() {
    $("title").textContent = content.title || run.display_name || run.file_name;
    document.title = $("title").textContent + " · Print review";
    $("project").textContent = content.project || "";
    $("subtitle").textContent = content.subtitle || run.id;
    const status = run.outcome.replaceAll("_", " ").toUpperCase();
    $("outcome").textContent = (run.job_id == null ? "" : "JOB " + run.job_id + "  /  ") + status;
    $("outcome").classList.toggle("alert", ["failed", "stopped", "unknown"].includes(run.outcome));
    const stat = (name, value) => {
        const entry = add($("stats"), "div");
        add(entry, "dt", name);
        add(entry, "dd", value);
    };
    const start = new Date(run.started_at_ms);
    stat(start.toLocaleDateString(undefined, {dateStyle:"medium"}), start.toLocaleTimeString(undefined, {timeStyle:"short"}));
    stat("Elapsed", stamp(duration));
    stat("Last progress", Math.round(run.final_progress) + "%");
    if (frames.length) stat("Frames", frames.length);
    if (videos.length) stat("Video", videos.length === 1 ? stamp(videos[0].duration_s) : videos.length + " clips");
    if (alert_markers.length) stat("Alerts", alert_markers.length);
    if (samples.length) stat("Samples", samples.length);
    if (run.rating != null) stat("Rating", run.rating + " / 5");
    $("filename").textContent = run.display_name;
    function download(label, name, contents) {
        const link = add($("downloads"), "a", label);
        link.download = name;
        link.href = archive ? URL.createObjectURL(new Blob([contents()], {type:"application/octet-stream"})) : "./" + name;
    }
    download("Run JSON", "run.json", () => JSON.stringify(run, null, 2));
    if (samples.length) download("Telemetry", "telemetry.ndjson", () => samples.map(s => JSON.stringify(s)).join("\n") + "\n");
    $("source").textContent = "pmttm  /  " + (archive ? "Portable copy" : "Local review") + "  /  " + run.id;
    for (const message of warnings) add($("warnings"), "div", message);
    $("warnings").hidden = !warnings.length;
}

function jump(parent, t, mark = false) {
    const b = add(parent, "button", stamp(t), "jump" + (mark ? " mark" : ""));
    b.title = "Go to " + stamp(clamp(t));
    b.onclick = () => seek(t);
}
function contributions() {
    const entries = [
        ...run.notes.map(n => ({ time: relative(n.timestamp_ms), label: n.author, text: n.text })),
        ...alert_markers.map(m => ({ time: m.at_s, label: m.label, text: m.text, marker: true })),
        ...video_markers.map(m => ({ time: m.at_s, label: m.label, text: m.text, marker: true })),
        ...content.markers.map(m => ({ time: m.at_s, label: m.label, text: m.text, marker: true }))
    ].sort((a, b) => a.time - b.time);
    $("journal").hidden = !entries.length;
    $("note-count").textContent = entries.length + (entries.length === 1 ? " entry" : " entries");
    for (const n of entries) {
        const entry = add($("notes"), "article");
        jump(entry, n.time, n.marker);
        add(entry, "small", n.label + (n.time > duration ? " · after print" : ""));
        add(entry, "p", n.text);
    }

    for (const s of content.sections) {
        const panel = add($("sections"), "section", "", s.image ? "pad with-image" : "pad");
        const left = add(panel, "div");
        const head = add(left, "div", "", "group");
        add(head, "h2", s.heading);
        if (s.at_s != null) jump(head, s.at_s, true);
        if (s.text) add(left, "p", s.text);
        if (s.table) {
            const table = add(add(left, "div", "", "sheet"), "table");
            const heading = add(add(table, "thead"), "tr");
            for (const col of s.table.columns) add(heading, "th", col).scope = "col";
            const body = add(table, "tbody");
            for (const cells of s.table.rows) {
                const row = add(body, "tr");
                for (const cell of cells) add(row, "td", cell);
            }
        }
        if (s.links.length) {
            const links = add(left, "div", "", "group");
            for (const link of s.links) {
                const a = add(links, "a", link.label + " ↗");
                a.href = link.url;
                a.target = "_blank";
                a.rel = "noopener noreferrer";
            }
        }
        if (s.image) {
            const fig = add(panel, "figure");
            const img = add(fig, "img");
            img.alt = s.image.alt;
            img.src = media(s.image.path);
            if (s.image.caption) add(fig, "figcaption", s.image.caption);
        }
    }
}

// The plot, notes, and clips all use elapsed print seconds. Timelapse frames
// have a uniform video cadence but irregular capture times.
const video = $("player");
let cursor = 0;
let active = null;
let preferred = null;
const sources = [];
if (frames.length) sources.push({ kind:"stills", label:"Frames" });
if (fps) sources.push({ kind:"fast", label:"Timelapse", path:"timelapse.mp4" });
for (const v of videos) sources.push({ ...v, kind:"clip" });
for (const clip of content.clips) sources.push({ ...clip, kind:"clip" });

function frameAt(t) {
    return nearest(frames, t, f => f.at_s);
}
function still(i, t) {
    const frame = frames[i];
    $("frame").value = i;
    $("photo").src = media(frame.path);
    $("frame-number").textContent = "Frame " + (i + 1) + " / " + frames.length + "  ·  " + stamp(frame.at_s);
    draw(t ?? frame.at_s);
}
function select(source, t, keepPreference = false) {
    video.pause();
    video.onloadedmetadata = null;
    active = source;
    if (!keepPreference) preferred = source;
    for (const s of sources) s.button.setAttribute("aria-pressed", s === source);
    const photos = source.kind === "stills";
    $("stills").hidden = !photos;
    video.hidden = $("speedbox").hidden = photos;
    const timing = estimated ? " Frame times estimated from file dates." : "";
    if (photos) {
        $("caption").textContent = "Captured at varying intervals during the print." + timing;
        still(frameAt(t ?? cursor), t);
        return;
    }
    const fast = source.kind === "fast";
    $("speed").value = fast ? ".5" : "1";
    $("caption").textContent = fast ? fps + " fps · Playback starts at half speed. Capture intervals vary." + timing
        : stamp(source.start_s) + "–" + stamp(source.start_s + source.duration_s) + "  " + (source.caption || "");
    const start = fast ? 0 : source.start_s;
    draw(t ?? start);
    video.onloadedmetadata = () => {
        video.playbackRate = +$("speed").value;
        if (t != null) seek(t);
    };
    video.src = media(source.path);
}
function covers(s, t) {
    return s.kind === "clip" && t >= s.start_s && t < s.start_s + s.duration_s;
}
function seek(seconds) {
    const t = clamp(seconds);
    if (!active) { draw(t); return; }
    if (preferred?.kind === "clip") {
        if (covers(active, t)) {
            if (video.readyState < 1) {
                video.onloadedmetadata = () => { video.playbackRate = +$("speed").value; seek(t); };
            } else {
                video.currentTime = Math.min(video.duration, t - active.start_s);
            }
            draw(t);
            return;
        }
        const match = sources.find(s => covers(s, t));
        if (match) { select(match, t, true); return; }
        const fallback = sources.find(s => s.kind !== "clip");
        if (fallback) {
            if (active !== fallback) select(fallback, t, true);
            else if (fallback.kind === "stills") still(frameAt(t), t);
            else {
                const intact = frames.length && frames.length === run.frame_count;
                video.currentTime = intact ? frameAt(t) / fps : t / (duration || 1) * video.duration;
                draw(t);
            }
            $("caption").textContent = "No video clip covers " + stamp(t) + " (showing " + fallback.label + ").";
            return;
        }
        video.pause();
        $("caption").textContent = "No clip covers " + stamp(t) + ". Select a recording to resume.";
        draw(t);
        return;
    }
    if (active.kind === "stills") { still(frameAt(t), t); return; }
    if (video.readyState < 1) {
        video.onloadedmetadata = () => { video.playbackRate = +$("speed").value; seek(t); };
    } else if (active.kind === "fast") {
        const intact = frames.length && frames.length === run.frame_count;
        video.currentTime = intact ? frameAt(t) / fps : t / (duration || 1) * video.duration;
    } else {
        video.currentTime = Math.min(video.duration, t - active.start_s);
    }
    draw(t);
}
function recordings() {
    $("viewer").hidden = !sources.length;
    document.querySelector(".main").classList.toggle("single", $("journal").hidden || !sources.length);
    $("empty").hidden = sources.length || samples.length || !$("journal").hidden;
    $("frame").max = Math.max(0, frames.length - 1);
    $("frame").oninput = e => still(+e.target.value);
    $("speed").onchange = e => video.playbackRate = +e.target.value;
    video.onerror = () => { $("caption").textContent = "Unable to play this recording in this browser."; };
    video.ontimeupdate = () => {
        if (!video.readyState || !active || video.hidden) return;
        if (active.kind === "clip") draw(active.start_s + video.currentTime);
        else if (frames.length && frames.length === run.frame_count) {
            const i = Math.min(frames.length - 1, Math.floor(video.currentTime * fps));
            draw(frames[i].at_s);
        } else draw(duration * video.currentTime / (video.duration || 1));
    };
    for (const s of sources) {
        s.button = choice($("sources"), s.label, () => select(s));
    }
    if (sources.length) select(sources[0], frames.length ? duration : null);
    else draw(duration);
}

const plot = $("plot");
const orange = "#b65110", green = "#08705a";
const metrics = [
    {name:"Temperatures", unit:"°C", step:20, decimals:1, series:[
        ["temp_nozzle","Nozzle",orange], ["temp_bed","Bed",green],
        ["target_nozzle","Nozzle target",orange,true], ["target_bed","Bed target",green,true]
    ]},
    {name:"Fans", unit:"rpm", step:100, series:[["fan_hotend","Hotend",orange],["fan_print","Print",green]]},
    {name:"Z position", unit:"mm", step:0.1, decimals:2, series:[["axis_z","Z",green]]},
    {name:"Progress", unit:"%", step:25, series:[["progress","Progress",green]]}
];
let metric;
function telemetry() {
    for (const m of metrics) {
        m.series = m.series.filter(([key]) => samples.some(s => s[key] != null));
        if (!m.series.length) continue;
        let peak = m.step;
        for (const d of samples) for (const [key] of m.series) peak = Math.max(peak, d[key] ?? 0);
        m.top = Math.ceil(peak / (m.step * 4)) * m.step * 4;
        const button = choice($("metrics"), m.name, () => { metric = m; draw(cursor); });
        if (!metric) button.click();
    }
    $("telemetry").hidden = !samples.length;
    plot.hidden = !metric;
    $("time").max = duration;
    $("time").disabled = duration === 0;
    $("time").oninput = e => seek(+e.target.value);
    $("hint").textContent = sources.length ? "Select a time to see the nearest recording." : "Select a time to inspect a sample.";
    plot.onclick = e => seek(duration * (e.offsetX - 42) / Math.max(1, plot.clientWidth - 65));
    window.onresize = () => draw(cursor);
}

function draw(t) {
    cursor = clamp(t);
    if (!samples.length) return;
    const near = samples[nearest(samples, cursor, s => relative(s.timestamp_ms))];
    $("time").value = cursor;
    $("elapsed").textContent = stamp(cursor);
    $("state").textContent = near.state + (near.progress == null || metric?.name === "Progress"
        ? "" : "  ·  " + Math.round(near.progress) + "%");
    if (!metric || !plot.clientWidth) return;

    const w = plot.clientWidth, h = plot.clientHeight;
    const scale = Math.min(3, window.devicePixelRatio || 1);
    plot.width = w * scale;
    plot.height = h * scale;
    const ctx = plot.getContext("2d");
    ctx.scale(scale, scale);
    const x = at => 42 + (w - 65) * clamp(at) / (duration || 1);
    const y = v => 143 - v * 128 / metric.top;
    ctx.font = "12px system-ui";
    ctx.fillStyle = "#506963";
    ctx.strokeStyle = "#dce5df";
    for (let i = 0; i <= 4; i++) {
        const v = i * metric.top / 4;
        ctx.fillText(+v.toFixed(2), 0, y(v) + 4);
        ctx.beginPath();
        ctx.moveTo(42, y(v));
        ctx.lineTo(w - 23, y(v));
        ctx.stroke();
    }
    ctx.textAlign = "center";
    const ticks = Math.min(Math.floor(duration), Math.max(2, Math.floor(w / 115)));
    for (let i = 0; i <= ticks; i++) {
        const at = duration * i / (ticks || 1);
        ctx.fillText(stamp(at), x(at), 165);
    }
    $("values").replaceChildren();
    for (const [key,label,color,dashed] of metric.series) {
        const value = near[key] == null ? "—" : near[key].toFixed(metric.decimals || 0) + " " + metric.unit;
        add($("values"), "span", (dashed ? "┄ " : "● ") + label + " " + value).style.color = color;
        ctx.lineWidth = dashed ? 1.25 : 2.4;
        ctx.strokeStyle = ctx.fillStyle = color;
        ctx.setLineDash(dashed ? [5,4] : []);
        ctx.beginPath();
        let gap = true;
        for (const point of samples) {
            if (point[key] == null) { gap = true; continue; }
            const px = x(relative(point.timestamp_ms)), py = y(point[key]);
            if (gap) ctx.moveTo(px,py);
            else ctx.lineTo(px,py);
            gap = false;
        }
        ctx.stroke();
        if (near[key] != null && !dashed) {
            ctx.beginPath();
            ctx.arc(x(relative(near.timestamp_ms)), y(near[key]), 4, 0, 2 * Math.PI);
            ctx.fill();
        }
    }
    ctx.setLineDash([]);
    ctx.lineWidth = 1;
    ctx.strokeStyle = "#173b35";
    ctx.beginPath();
    ctx.moveTo(x(cursor), 7);
    ctx.lineTo(x(cursor), 144);
    ctx.stroke();
}

summary();
contributions();
telemetry();
recordings();
