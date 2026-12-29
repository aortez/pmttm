use std::fs;
use std::path::{Path, PathBuf};

use pmttm_review::{REVIEW_FILE, find_run, generate, set_content};
use serde_json::{Value, json};
use tempfile::tempdir;

fn recording(root: &Path, id: &str, start: i64) -> PathBuf {
    let dir = root.join("runs").join(id);
    fs::create_dir_all(dir.join("frames")).unwrap();
    let run = json!({
        "id":id, "file_name":"plate.gcode", "display_name":"Plate",
        "started_at_ms":start, "ended_at_ms":start+10000, "duration_s":10,
        "outcome":"stopped","final_progress":24.5, "frame_count":0,"sample_count":0,
        "timelapse_ready":false,"notes":[{"author":"A","timestamp_ms":start+15000,
            "text":"</script><script>throw 1</script>"}]
    });
    fs::write(dir.join("run.json"), run.to_string()).unwrap();
    dir
}

fn payload(html: &str) -> Value {
    let data = html
        .split_once("id=\"review\">")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    serde_json::from_str(data).unwrap()
}

#[test]
fn latest_uses_time_and_legacy_data_is_read_only() {
    let tmp = tempdir().unwrap();
    recording(tmp.path(), "zz", 10);
    let dir = recording(tmp.path(), "aa", 20);
    assert_eq!(find_run(tmp.path(), "latest").unwrap(), dir);
    for id in ["", "..", "../aa", "/aa", "a/b", r"a\b", "missing"] {
        assert!(find_run(tmp.path(), id).is_err());
    }
    let original = fs::read(dir.join("run.json")).unwrap();
    fs::write(dir.join("Review.html"), "handmade").unwrap();
    let report = generate(&dir, None).unwrap();
    let page = fs::read_to_string(&report.path).unwrap();
    assert!(report.warnings.is_empty());
    assert_eq!(payload(&page)["samples"], json!([]));
    assert!(!page.contains("<script>throw"));
    assert_eq!(
        payload(&page)["run"]["notes"][0]["text"],
        "</script><script>throw 1</script>"
    );
    assert_eq!(fs::read(dir.join("run.json")).unwrap(), original);
    assert_eq!(
        fs::read_to_string(dir.join("Review.html")).unwrap(),
        "handmade"
    );
    generate(&dir, None).unwrap();
    fs::write(dir.join(REVIEW_FILE), "custom file").unwrap();
    assert!(generate(&dir, None).is_err());
    assert_eq!(
        fs::read_to_string(dir.join(REVIEW_FILE)).unwrap(),
        "custom file"
    );
}

#[test]
fn contributors_can_update_independently_and_bad_input_cannot_erase_good_data() {
    let tmp = tempdir().unwrap();
    let dir = recording(tmp.path(), "part", 100);
    fs::write(
        dir.join("review.json"),
        r#"{"project":"Kitchen","title":"Base"}"#,
    )
    .unwrap();
    set_content(&dir, "20-fit", br#"{"sections":[{"heading":"Fit"}]}"#).unwrap();
    set_content(&dir, "10-model", br#"{"title":"Initial"}"#).unwrap();
    set_content(&dir, "10-model", br#"{"title":"Updated","sections":[{"heading":"Build","table":{"columns":["A"],"rows":[["3"]]}}],"markers":[{"at_s":1.1,"label":"Bed","text":"Heating"}]}"#).unwrap();
    for bad in [
        r#"{"clips":[{"start_s":0,"duration_s":0,"path":"bad.mp4","label":"video"}]}"#,
        r#"{"sections":[{"heading":"Bad","image":{"path":"../x.jpg","alt":"x"}}]}"#,
        r#"{"sections":[{"heading":"Bad","links":[{"label":"link","url":"javascript:alert(0)"}]}]}"#,
        r#"{"sections":[{"heading":"Bad","table":{"columns":["one"],"rows":[["A","B"]]}}]}"#,
        r#"{"sections":[{"heading":"Bad","at_s":-1}]}"#,
        r#"{"titel":"Typo"}"#,
        r#"{"markers":[],"#,
    ] {
        assert!(set_content(&dir, "10-model", bad.as_bytes()).is_err());
    }
    assert!(set_content(&dir, "../override", b"{}").is_err());
    fs::write(dir.join("review.d/other.json"), "oops").unwrap();
    let review = generate(&dir, None).unwrap();
    assert_eq!(review.warnings.len(), 1);
    let page = payload(&fs::read_to_string(&review.path).unwrap());
    let extra = &page["content"];
    assert_eq!(extra["project"], "Kitchen");
    assert_eq!(extra["title"], "Updated");
    assert_eq!(extra["sections"][0]["heading"], "Build");
    assert_eq!(extra["sections"][1]["heading"], "Fit");
    assert_eq!(extra["markers"][0]["at_s"], 1.1);
    assert_eq!(page["run"]["notes"].as_array().unwrap().len(), 1);
}

#[test]
fn embedded_export_deduplicates_media_and_preserves_irregular_frame_times() {
    let tmp = tempdir().unwrap();
    let dir = recording(tmp.path(), "photo", 500);
    let mut meta: Value = serde_json::from_slice(&fs::read(dir.join("run.json")).unwrap()).unwrap();
    meta["frame_count"] = json!(2);
    meta["sample_count"] = json!(1);
    meta["timelapse_ready"] = json!(true);
    fs::write(dir.join("run.json"), meta.to_string()).unwrap();
    fs::write(dir.join("frames/frame_000002.jpg"), "second").unwrap();
    fs::write(dir.join("frames/frame_000001.jpg"), "first").unwrap();
    fs::write(dir.join("timelapse.mp4"), "video").unwrap();
    fs::write(dir.join("clip 1.mp4"), "clip").unwrap();
    fs::write(
        dir.join("telemetry.ndjson"),
        "{\"timestamp_ms\":1000,\"state\":\"PAUSED\",\"temp_bed\":null}\n{",
    )
    .unwrap();
    let old = generate(&dir, None).unwrap();
    assert_eq!(old.warnings.len(), 1);
    assert_eq!(
        payload(&fs::read_to_string(old.path).unwrap())["estimated_times"],
        true
    );
    fs::write(
        dir.join("frames.ndjson"),
        concat!(
            "{\"name\":\"frame_000001.jpg\",\"timestamp_ms\":600}\n",
            "{\"name\":\"frame_000002.jpg\",\"timestamp_ms\":8360}\n"
        ),
    )
    .unwrap();
    set_content(&dir,"test",br#"{"sections":[{"heading":"Original","image":{"path":"frames/frame_000001.jpg","alt":"detail"}}],"clips":[{"path":"clip 1.mp4","label":"Side camera","start_s":0,"duration_s":2}]}"#).unwrap();
    let target = tmp.path().join("review.html");
    generate(&dir, Some(&target)).unwrap();
    let html = fs::read_to_string(&target).unwrap();
    let page = payload(&html);
    assert_eq!(page["samples"][0]["state"], "PAUSED");
    assert_eq!(page["frames"][0]["at_s"], 0.1);
    assert_eq!(page["frames"][1]["at_s"], 7.86);
    assert_eq!(page["estimated_times"], false);
    assert_eq!(page["timelapse_fps"], 12);
    assert_eq!(
        html.matches(r#"<script type="application/octet-stream""#)
            .count(),
        4
    );
    assert_eq!(html.matches("Zmlyc3Q=").count(), 1);
    assert!(generate(&dir, Some(&target)).is_err());
    assert_eq!(fs::read_to_string(target).unwrap(), html);
}

#[cfg(unix)]
#[test]
fn linked_files_cannot_escape_the_run() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let dir = recording(tmp.path(), "part", 10);
    fs::write(tmp.path().join("private.jpg"), b"private").unwrap();
    symlink(tmp.path(), dir.join("other")).unwrap();
    symlink(tmp.path().join("private.jpg"), dir.join("linked.jpg")).unwrap();
    for file in [
        "linked.jpg",
        "other/private.jpg",
        "../private.jpg",
        "https://example.org/private.jpg",
    ] {
        let input = json!({"sections":[{"heading":"Image","image":{"path":file,"alt":"x"}}]});
        assert!(set_content(&dir, "test", input.to_string().as_bytes()).is_err());
    }
    symlink(tmp.path(), dir.join("review.d")).unwrap();
    assert!(set_content(&dir, "abort", b"{}").is_err());
    assert!(!tmp.path().join("abort.json").exists());
}

#[test]
fn recorded_video_segments_render_stall_gap_markers_and_embed_cleanly() {
    let tmp = tempdir().unwrap();
    let dir = recording(tmp.path(), "vidrun", 10_000);
    let mut meta: Value = serde_json::from_slice(&fs::read(dir.join("run.json")).unwrap()).unwrap();
    meta["ended_at_ms"] = json!(70_000);
    meta["duration_s"] = json!(60);
    meta["video_ready"] = json!(true);
    meta["video_segments"] = json!(2);
    fs::write(dir.join("run.json"), meta.to_string()).unwrap();

    fs::create_dir_all(dir.join("video")).unwrap();
    fs::write(dir.join("video/segment_001.mp4"), b"mp4-seg-1").unwrap();
    fs::write(dir.join("video/segment_002.mp4"), b"mp4-seg-2").unwrap();
    fs::write(
        dir.join("video.ndjson"),
        concat!(
            "{\"path\":\"video/segment_001.mp4\",\"started_at_ms\":10000,\"ended_at_ms\":20000,\"duration_s\":10.0,\"fps\":5,\"frame_count\":50,\"source_frame_count\":50,\"end_reason\":\"camera_stall\"}\n",
            "{\"path\":\"video/segment_002.mp4\",\"started_at_ms\":40000,\"ended_at_ms\":70000,\"duration_s\":30.0,\"fps\":5,\"frame_count\":150,\"source_frame_count\":150,\"end_reason\":\"print_ended\"}\n"
        ),
    )
    .unwrap();

    let local = generate(&dir, None).unwrap();
    assert!(local.warnings.is_empty());
    let html = fs::read_to_string(&local.path).unwrap();
    let page = payload(&html);
    assert_eq!(page["videos"].as_array().unwrap().len(), 2);
    assert_eq!(page["videos"][0]["label"], "Video 1");
    assert_eq!(page["videos"][0]["start_s"], 0.0);
    assert_eq!(page["videos"][0]["duration_s"], 10.0);
    assert_eq!(page["videos"][1]["label"], "Video 2");
    assert_eq!(page["videos"][1]["start_s"], 30.0);
    assert_eq!(page["videos"][1]["duration_s"], 30.0);

    let markers = page["video_markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0]["label"], "Camera gap");
    assert_eq!(markers[0]["at_s"], 10.0);
    assert!(markers[0]["text"].as_str().unwrap().contains("20.0 s"));

    let export = tmp.path().join("portable-video.html");
    generate(&dir, Some(&export)).unwrap();
    let exported = fs::read_to_string(&export).unwrap();
    assert_eq!(
        exported
            .matches(r#"<script type="application/octet-stream""#)
            .count(),
        2
    );
}

#[test]
fn health_alerts_ndjson_renders_timeline_markers() {
    let tmp = tempdir().unwrap();
    let dir = recording(tmp.path(), "alertrun", 10_000);
    fs::write(
        dir.join("alerts.ndjson"),
        "{\"id\":\"vision_anomaly-1\",\"kind\":\"vision_anomaly\",\"severity\":\"critical\",\"message\":\"Vision check (air_printing, 92%): No part growth\",\"suggested_action\":null,\"detected_at_ms\":15000,\"updated_at_ms\":15000,\"active\":true,\"acknowledged\":false,\"auto_paused\":true,\"confidence\":0.92}\n",
    )
    .unwrap();
    let report = generate(&dir, None).unwrap();
    assert!(report.warnings.is_empty());
    let page = payload(&fs::read_to_string(&report.path).unwrap());
    let markers = page["alert_markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0]["label"], "Critical alert");
    assert_eq!(markers[0]["at_s"], 5.0);
    assert!(
        markers[0]["text"]
            .as_str()
            .unwrap()
            .contains("(auto-paused)")
    );
}
