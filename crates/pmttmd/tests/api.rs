use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use pmttm_core::{AddNoteRequest, PmttmClient, RunOutcome, SafetyUpdateRequest, StartPrintRequest};
use pmttmd::backend::MockPrinterBackend;
use pmttmd::camera::{CameraHub, CameraSource};
use pmttmd::recorder::RunRecorder;
use pmttmd::server::{AppState, router};
use reqwest::StatusCode;
use tokio::net::TcpListener;

async fn spawn_test_daemon(
    progress_per_poll: f64,
) -> (PmttmClient, Arc<AppState>, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(progress_per_poll));
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));
    let recorder = RunRecorder::new(tmp.path()).expect("recorder");
    let state = AppState::new(backend, camera, recorder);
    state.refresh_poll().await.expect("initial poll");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let app = router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = PmttmClient::new(format!("http://{addr}")).expect("client");
    (client, state, tmp)
}

async fn wait_for_review(dir: &std::path::Path, expected: &str) {
    let path = dir.join(pmttm_review::REVIEW_FILE);
    for _ in 0..100 {
        if std::fs::read_to_string(&path).is_ok_and(|page| page.contains(expected)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("{} did not contain {expected}", path.display());
}

#[tokio::test]
async fn safety_gate_and_full_recorded_print_lifecycle() {
    let (client, state, tmp) = spawn_test_daemon(20.0).await;

    let health = client.health().await.expect("health");
    assert_eq!(health.status, "ok");
    assert_eq!(health.backend, "mock");
    assert!(health.printer_reachable);

    let files = client.list_files(None).await.expect("files");
    assert!(files.files.len() >= 2);

    // Upload a new test .bgcode file.
    let up = client
        .upload_file("cube.bgcode", Bytes::from_static(b"BGCO_TEST_DATA"), true)
        .await
        .expect("upload");
    assert_eq!(up.remote_path, "cube.bgcode");
    assert_eq!(up.bytes, 14);

    // Snapshot returns a genuine JPEG payload.
    let snap = client.snapshot().await.expect("snapshot");
    assert!(snap.starts_with(&[0xFF, 0xD8]));
    assert!(snap.ends_with(&[0xFF, 0xD9]));

    // Disarmed start is refused with 403.
    let err = client
        .start_print(&StartPrintRequest {
            path: "cube.bgcode".into(),
            bed_clear: true,
        })
        .await
        .expect_err("disarmed must fail");
    match err {
        pmttm_core::ClientError::Api { status, .. } => assert_eq!(status, StatusCode::FORBIDDEN),
        other => panic!("unexpected error: {other}"),
    }

    // Arming without confirming bed_clear is refused with 409.
    let safety = client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: None,
        })
        .await
        .expect("arm");
    assert!(safety.armed);

    let err = client
        .start_print(&StartPrintRequest {
            path: "cube.bgcode".into(),
            bed_clear: false,
        })
        .await
        .expect_err("missing bed_clear must fail");
    match err {
        pmttm_core::ClientError::Api { status, .. } => assert_eq!(status, StatusCode::CONFLICT),
        other => panic!("unexpected error: {other}"),
    }

    // Armed + bed_clear starts the print and opens an active recording run.
    let started = client
        .start_print(&StartPrintRequest {
            path: "cube.bgcode".into(),
            bed_clear: true,
        })
        .await
        .expect("start print");
    assert!(started.ok);

    let st = client.status().await.expect("status");
    assert_eq!(st.printer.state, "PRINTING");
    let rec = st.recording.expect("active recording");
    let run_id = rec.run_id.clone();

    // Pause and resume round-trip.
    client.pause_job().await.expect("pause");
    assert_eq!(client.status().await.expect("st").printer.state, "PAUSED");
    client.resume_job().await.expect("resume");
    assert_eq!(client.status().await.expect("st").printer.state, "PRINTING");

    // Advance mock polls to completion.
    for _ in 0..4 {
        state.refresh_poll().await.expect("poll");
    }
    let final_st = client.status().await.expect("final status");
    assert_eq!(final_st.printer.state, "FINISHED");
    assert!(final_st.recording.is_none());

    // Wait briefly for background ffmpeg timelapse stitching to complete.
    let mut detail = client.get_run(&run_id).await.expect("run detail");
    for _ in 0..20 {
        if detail.run.timelapse_ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        detail = client.get_run(&run_id).await.expect("run detail");
    }
    assert_eq!(detail.run.outcome, RunOutcome::Finished);
    assert!(detail.run.frame_count >= 2);
    assert!(!detail.frames.is_empty());
    assert!(
        detail.run.timelapse_ready,
        "expected timelapse.mp4 to stitch"
    );
    let dir = tmp.path().join("runs").join(&run_id);
    wait_for_review(&dir, r#""timelapse_fps":12"#).await;
    let times = std::fs::read_to_string(dir.join("frames.ndjson")).unwrap();
    let names: Vec<_> = times
        .lines()
        .map(|line| {
            let capture = serde_json::from_str::<pmttm_core::FrameTime>(line).unwrap();
            assert!(capture.timestamp_ms > 0);
            capture.name
        })
        .collect();
    assert_eq!(names, detail.frames);

    let telem = client.get_telemetry(&run_id).await.expect("telemetry");
    assert!(telem.points.len() >= 2);

    let updated = client
        .add_note(
            &run_id,
            &AddNoteRequest {
                author: Some("operator".into()),
                text: "clean first layer".into(),
                outcome: None,
                rating: Some(5),
            },
        )
        .await
        .expect("add note");
    assert_eq!(updated.rating, Some(5));
    assert_eq!(updated.notes.len(), 1);
    assert_eq!(updated.notes[0].text, "clean first layer");
    wait_for_review(&dir, "clean first layer").await;

    let runs = client.list_runs().await.expect("list runs");
    assert_eq!(runs.runs.len(), 1);
    assert_eq!(runs.runs[0].id, run_id);
}

#[tokio::test]
async fn stop_is_allowed_even_when_disarmed() {
    let (client, state, _tmp) = spawn_test_daemon(10.0).await;

    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: Some(true),
        })
        .await
        .expect("arm");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: false,
        })
        .await
        .expect("start");

    // Disarm while printing; emergency stop must still succeed.
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(false),
            bed_clear: None,
        })
        .await
        .expect("disarm");
    let stopped = client.stop_job().await.expect("emergency stop");
    assert!(stopped.ok);
    state.refresh_poll().await.expect("poll");

    let runs = client.list_runs().await.expect("runs");
    assert_eq!(runs.runs.len(), 1);
    assert_eq!(runs.runs[0].outcome, RunOutcome::Stopped);
}

#[tokio::test]
async fn camera_free_print_still_gets_a_review() {
    let tmp = tempfile::tempdir().unwrap();
    let recorder = RunRecorder::new(tmp.path()).unwrap();
    let camera = CameraHub::new(CameraSource::Disabled, Duration::from_secs(30));
    let mut poll = pmttmd::backend::PrinterPoll {
        printer: pmttm_core::PrinterStatus::default(),
        job: None,
        storage: pmttm_core::StorageInfo::default(),
    };
    poll.printer.state = "PRINTING".into();
    recorder.on_poll(&poll, &camera).await;
    let id = recorder.active_summary().await.unwrap().run_id;
    let dir = tmp.path().join("runs").join(&id);
    pmttm_review::set_content(&dir, "operator", br#"{"title":"No camera here"}"#).unwrap();
    poll.printer.state = "ERROR".into();
    recorder.on_poll(&poll, &camera).await;
    wait_for_review(&dir, "No camera here").await;
    let run = recorder.get_run(&id).unwrap().run;
    assert_eq!(run.outcome, RunOutcome::Failed);
    assert_eq!(run.frame_count, 0);
    assert!(!run.timelapse_ready);
}

#[tokio::test]
async fn attention_without_job_does_not_create_spurious_run() {
    let tmp = tempfile::tempdir().unwrap();
    let recorder = RunRecorder::new(tmp.path()).unwrap();
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));

    for state in ["ATTENTION", "PAUSED", "BUSY", "IDLE"] {
        let mut poll = pmttmd::backend::PrinterPoll {
            printer: pmttm_core::PrinterStatus::default(),
            job: None,
            storage: pmttm_core::StorageInfo::default(),
        };
        poll.printer.state = state.into();
        poll.printer.target_nozzle = Some(215.0);
        poll.printer.axis_z = Some(168.1);
        recorder.on_poll(&poll, &camera).await;
    }

    assert!(recorder.active_summary().await.is_none());
    assert!(recorder.list_runs().is_empty());
}

#[tokio::test]
async fn pre_print_probing_oscillations_and_final_park_do_not_spam_frames_or_pollute_max_z() {
    let tmp = tempfile::tempdir().unwrap();
    let recorder = RunRecorder::new(tmp.path()).unwrap();
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));

    let make_poll = |state: &str, progress: f64, axis_z: f64| pmttmd::backend::PrinterPoll {
        printer: pmttm_core::PrinterStatus {
            state: state.into(),
            axis_z: Some(axis_z),
            ..Default::default()
        },
        job: Some(pmttm_core::ActiveJob {
            id: 42,
            state: state.into(),
            progress,
            time_remaining_s: Some(1200),
            time_printing_s: Some(60),
            file_name: Some("bracket.bgcode".into()),
            display_name: Some("bracket.bgcode".into()),
            file_path: Some("/usb/bracket.bgcode".into()),
            size_bytes: Some(1024),
        }),
        storage: pmttm_core::StorageInfo::default(),
    };

    // Real CORE One+ warmup/homing/probing Z swings at progress=0%.
    for z in [168.1, 2.0, 40.0, 2.0, -1.2, -1.0, 9.1, 5.0, 0.6, 0.2] {
        recorder
            .on_poll(&make_poll("PRINTING", 0.0, z), &camera)
            .await;
    }
    let active = recorder.active_summary().await.expect("active run");
    let run_id = active.run_id.clone();
    assert_eq!(active.frame_count, 1, "only initial frame during probing");

    // Printing layers advance monotonically; brief Z-hop down and back up doesn't pollute max_z;
    // final bed park to Z=168.1 is ignored as a layer jump.
    for (progress, z) in [
        (1.0, 0.2),
        (5.0, 0.4),
        (6.0, 0.2),
        (7.0, 0.4),
        (10.0, 0.6),
        (100.0, 168.1),
    ] {
        recorder
            .on_poll(&make_poll("PRINTING", progress, z), &camera)
            .await;
    }
    recorder
        .on_poll(&make_poll("FINISHED", 100.0, 168.1), &camera)
        .await;

    let run = recorder.get_run(&run_id).unwrap().run;
    assert_eq!(run.outcome, RunOutcome::Finished);
    assert_eq!(run.max_z, Some(0.6));
}

#[tokio::test]
async fn purge_descent_at_one_percent_does_not_lock_out_short_print_layers() {
    let tmp = tempfile::tempdir().unwrap();
    let recorder = RunRecorder::new(tmp.path()).unwrap();
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));

    let make_poll = |state: &str, progress: f64, axis_z: f64, target_nozzle: f64| {
        pmttmd::backend::PrinterPoll {
            printer: pmttm_core::PrinterStatus {
                state: state.into(),
                axis_z: Some(axis_z),
                target_nozzle: Some(target_nozzle),
                ..Default::default()
            },
            job: Some(pmttm_core::ActiveJob {
                id: 12,
                state: state.into(),
                progress,
                time_remaining_s: Some(600),
                time_printing_s: Some(60),
                file_name: Some("spacer.bgcode".into()),
                display_name: Some("spacer.bgcode".into()),
                file_path: Some("/usb/spacer.bgcode".into()),
                size_bytes: Some(1024),
            }),
            storage: pmttm_core::StorageInfo::default(),
        }
    };

    // Preheat at Z=15.0, then progress ticks to 1% mid-descent through purge Z=7.0
    // (and even a paused clearance sample), then descends to layer 1 (Z=0.2) and
    // prints 16 layers up to Z=3.2 before cooling lift to Z=4.2 and park to Z=168.0.
    for (progress, z, target) in [
        (0.0, 267.7, 170.0),
        (0.0, 15.0, 230.0),
        (1.0, 7.0, 230.0),
        (3.0, 0.2, 230.0),
        (16.0, 0.4, 230.0),
        (24.0, 0.6, 225.0),
        (98.0, 3.2, 225.0),
        (99.0, 4.2, 0.0),
        (100.0, 168.0, 0.0),
    ] {
        recorder
            .on_poll(&make_poll("PRINTING", progress, z, target), &camera)
            .await;
    }
    let active = recorder.active_summary().await.expect("active run");
    let run_id = active.run_id.clone();
    recorder
        .on_poll(&make_poll("FINISHED", 100.0, 167.7, 0.0), &camera)
        .await;

    let run = recorder.get_run(&run_id).unwrap().run;
    assert_eq!(run.outcome, RunOutcome::Finished);
    assert_eq!(run.max_z, Some(3.2));
}

#[tokio::test]
async fn udp_metrics_populates_filament_sensors_and_xy_position() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(10.0));
    let camera = CameraHub::new(CameraSource::Disabled, Duration::from_secs(30));
    let recorder = RunRecorder::new(tmp.path()).expect("recorder");
    let metrics = pmttmd::metrics::MetricsHub::bind("127.0.0.1:0".parse().unwrap())
        .await
        .expect("bind udp");
    let udp_addr = metrics.local_addr().expect("udp local addr");
    let state = AppState::with_metrics(backend, camera, recorder, metrics);
    state.refresh_poll().await.expect("initial poll");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.expect("serve");
    });

    let sender = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("sender");
    let payload = concat!(
        "<14>1 - prusa buddy - - [metrics@64164 v=\"5\" msg=\"1\" tm=\"100\"] \n",
        "fsensor,n=0 v=\"HAS_FILAMENT\" 100\n",
        "side_fsensor,n=0 v=\"HA\" 100\n",
        "ipos_x v=125.4 100\n",
        "ipos_y v=88.2 100\n",
        "loadcell v=-14.5 100\n",
    );
    sender.send_to(payload.as_bytes(), udp_addr).await.unwrap();

    let client = PmttmClient::new(format!("http://{addr}")).expect("client");
    let mut status = client.status().await.expect("status");
    for _ in 0..20 {
        if status.metrics.as_ref().is_some_and(|m| m.packet_count > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        status = client.status().await.expect("status");
    }

    let m = status.metrics.expect("metrics present");
    assert!(m.configured);
    assert_eq!(m.packet_count, 1);
    assert_eq!(m.filament_loaded, Some(true));
    assert_eq!(m.side_filament_loaded, Some(true));
    assert_eq!(m.loadcell, Some(-14.5));
    assert_eq!(m.pos_x, Some(125.4));
    assert_eq!(m.pos_y, Some(88.2));
    assert_eq!(status.printer.axis_x, Some(125.4));
    assert_eq!(status.printer.axis_y, Some(88.2));
}

#[test]
fn inspect_bed_gcode_never_heats_extrudes_or_probes_z() {
    let gcode = pmttmd::server::build_inspect_bed_gcode(Some(15.0), Some(150.0), None, Some(0.4));
    assert!(gcode.contains("M17"));
    assert!(gcode.contains("M862.1 P0.4 A0 F1"));
    assert!(gcode.contains("M862.3 P \"COREONE\""));
    assert!(gcode.contains("M862.5 P2"));
    assert!(gcode.contains("M862.6 P\"Input shaper\""));
    assert!(gcode.contains("G28 X Y"));
    assert!(gcode.contains("G0 X240 Y210"));
    assert!(gcode.contains("G0 Z150.0"));
    assert!(gcode.contains("M84"));
    for forbidden in ["M104", "M109", "M140", "M190", "G28 Z", "G28\n", " E"] {
        assert!(
            !gcode.contains(forbidden),
            "inspect-bed gcode must not contain {forbidden:?}:\n{gcode}"
        );
    }

    // Never reduces Z clearance when bed is already lowered.
    let lowered =
        pmttmd::server::build_inspect_bed_gcode(Some(168.1), Some(150.0), None, Some(0.4));
    assert!(!lowered.contains("G0 Z"));
}

#[tokio::test]
async fn inspect_bed_requires_arming_and_does_not_create_recorded_run() {
    let (client, state, _tmp) = spawn_test_daemon(50.0).await;

    // Refused when disarmed.
    let err = client
        .inspect_bed(&pmttm_core::InspectBedRequest::default())
        .await
        .expect_err("disarmed inspect-bed must fail");
    match err {
        pmttm_core::ClientError::Api { status, .. } => assert_eq!(status, StatusCode::FORBIDDEN),
        other => panic!("unexpected error: {other}"),
    }

    // Armed without bed_clear succeeds and does not pollute recorded runs.
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: None,
        })
        .await
        .expect("arm");
    let resp = client
        .inspect_bed(&pmttm_core::InspectBedRequest {
            target_z: Some(150.0),
            model: None,
        })
        .await
        .expect("inspect-bed");
    assert!(resp.ok);

    for _ in 0..3 {
        state.refresh_poll().await.expect("poll");
    }
    assert!(client.list_runs().await.expect("runs").runs.is_empty());
}

#[tokio::test]
async fn recorded_print_with_video_records_segments_and_serves_http_and_review() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(35.0));
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));
    let recorder = RunRecorder::with_video(
        tmp.path(),
        pmttmd::video::VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: None,
        },
    )
    .expect("recorder with video");
    let state = AppState::new(backend, camera, recorder);
    state.refresh_poll().await.expect("initial poll");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let app = router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let base_url = format!("http://{addr}");
    let client = PmttmClient::new(&base_url).expect("client");
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: Some(true),
        })
        .await
        .expect("arm");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start print");

    let active = client.status().await.expect("active status");
    assert!(
        active
            .recording
            .as_ref()
            .is_some_and(|rec| rec.video_recording)
    );

    // Let the mock camera emit frames across ~1.2s while the print progresses to completion.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        state.refresh_poll().await.expect("poll");
    }

    let runs = client.list_runs().await.expect("runs").runs;
    assert_eq!(runs.len(), 1);
    let run_id = runs[0].id.clone();

    // Wait for background video finalization + review rebuild.
    let mut detail = client.get_run(&run_id).await.expect("detail");
    for _ in 0..60 {
        if detail.run.video_ready && !detail.video_segments.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        detail = client.get_run(&run_id).await.expect("detail");
    }

    assert!(detail.run.video_ready, "expected video_ready=true");
    assert_eq!(detail.run.video_segments, 1);
    assert_eq!(detail.video_segments.len(), 1);
    assert_eq!(detail.video_segments[0].path, "video/segment_001.mp4");
    assert_eq!(detail.video_segments[0].end_reason, "print_ended");

    // Verify HTTP video segment streaming endpoint returns valid MP4 bytes + Accept-Ranges.
    let http = reqwest::Client::new();
    let seg_url = format!("{base_url}/api/v1/runs/{run_id}/video/segment_001.mp4");
    let resp = http.get(&seg_url).send().await.expect("GET video segment");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("video/mp4")
    );
    assert_eq!(
        resp.headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    let full_bytes = resp.bytes().await.expect("video bytes");
    assert!(full_bytes.len() > 256, "MP4 body should be non-empty");

    // Verify single-range HTTP 206 Partial Content and 416 Range Not Satisfiable.
    let partial = http
        .get(&seg_url)
        .header(reqwest::header::RANGE, "bytes=0-15")
        .send()
        .await
        .expect("GET partial range");
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        partial
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-15/{}", full_bytes.len()).as_str())
    );
    assert_eq!(
        &partial.bytes().await.expect("partial bytes")[..],
        &full_bytes[..16]
    );

    let suffix = http
        .get(&seg_url)
        .header(reqwest::header::RANGE, "bytes=-10")
        .send()
        .await
        .expect("GET suffix range");
    assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        &suffix.bytes().await.expect("suffix bytes")[..],
        &full_bytes[full_bytes.len() - 10..]
    );

    let oob = http
        .get(&seg_url)
        .header(reqwest::header::RANGE, "bytes=99999999-")
        .send()
        .await
        .expect("GET out-of-range");
    assert_eq!(oob.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    // Path traversal, hidden temp file, and symlink rejection.
    let bad = http
        .get(format!(
            "{base_url}/api/v1/runs/{run_id}/video/.segment_001.tmp.mp4"
        ))
        .send()
        .await
        .expect("GET hidden segment");
    assert_eq!(bad.status(), StatusCode::NOT_FOUND);

    #[cfg(unix)]
    {
        let secret = tmp.path().join("outside.mp4");
        std::fs::write(&secret, b"secret-outside-run").expect("write outside");
        let link = tmp
            .path()
            .join("runs")
            .join(&run_id)
            .join("video/linked.mp4");
        std::os::unix::fs::symlink(&secret, &link).expect("symlink");
        let sym_resp = http
            .get(format!("{base_url}/api/v1/runs/{run_id}/video/linked.mp4"))
            .send()
            .await
            .expect("GET symlink");
        assert_eq!(sym_resp.status(), StatusCode::NOT_FOUND);
    }

    // Offline review includes the recorded video segment.
    let run_dir = tmp.path().join("runs").join(&run_id);
    wait_for_review(&run_dir, "video/segment_001.mp4").await;
}

#[tokio::test]
async fn coordinated_shutdown_closes_mjpeg_prevents_duplicate_runs_and_awaits_finalizers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(10.0));
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));
    let recorder = RunRecorder::with_video(
        tmp.path(),
        pmttmd::video::VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: None,
        },
    )
    .expect("recorder");
    let state = AppState::new(backend, camera, recorder);
    state.refresh_poll().await.expect("initial poll");

    let poller = Arc::clone(&state).spawn_poller(Duration::from_millis(200));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let serve_state = Arc::clone(&state);
    let mut serve_shutdown = state.subscribe_shutdown();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router(serve_state))
            .with_graceful_shutdown(async move {
                let _ = serve_shutdown.changed().await;
            })
            .await
            .expect("serve");
    });

    let base_url = format!("http://{addr}");
    let client = PmttmClient::new(&base_url).expect("client");
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: Some(true),
        })
        .await
        .expect("arm");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start");

    // Open a long-lived MJPEG viewer stream while recording is active.
    let mut mjpeg_resp = reqwest::Client::new()
        .get(format!("{base_url}/api/v1/camera/mjpeg"))
        .send()
        .await
        .expect("connect mjpeg");
    assert_eq!(mjpeg_resp.status(), StatusCode::OK);
    let first_chunk = tokio::time::timeout(Duration::from_secs(3), mjpeg_resp.chunk())
        .await
        .expect("mjpeg chunk")
        .expect("chunk ok");
    assert!(first_chunk.is_some());

    // Record for ~600ms, then trigger coordinated shutdown while MJPEG & poller are live.
    tokio::time::sleep(Duration::from_millis(600)).await;
    state.trigger_shutdown();

    tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(Some(_)) = mjpeg_resp.chunk().await {}
        server_task.await.expect("server join");
        poller.await.expect("poller join");
        state.recorder.shutdown().await;
    })
    .await
    .expect("coordinated shutdown should complete promptly");

    let runs = state.recorder.list_runs();
    assert_eq!(runs.len(), 1, "shutdown must not create duplicate runs");
    let detail = state.recorder.get_run(&runs[0].id).expect("detail");
    assert!(
        detail.run.video_ready,
        "active video must be published on shutdown"
    );
    assert_eq!(detail.video_segments.len(), 1);
    assert!(
        tmp.path()
            .join("runs")
            .join(&runs[0].id)
            .join(pmttm_review::REVIEW_FILE)
            .is_file(),
        "review HTML must be generated before shutdown completes"
    );
}

#[tokio::test]
async fn shutdown_immediately_after_stop_awaits_in_flight_finalizer_and_job_switch_bounds() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(10.0));
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));
    let recorder = RunRecorder::with_video(
        tmp.path(),
        pmttmd::video::VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: None,
        },
    )
    .expect("recorder");
    let state = AppState::new(backend, camera, recorder);
    state.refresh_poll().await.expect("initial poll");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let app = router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = PmttmClient::new(format!("http://{addr}")).expect("client");
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: Some(true),
        })
        .await
        .expect("arm");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start run 1");
    tokio::time::sleep(Duration::from_millis(600)).await;
    client.stop_job().await.expect("stop run 1");

    // Start run 2 shortly after stopping run 1 while camera is hot.
    tokio::time::sleep(Duration::from_millis(250)).await;
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start run 2");
    tokio::time::sleep(Duration::from_millis(600)).await;
    client.stop_job().await.expect("stop run 2");

    // Immediately call shutdown without sleeping for background finalizers.
    state.recorder.shutdown().await;

    let runs = state.recorder.list_runs();
    assert_eq!(runs.len(), 2, "expected two distinct runs");
    for run in &runs {
        let detail = state.recorder.get_run(&run.id).expect("detail");
        assert!(detail.run.video_ready, "run {} video must be ready", run.id);
        assert_eq!(detail.video_segments.len(), 1);
        assert!(
            detail.video_segments[0].started_at_ms >= run.started_at_ms,
            "video segment must never start before its run started"
        );
        assert!(
            tmp.path()
                .join("runs")
                .join(&run.id)
                .join(pmttm_review::REVIEW_FILE)
                .is_file(),
            "review HTML must exist for run {}",
            run.id
        );
    }
}

#[tokio::test]
async fn health_watcher_vision_check_alerts_ack_and_opt_in_auto_pause() {
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Local mock OpenAI-compatible VLM server returning critical air-printing verdicts
    // and counting how many image_url attachments were sent on each check.
    let vlm_calls = Arc::new(AtomicUsize::new(0));
    let image_counts = Arc::new(tokio::sync::Mutex::new(Vec::<usize>::new()));
    let calls_bg = Arc::clone(&vlm_calls);
    let imgs_bg = Arc::clone(&image_counts);

    let vlm_router = axum::Router::new().route(
        "/v1/chat/completions",
        post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let calls_bg = Arc::clone(&calls_bg);
            let imgs_bg = Arc::clone(&imgs_bg);
            async move {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                let n_imgs = body["messages"][0]["content"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter(|item| item["type"] == "image_url")
                            .count()
                    })
                    .unwrap_or(0);
                imgs_bg.lock().await.push(n_imgs);
                axum::Json(serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": "{\"status\":\"critical\",\"issue\":\"air_printing\",\"confidence\":0.92,\"summary\":\"Nozzle climbed without visible layer growth\"}"
                        }
                    }]
                }))
            }
        }),
    );
    let vlm_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind vlm");
    let vlm_addr = vlm_listener.local_addr().expect("vlm addr");
    tokio::spawn(async move {
        axum::serve(vlm_listener, vlm_router)
            .await
            .expect("vlm serve");
    });

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(5.0));
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));
    let recorder = RunRecorder::new(tmp.path()).expect("recorder");
    let health = Arc::new(
        pmttmd::health::HealthWatcher::new(pmttmd::health::HealthWatchConfig {
            auto_pause_on_critical: true,
            vision: Some(pmttmd::health::VisionCheckConfig {
                endpoint_url: format!("http://{vlm_addr}"),
                model: "mock-vl".into(),
                api_key: None,
                interval: Duration::from_secs(3600),
                min_progress: 2.0,
                min_confidence: 0.7,
                confirm_count: 2,
            }),
            ..Default::default()
        })
        .expect("health watcher"),
    );
    let state = AppState::with_all(
        backend,
        camera,
        recorder,
        pmttmd::metrics::MetricsHub::disabled(),
        health,
    );
    state.refresh_poll().await.expect("initial poll");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let state_for_test = Arc::clone(&state);
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.expect("serve");
    });

    let client = PmttmClient::new(format!("http://{addr}")).expect("client");
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: Some(true),
        })
        .await
        .expect("arm");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start print");

    // Advance past 0% warmup (progress = 5.0% >= min_progress 2.0%) so auto-pause is eligible.
    state_for_test
        .refresh_poll()
        .await
        .expect("poll past warmup");

    // 1st critical vision check raises alert (1 image sent) but does NOT auto-pause yet (confirm_count=2).
    let first = client.run_vision_check().await.expect("first vision check");
    assert_eq!(first.status, "critical");
    assert_eq!(first.issue, "air_printing");

    let st1 = client.status().await.expect("status 1");
    assert_eq!(st1.printer.normalized_state(), "PRINTING");
    let h1 = st1.health.expect("health status");
    assert!(h1.vision_configured);
    assert_eq!(h1.active_alerts.len(), 1);
    assert_eq!(h1.active_alerts[0].kind, "vision_anomaly");
    assert!(!h1.active_alerts[0].auto_paused);
    let alert_id = h1.active_alerts[0].id.clone();

    // Allow mock camera (10 fps) to advance to a distinct frame seq before 2nd check.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 2nd consecutive critical check sends 2 images (reference + current) and actually pauses the printer.
    let second = client
        .run_vision_check()
        .await
        .expect("second vision check");
    assert_eq!(second.status, "critical");
    assert_eq!(vlm_calls.load(Ordering::SeqCst), 2);
    assert_eq!(*image_counts.lock().await, vec![1, 2]);

    let st2 = client.status().await.expect("status 2");
    assert_eq!(
        st2.printer.normalized_state(),
        "PAUSED",
        "confirmed 2nd critical vision verdict must actually pause the printer"
    );
    assert!(
        st2.health
            .as_ref()
            .unwrap()
            .active_alerts
            .iter()
            .any(|a| a.id == alert_id && a.auto_paused)
    );

    // Acknowledge the alert via HTTP API.
    let ack = client.ack_alert(&alert_id).await.expect("ack alert");
    assert!(ack.ok);
    let st3 = client.status().await.expect("status 3");
    assert!(st3.health.as_ref().unwrap().active_alerts[0].acknowledged);

    // Stop print and confirm alert persisted in run detail + offline review with (auto-paused).
    client.stop_job().await.expect("stop");
    let runs = client.list_runs().await.expect("runs").runs;
    assert_eq!(runs.len(), 1);
    let detail = client.get_run(&runs[0].id).await.expect("detail");
    assert!(detail.alerts.iter().any(|a| a.auto_paused));
    assert!(
        detail
            .run
            .notes
            .iter()
            .any(|n| n.author == "pmttm-health" && n.text.contains("Auto-paused"))
    );

    let run_dir = tmp.path().join("runs").join(&runs[0].id);
    wait_for_review(&run_dir, "(auto-paused)").await;
}

#[tokio::test]
async fn concurrent_and_cross_run_vision_checks_are_isolated_and_cannot_pause_wrong_job() {
    use axum::routing::post;
    use tokio::sync::Notify;

    let release_first = Arc::new(Notify::new());
    let first_started = Arc::new(Notify::new());
    let rel_bg = Arc::clone(&release_first);
    let started_bg = Arc::clone(&first_started);

    let vlm_router = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let rel_bg = Arc::clone(&rel_bg);
            let started_bg = Arc::clone(&started_bg);
            async move {
                started_bg.notify_one();
                rel_bg.notified().await;
                axum::Json(serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": "{\"status\":\"critical\",\"issue\":\"spaghetti\",\"confidence\":0.95,\"summary\":\"Old job defect\"}"
                        }
                    }]
                }))
            }
        }),
    );
    let vlm_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind vlm");
    let vlm_addr = vlm_listener.local_addr().expect("vlm addr");
    tokio::spawn(async move {
        axum::serve(vlm_listener, vlm_router)
            .await
            .expect("vlm serve");
    });

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(MockPrinterBackend::new(5.0));
    let camera = CameraHub::new(CameraSource::Mock { fps: 10 }, Duration::from_secs(30));
    let recorder = RunRecorder::new(tmp.path()).expect("recorder");
    let health = Arc::new(
        pmttmd::health::HealthWatcher::new(pmttmd::health::HealthWatchConfig {
            auto_pause_on_critical: true,
            vision: Some(pmttmd::health::VisionCheckConfig {
                endpoint_url: format!("http://{vlm_addr}"),
                model: "mock-vl".into(),
                api_key: None,
                interval: Duration::from_secs(3600),
                min_progress: 2.0,
                min_confidence: 0.7,
                confirm_count: 1,
            }),
            ..Default::default()
        })
        .expect("health watcher"),
    );
    let state = AppState::with_all(
        backend,
        camera,
        recorder,
        pmttmd::metrics::MetricsHub::disabled(),
        health,
    );
    state.refresh_poll().await.expect("initial poll");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let state_bg = Arc::clone(&state);
    tokio::spawn(async move {
        axum::serve(listener, router(state_bg))
            .await
            .expect("serve");
    });

    let client = PmttmClient::new(format!("http://{addr}")).expect("client");
    client
        .set_safety(&SafetyUpdateRequest {
            armed: Some(true),
            bed_clear: Some(true),
        })
        .await
        .expect("arm");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start job 1");
    state.refresh_poll().await.expect("poll job 1");

    // Start slow vision check on job 1.
    let c1 = client.clone();
    let check1_task = tokio::spawn(async move { c1.run_vision_check().await });
    first_started.notified().await;

    // A concurrent overlapping vision check must return 409 Conflict instead of double-counting.
    let err_busy = client
        .run_vision_check()
        .await
        .expect_err("overlapping check must fail");
    match err_busy {
        pmttm_core::ClientError::Api { status, .. } => assert_eq!(status, StatusCode::CONFLICT),
        other => panic!("expected 409 Conflict, got {other}"),
    }

    // Stop job 1 and start job 2 while check 1 is still pending.
    client.stop_job().await.expect("stop job 1");
    client
        .start_print(&StartPrintRequest {
            path: "SPATUL~1.BGC".into(),
            bed_clear: true,
        })
        .await
        .expect("start job 2");
    state.refresh_poll().await.expect("poll job 2");

    // Release delayed check 1 -> must be discarded as stale (409) and NEVER pause or alert job 2!
    release_first.notify_one();
    let stale_res = check1_task.await.expect("join check1");
    match stale_res {
        Err(pmttm_core::ClientError::Api { status, .. }) => {
            assert_eq!(status, StatusCode::CONFLICT);
        }
        other => panic!("expected 409 StaleRun, got {other:?}"),
    }

    let st = client.status().await.expect("job 2 status");
    assert_eq!(
        st.printer.normalized_state(),
        "PRINTING",
        "delayed vision result from job 1 must never pause job 2"
    );
    assert!(st.health.unwrap().active_alerts.is_empty());
}
