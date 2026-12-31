use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use eframe::egui::vec2;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use pmttm_core::{
    ActiveJob, ActiveRecording, AlertSeverity, CameraStatus, FileListResponse, HealthAlert,
    HealthWatcherStatus, LiveMetrics, PrinterStatus, RunMetadata, RunOutcome, SafetyState,
    StatusResponse, StorageFile, StorageInfo,
};
use pmttm_desktop::app::{DesktopConfig, PmttmApp, WorkbenchTab};
use pmttm_desktop::chat_dock::pmttm_chat_theme;
use pmttm_desktop::settings::DesktopSettings;

static TEST_CFG_SEQ: AtomicU64 = AtomicU64::new(0);

fn sample_status() -> StatusResponse {
    StatusResponse {
        timestamp_ms: 1_798_355_000_000,
        backend: "prusalink".into(),
        printer_reachable: true,
        last_printer_error: None,
        printer: PrinterStatus {
            state: "IDLE".into(),
            temp_nozzle: Some(27.5),
            target_nozzle: Some(0.0),
            temp_bed: Some(25.1),
            target_bed: Some(0.0),
            axis_z: Some(168.0),
            fan_hotend: Some(0),
            fan_print: Some(0),
            hostname: Some("prusa-core-one".into()),
            firmware: Some("6.8.1+16182".into()),
            nozzle_diameter: Some(0.40),
            ..Default::default()
        },
        job: None,
        storage: StorageInfo {
            name: "usb".into(),
            path: "/usb/".into(),
            available: true,
            read_only: false,
        },
        camera: CameraStatus {
            configured: true,
            streaming: false,
            ..Default::default()
        },
        recording: None,
        safety: SafetyState::default(),
        metrics: None,
        health: None,
    }
}

fn workbench(status: StatusResponse) -> Harness<'static, PmttmApp> {
    let mut app = PmttmApp::new(
        &eframe::egui::Context::default(),
        DesktopConfig {
            offline_test: true,
            ..Default::default()
        },
    );
    app.set_status_for_test(status);
    let mut harness = Harness::builder()
        .with_size(vec2(1440.0, 900.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), app);
    // The harness renders with its own context. Use the desktop fonts and button padding.
    pmttm_chat_theme().apply(&harness.ctx);
    harness.step();
    harness
}

#[test]
fn print_controls_and_telemetry_stay_separate_when_resizing() {
    let mut status = sample_status();
    status.printer.state = "PRINTING".into();
    status.printer.temp_nozzle = Some(225.1);
    status.printer.target_nozzle = Some(225.0);
    status.printer.temp_bed = Some(60.0);
    status.printer.target_bed = Some(60.0);
    status.recording = Some(ActiveRecording {
        run_id: "test".into(),
        started_at_ms: status.timestamp_ms,
        frame_count: 12345,
        sample_count: 0,
        video_recording: false,
        video_segments: 0,
    });
    let mut harness = workbench(status);
    for width in [1440.0, 1059.0, 920.0, 1600.0] {
        harness.set_size(vec2(width, 900.0)).run();
        let rect = |label| harness.get_by_label(label).rect();
        let nav = rect("Live Workbench");
        let stop = rect("STOP Print");
        assert!(nav.bottom() < stop.top());
        assert!((width - 32.0..width).contains(&stop.right()));
        let mut right = 0.0;
        for label in [
            "PRINTING",
            "Noz 225.1/225°C",
            "Bed 60.0/60°C",
            "Z 168.00mm",
            "REC · 12345f",
            "Disarmed",
            "Pause",
            "STOP Print",
        ] {
            let widget = rect(label);
            assert!(widget.left() > right, "{label} overlaps at {width}");
            assert!(
                (widget.center().y - stop.center().y).abs() < 2.0,
                "{label} at {width}"
            );
            assert!(widget.height() <= stop.height());
            right = widget.right();
        }
    }
}

#[test]
fn camera_and_long_job_names_fit_beside_usb_files_with_chat_open() {
    let mut status = sample_status();
    let name = "Keychain_Dual_Color_QOI_0.4n_0.2mm_PLA_COREONE_9m.bgcode";
    status.printer.state = "PRINTING".into();
    status.job = Some(ActiveJob {
        id: 1,
        state: status.printer.state.clone(),
        progress: 55.1,
        time_remaining_s: Some(241),
        time_printing_s: None,
        display_name: Some(name.into()),
        file_name: None,
        file_path: None,
        size_bytes: None,
    });
    let mut harness = workbench(status);
    for width in [1059.0, 920.0] {
        harness.set_size(vec2(width, 620.0)).run();
        let rect = |label| harness.get_by_label(label).rect();
        assert!(rect("BUDDY3D CAMERA").bottom() < rect("Live: ON").top());
        assert!(rect("Live: ON").right() < rect("Save JPG").left());
        assert!(rect("Save JPG").right() < rect("Ask Chat: inspect").left());
        assert!(rect("Ask Chat: inspect").right() < rect("USB PRINT FILES").left());
        assert!(rect(name).bottom() < rect("55.1% · 4m 01s left").top());
        assert!(rect(name).right() < rect("USB PRINT FILES").left());
        assert!(rect("Upload").right() < width);
    }
}

#[test]
fn print_controls_keep_their_positions_and_safety_rules() {
    let mut status = sample_status();
    let mut harness = workbench(status.clone());
    harness.set_size(vec2(920.0, 620.0)).run();
    let stop = harness.get_by_label("STOP Print").rect();
    let pause = harness.get_by_label("Pause").rect();
    assert!(
        harness
            .get_by_label("STOP Print")
            .accesskit_node()
            .is_disabled()
    );
    assert!(harness.query_by_label("Confirm Bed Clear").is_some());

    for state in ["PRINTING", "ATTENTION", "PAUSED"] {
        status.printer.state = state.into();
        harness.state_mut().set_status_for_test(status.clone());
        harness.step();
        assert!(harness.query_by_label("Confirm Bed Clear").is_none());
        let button = harness.get_by_label("STOP Print");
        assert_eq!(stop, button.rect());
        assert!(!button.accesskit_node().is_disabled());
        let action = harness.get_by_label(if state == "PAUSED" { "Resume" } else { "Pause" });
        assert_eq!(pause, action.rect());
        assert_eq!(action.accesskit_node().is_disabled(), state == "PAUSED");
    }
    status.safety.armed = true;
    harness.state_mut().set_status_for_test(status.clone());
    harness.step();
    assert!(
        !harness
            .get_by_label("Resume")
            .accesskit_node()
            .is_disabled()
    );
    status.printer.state = "FINISHED".into();
    harness.state_mut().set_status_for_test(status);
    harness.step();
    assert!(harness.query_by_label("Confirm Bed Clear").is_some());
}

#[test]
fn desktop_workbench_renders_live_and_runs_tabs_with_chat_dock() {
    let mut harness = workbench(sample_status());
    harness.state_mut().set_runs_for_test(vec![RunMetadata {
        id: "20261226-213000-spatula".into(),
        job_id: Some(2),
        file_name: "SPATUL~1.BGC".into(),
        display_name: "Spatula_Printables_QOI_0.4n_0.2mm_PLA_COREONE_20m.bgcode".into(),
        file_path: Some("/usb".into()),
        started_at_ms: 1_798_355_000_000,
        ended_at_ms: Some(1_798_356_200_000),
        duration_s: Some(1200),
        outcome: RunOutcome::Finished,
        final_progress: 100.0,
        max_z: Some(3.2),
        frame_count: 18,
        sample_count: 240,
        timelapse_ready: true,
        video_ready: false,
        video_segments: 0,
        alert_count: 0,
        rating: Some(5),
        notes: Vec::new(),
    }]);

    harness.step();
    assert!(harness.state_mut().chat_dock_mut().open);

    let ctx = harness.ctx.clone();
    harness.state_mut().set_tab(&ctx, WorkbenchTab::Runs);
    harness.step();
    assert!(harness.query_by_label("Open review").is_some());
    assert!(harness.query_by_label("Ask Chat to review").is_some());
}

#[test]
fn settings_dialog_and_toggles_persist_and_reload_profile() {
    let seq = TEST_CFG_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_dir = std::env::temp_dir().join(format!(
        "pmttm-desktop-ui-settings-{}-{seq}",
        std::process::id()
    ));
    let settings_path = temp_dir.join("desktop.json");

    let mut cfg =
        DesktopConfig::from_settings(DesktopSettings::default(), Some(settings_path.clone()));
    cfg.offline_test = true;
    let mut app = PmttmApp::new(&eframe::egui::Context::default(), cfg);
    app.set_status_for_test(sample_status());

    let mut harness = Harness::builder()
        .with_size(vec2(1440.0, 900.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), app);
    pmttm_chat_theme().apply(&harness.ctx);
    harness.step();

    harness.get_by_label("Settings").click();
    harness.run();
    assert!(harness.query_by_label("Save Settings").is_some());

    let profile_input = harness.get_by_label("Default Playtime profile");
    profile_input.click();
    profile_input.type_text("test-vl-profile");
    harness.run();

    harness.get_by_label("Save Settings").click();
    harness.run();
    assert_eq!(
        harness.state_mut().chat_dock_mut().profile(),
        "test-vl-profile"
    );

    harness.get_by_label("Close").click();
    harness.run();
    assert!(harness.query_by_label("Save Settings").is_none());

    harness.get_by_label("Live: ON").click();
    harness.run();
    harness.get_by_label("Hide").click();
    harness.run();

    let reloaded = DesktopSettings::load(&settings_path).expect("reload saved desktop.json");
    assert_eq!(reloaded.chat_profile.as_deref(), Some("test-vl-profile"));
    assert!(!reloaded.camera_live);
    assert!(!reloaded.chat_open);

    let mut next_cfg = DesktopConfig::from_settings(reloaded, Some(settings_path.clone()));
    next_cfg.offline_test = true;
    next_cfg.chat.launcher = Some(temp_dir.join("nonexistent-launcher.py"));
    let mut next_app = PmttmApp::new(&eframe::egui::Context::default(), next_cfg);
    assert_eq!(next_app.chat_dock_mut().profile(), "test-vl-profile");
    assert!(!next_app.chat_dock_mut().open);

    // Also verify entering a profile directly in the Chat drawer persists it on Connect.
    next_app.chat_dock_mut().open = true;
    let mut harness2 = Harness::builder()
        .with_size(vec2(1440.0, 900.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), next_app);
    pmttm_chat_theme().apply(&harness2.ctx);
    harness2.step();

    let chat_profile = harness2.get_by_label("Playtime profile");
    chat_profile.click();
    chat_profile.type_text("-v2");
    harness2.run();
    harness2.get_by_label("Connect").click();
    harness2.run();

    let reloaded2 = DesktopSettings::load(&settings_path).expect("reload after connect");
    assert_eq!(
        reloaded2.chat_profile.as_deref(),
        Some("test-vl-profile-v2")
    );
    harness2.state_mut().chat_dock_mut().disconnect();

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn inspect_bed_button_and_filament_telemetry_follow_printer_state() {
    let mut status = sample_status();
    status.metrics = Some(LiveMetrics {
        configured: true,
        packet_count: 0,
        ..Default::default()
    });
    let mut harness = workbench(status.clone());
    harness.set_size(vec2(1440.0, 900.0)).run();

    // Disarmed while IDLE: Inspect Bed exists and is disabled; 0-packet metrics show listening hint.
    let inspect = harness.get_by_label("Inspect Bed");
    assert!(inspect.accesskit_node().is_disabled());
    assert!(inspect.rect().right() < harness.get_by_label("USB PRINT FILES").rect().left());
    assert!(harness.query_by_label("Fil OK").is_none());
    assert!(harness.query_by_label("Fil EMPTY").is_none());

    // Armed while IDLE with live PLA filament metrics: Inspect Bed enabled + Fil PLA pill visible.
    status.safety.armed = true;
    status.metrics = Some(LiveMetrics {
        configured: true,
        packet_count: 42,
        filament_loaded: Some(true),
        side_filament_loaded: Some(true),
        loaded_filament: Some("PLA".into()),
        ..Default::default()
    });
    harness.state_mut().set_status_for_test(status.clone());
    harness.run();
    assert!(
        !harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );
    assert!(harness.query_by_label("Fil PLA").is_some());

    // Side sensor empty while Nextruder still holds tail -> Fil tail warning pill.
    status.metrics.as_mut().unwrap().side_filament_loaded = Some(false);
    harness.state_mut().set_status_for_test(status.clone());
    harness.run();
    assert!(harness.query_by_label("Fil tail").is_some());

    // Both empty while PRINTING -> Fil EMPTY pill and Inspect Bed disabled even when armed.
    status.printer.state = "PRINTING".into();
    status.metrics.as_mut().unwrap().filament_loaded = Some(false);
    harness.state_mut().set_status_for_test(status);
    harness.run();
    assert!(harness.query_by_label("Fil EMPTY").is_some());
    assert!(
        harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );

    // Narrow viewport (920px): Inspect Bed stays left of USB PRINT FILES.
    harness.set_size(vec2(920.0, 620.0)).run();
    assert!(
        harness.get_by_label("Inspect Bed").rect().right()
            < harness.get_by_label("USB PRINT FILES").rect().left()
    );
}

#[test]
fn health_alerts_render_pill_and_banner_without_breaking_layout() {
    let mut status = sample_status();
    status.printer.state = "PRINTING".into();
    status.health = Some(HealthWatcherStatus {
        auto_pause_enabled: false,
        vision_configured: true,
        active_alerts: vec![HealthAlert {
            id: "hotend_fan_stall-1".into(),
            kind: "hotend_fan_stall".into(),
            severity: AlertSeverity::Critical,
            message: "Hotend cooling fan is at 0 RPM while nozzle is 215.0°C".into(),
            suggested_action: Some("Pause print".into()),
            detected_at_ms: 1_798_355_000_000,
            updated_at_ms: 1_798_355_000_000,
            active: true,
            acknowledged: false,
            auto_paused: false,
            confidence: None,
        }],
        last_vision_check: None,
    });

    let mut harness = workbench(status.clone());
    for width in [1440.0, 920.0] {
        harness.set_size(vec2(width, 720.0)).run();
        assert!(harness.query_by_label("1 ALERT").is_some());
        assert!(harness.query_by_label("CRITICAL").is_some());
        assert!(harness.query_by_label("Acknowledge").is_some());
        assert!(harness.query_by_label("Check Print").is_some());
        let ack = harness.get_by_label("Acknowledge").rect();
        assert!(ack.right() < width);
    }

    // Acknowledging hides the alert banner and alert pill cleanly.
    status.health.as_mut().unwrap().active_alerts[0].acknowledged = true;
    harness.state_mut().set_status_for_test(status);
    harness.run();
    assert!(harness.query_by_label("1 ALERT").is_none());
    assert!(harness.query_by_label("Acknowledge").is_none());

    // Long vision check result in the action banner must truncate without pushing × off-screen.
    let long_summary = format!(
        "Vision check: ok (none, 98%) — {}",
        "clean layers with smooth perimeters and good first-layer adhesion ".repeat(12)
    );
    harness
        .state_mut()
        .set_action_banner_for_test(true, long_summary);
    for width in [1440.0, 920.0] {
        harness.set_size(vec2(width, 720.0)).run();
        let close = harness.get_by_label("×").rect();
        assert!(
            close.right() <= width,
            "dismiss button overflowed {width}: {close:?}"
        );
    }
}

#[test]
fn slice_and_upload_button_and_slicer_settings_work_at_min_viewport() {
    let seq = TEST_CFG_SEQ.fetch_add(1, Ordering::Relaxed);
    // Use a long nested settings path to ensure Settings controls never clip at 920x620
    // even after displaying the save feedback banner.
    let temp_dir = std::env::temp_dir().join(format!(
        "pmttm-desktop-ui-slicer-{}-{seq}",
        std::process::id()
    ));
    let nested = temp_dir
        .join("very-long-profile-directory-name-segment-alpha")
        .join("very-long-profile-directory-name-segment-beta")
        .join("very-long-profile-directory-name-segment-gamma");
    let settings_path = nested.join("desktop.json");

    let mut cfg =
        DesktopConfig::from_settings(DesktopSettings::default(), Some(settings_path.clone()));
    cfg.offline_test = true;
    let mut app = PmttmApp::new(&eframe::egui::Context::default(), cfg);
    app.set_status_for_test(sample_status());

    let mut harness = Harness::builder()
        .with_size(vec2(920.0, 620.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), app);
    pmttm_chat_theme().apply(&harness.ctx);
    harness.step();

    // Default input shows Upload.
    assert!(harness.query_by_label("Upload").is_some());
    assert!(harness.query_by_label("Slice & Upload").is_none());

    // Entering an STL path switches to Slice & Upload and stays inside 920x620 viewport.
    harness
        .state_mut()
        .set_upload_path_for_test("/tmp/bracket.stl");
    harness.run();
    let slice_btn = harness.get_by_label("Slice & Upload");
    assert!(slice_btn.rect().right() <= 920.0);
    assert!(
        harness
            .query_by_label(
                "Configure a PrusaSlicer config (.ini) in Settings before slicing STL/OBJ."
            )
            .is_some()
    );

    // Clicking Slice & Upload without a configured .ini shows a clear actionable error.
    harness.get_by_label("Slice & Upload").click();
    harness.run();
    assert!(
        harness
            .query_by_label(
                "Set a PrusaSlicer config (.ini) in Settings (or PMTTM_SLICER_CONFIG) before slicing STL/OBJ models."
            )
            .is_some()
    );

    // Geometry-only .3mf (missing Metadata/Slic3r_PE.config) is also refused without a .ini.
    fs::create_dir_all(&temp_dir).unwrap();
    let geom_3mf = temp_dir.join("geom.3mf");
    fs::write(&geom_3mf, b"not-a-prusa-project").unwrap();
    harness
        .state_mut()
        .set_upload_path_for_test(geom_3mf.display().to_string());
    harness.run();
    assert!(
        harness
            .query_by_label(
                "Geometry-only .3mf (no embedded PrusaSlicer config): set a .ini in Settings first."
            )
            .is_some()
    );
    harness.get_by_label("Slice & Upload").click();
    harness.run();
    assert!(
        harness
            .query_by_label(
                "This .3mf contains geometry only (no embedded PrusaSlicer config). Set a PrusaSlicer config (.ini) in Settings first."
            )
            .is_some()
    );

    // Opening Settings at 920x620 keeps Save Settings and Close inside the viewport
    // both BEFORE and AFTER saving with a long settings path feedback line.
    harness
        .state_mut()
        .set_upload_path_for_test("/tmp/bracket.stl");
    harness.run();
    harness.get_by_label("Settings").click();
    harness.run();
    let save_rect = harness.get_by_label("Save Settings").rect();
    let close_rect = harness.get_by_label("Close").rect();
    assert!(save_rect.bottom() <= 620.0, "Save clipped: {save_rect:?}");
    assert!(
        close_rect.bottom() <= 620.0,
        "Close clipped: {close_rect:?}"
    );

    let cfg_input = harness.get_by_label("PrusaSlicer config (.ini)");
    cfg_input.click();
    cfg_input.type_text("/etc/core-one.ini");
    harness.run();

    let bin_input = harness.get_by_label("PrusaSlicer executable (optional)");
    bin_input.click();
    bin_input.type_text("/usr/bin/prusa-slicer");
    harness.run();

    harness.get_by_label("Save Settings").click();
    harness.run();

    // Verify footer controls remain fully inside 620px even with save feedback rendered!
    let save_after = harness.get_by_label("Save Settings").rect();
    let close_after = harness.get_by_label("Close").rect();
    assert!(
        save_after.bottom() <= 620.0,
        "Save clipped after feedback: {save_after:?}"
    );
    assert!(
        close_after.bottom() <= 620.0,
        "Close clipped after feedback: {close_after:?}"
    );

    harness.get_by_label("Close").click();
    harness.run();

    let reloaded = DesktopSettings::load(&settings_path).expect("reload slicer settings");
    assert_eq!(
        reloaded.slicer_config.as_deref(),
        Some(std::path::Path::new("/etc/core-one.ini"))
    );
    assert_eq!(
        reloaded.slicer_bin.as_deref(),
        Some(std::path::Path::new("/usr/bin/prusa-slicer"))
    );

    assert!(
        harness
            .query_by_label(
                "PrusaSlicer -> .bgcode using core-one.ini (uploads only, never auto-starts)."
            )
            .is_some()
    );

    // Relaunch with an explicit CLI/env slicer override; saving an unrelated setting
    // (chat profile) must preserve the launch override.
    let mut ov_cfg = DesktopConfig::from_settings(reloaded, Some(settings_path.clone()));
    ov_cfg.slicer_config_override = Some(std::path::PathBuf::from("/override/custom.ini"));
    ov_cfg.offline_test = true;
    let mut ov_app = PmttmApp::new(&eframe::egui::Context::default(), ov_cfg);
    ov_app.set_status_for_test(sample_status());
    let mut harness2 = Harness::builder()
        .with_size(vec2(920.0, 620.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), ov_app);
    pmttm_chat_theme().apply(&harness2.ctx);
    harness2.step();

    harness2.get_by_label("Settings").click();
    harness2.run();
    let profile_input = harness2.get_by_label("Default Playtime profile");
    profile_input.click();
    profile_input.type_text("other-profile");
    harness2.run();
    harness2.get_by_label("Save Settings").click();
    harness2.run();

    assert_eq!(
        harness2.state().effective_slicer_config(),
        Some(std::path::Path::new("/override/custom.ini")),
        "unrelated Settings save must not discard slicer launch override"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn camera_fullscreen_toggle_expands_feed_preserves_stop_and_restores_layout() {
    let long_job_name =
        "MouseBridgeD03_SuperLongRevisionIdentifier_PLA_04HF_020_SmoothPEI_Batch99.bgcode";
    let mut status = sample_status();
    status.printer.state = "PRINTING".into();
    status.job = Some(ActiveJob {
        id: 21,
        state: "PRINTING".into(),
        progress: 60.0,
        time_remaining_s: Some(1260),
        time_printing_s: Some(1800),
        display_name: Some(long_job_name.into()),
        file_name: None,
        file_path: None,
        size_bytes: None,
    });

    let mut harness = workbench(status.clone());
    let ctx = harness.ctx.clone();
    harness.state_mut().set_live_frame_for_test(&ctx, 1280, 720);
    harness.set_size(vec2(1440.0, 900.0)).run();

    // Normal mode: Fullscreen button sits inside the camera column, USB files and Chat are visible.
    let fs_btn = harness.get_by_label("Fullscreen");
    let files_hdr = harness.get_by_label("USB PRINT FILES");
    assert!(fs_btn.rect().right() < files_hdr.rect().left());
    assert!(harness.query_by_label("OPERATOR CHAT").is_some());
    assert!(harness.query_by_label("TELEMETRY & ACTIVE JOB").is_some());

    // Enter fullscreen via button.
    harness.get_by_label("Fullscreen").click();
    harness.run();
    assert!(harness.state().is_camera_fullscreen());
    assert!(harness.query_by_label("Exit Fullscreen").is_some());
    assert!(harness.query_by_label("USB PRINT FILES").is_none());
    assert!(harness.query_by_label("TELEMETRY & ACTIVE JOB").is_none());
    assert!(harness.query_by_label("OPERATOR CHAT").is_none());
    // Emergency STOP and Pause remain visible and enabled in fullscreen!
    assert!(
        !harness
            .get_by_label("STOP Print")
            .accesskit_node()
            .is_disabled()
    );
    assert!(!harness.get_by_label("Pause").accesskit_node().is_disabled());
    // Camera card now spans the full width (Exit Fullscreen near right edge).
    assert!(harness.get_by_label("Exit Fullscreen").rect().right() > 1350.0);
    assert!(harness.get_by_label("Exit Fullscreen").rect().right() <= 1440.0);

    // At minimum viewport (920x620) with an 80-char job name, progress+ETA and
    // Exit Fullscreen stay fully visible (filename truncates on the left).
    harness.set_size(vec2(920.0, 620.0)).run();
    let exit_rect = harness.get_by_label("Exit Fullscreen").rect();
    let prog_rect = harness.get_by_label("60.0% · 21m 00s left").rect();
    assert!(exit_rect.right() <= 920.0);
    assert!(prog_rect.right() <= exit_rect.left());

    // Unavailable ETA omits "0m 00s left" instead of implying imminent completion.
    status.job.as_mut().unwrap().time_remaining_s = None;
    harness.state_mut().set_status_for_test(status);
    harness.run();
    assert!(harness.query_by_label("60.0%").is_some());
    assert!(harness.query_by_label("60.0% · 0m 00s left").is_none());

    // Opening Settings blocks Esc/F/F11 from altering camera fullscreen.
    harness.get_by_label("Settings").click();
    harness.run();
    harness.key_press(eframe::egui::Key::Escape);
    harness.key_press(eframe::egui::Key::F);
    harness.key_press(eframe::egui::Key::F11);
    harness.run();
    assert!(harness.state().is_camera_fullscreen());
    harness.get_by_label("Close").click();
    harness.run();

    // Escape exits fullscreen and restores Chat dock, USB files, and telemetry card.
    harness.key_press(eframe::egui::Key::Escape);
    harness.run();
    assert!(!harness.state().is_camera_fullscreen());
    assert!(harness.query_by_label("Fullscreen").is_some());
    assert!(harness.query_by_label("USB PRINT FILES").is_some());
    assert!(harness.query_by_label("OPERATOR CHAT").is_some());
    assert!(harness.query_by_label("TELEMETRY & ACTIVE JOB").is_some());

    // Pressing F toggles fullscreen on, and clicking Chat exits fullscreen with Chat open.
    harness.key_press(eframe::egui::Key::F);
    harness.run();
    assert!(harness.state().is_camera_fullscreen());
    assert!(harness.query_by_label("OPERATOR CHAT").is_none());

    harness.get_by_label("Chat").click();
    harness.run();
    assert!(!harness.state().is_camera_fullscreen());
    assert!(harness.query_by_label("OPERATOR CHAT").is_some());

    // Entering fullscreen and clicking Ask Chat: inspect exits fullscreen and opens Chat.
    harness.get_by_label("Fullscreen").click();
    harness.run();
    assert!(harness.state().is_camera_fullscreen());
    harness.get_by_label("Ask Chat: inspect").click();
    harness.run();
    assert!(!harness.state().is_camera_fullscreen());
    assert!(harness.query_by_label("OPERATOR CHAT").is_some());

    // Explicit F and F11 Key events while a text field has keyboard focus must NOT
    // trigger camera fullscreen.
    let profile_input = harness.get_by_label("Playtime profile");
    profile_input.click();
    harness.run();
    assert!(
        harness.ctx.egui_wants_keyboard_input(),
        "expected Playtime profile text field to hold keyboard focus"
    );
    harness.key_press(eframe::egui::Key::F);
    harness.key_press(eframe::egui::Key::F11);
    harness.run();
    assert!(!harness.state().is_camera_fullscreen());

    // Double-clicking the camera viewport toggles fullscreen on and back off.
    let cam_hdr = harness.get_by_label("BUDDY3D CAMERA").rect();
    let cam_click_pt = eframe::egui::pos2(cam_hdr.left() + 80.0, cam_hdr.bottom() + 90.0);
    harness
        .input_mut()
        .events
        .push(eframe::egui::Event::PointerMoved(cam_click_pt));
    for _ in 0..2 {
        harness
            .input_mut()
            .events
            .push(eframe::egui::Event::PointerButton {
                pos: cam_click_pt,
                button: eframe::egui::PointerButton::Primary,
                pressed: true,
                modifiers: eframe::egui::Modifiers::NONE,
            });
        harness
            .input_mut()
            .events
            .push(eframe::egui::Event::PointerButton {
                pos: cam_click_pt,
                button: eframe::egui::PointerButton::Primary,
                pressed: false,
                modifiers: eframe::egui::Modifiers::NONE,
            });
    }
    harness.run();
    assert!(
        harness.state().is_camera_fullscreen(),
        "double-clicking camera feed should enter fullscreen"
    );

    // Double-clicking again exits fullscreen.
    let fs_hdr = harness.get_by_label("BUDDY3D CAMERA").rect();
    let fs_click_pt = eframe::egui::pos2(fs_hdr.left() + 120.0, fs_hdr.bottom() + 120.0);
    harness
        .input_mut()
        .events
        .push(eframe::egui::Event::PointerMoved(fs_click_pt));
    for _ in 0..2 {
        harness
            .input_mut()
            .events
            .push(eframe::egui::Event::PointerButton {
                pos: fs_click_pt,
                button: eframe::egui::PointerButton::Primary,
                pressed: true,
                modifiers: eframe::egui::Modifiers::NONE,
            });
        harness
            .input_mut()
            .events
            .push(eframe::egui::Event::PointerButton {
                pos: fs_click_pt,
                button: eframe::egui::PointerButton::Primary,
                pressed: false,
                modifiers: eframe::egui::Modifiers::NONE,
            });
    }
    harness.run();
    assert!(
        !harness.state().is_camera_fullscreen(),
        "double-clicking fullscreen camera feed should exit fullscreen"
    );

    // Entering fullscreen and clicking Recorded Runs exits fullscreen and switches tabs.
    harness.get_by_label("Fullscreen").click();
    harness.run();
    assert!(harness.state().is_camera_fullscreen());
    harness.get_by_label("Recorded Runs (0)").click();
    harness.run();
    assert!(!harness.state().is_camera_fullscreen());
    assert!(harness.query_by_label("RECORDED PRINT RUNS").is_some());

    // While on Recorded Runs, pressing F does not pull back into fullscreen camera.
    harness.key_press(eframe::egui::Key::F);
    harness.run();
    assert!(!harness.state().is_camera_fullscreen());
}

#[test]
fn camera_fullscreen_ignores_repeat_and_modified_keys_and_reconciles_delayed_viewport_acks() {
    use eframe::egui::{Event, Key, Modifiers, RawInput, Rect, ViewportCommand, ViewportId, pos2};

    let ctx = eframe::egui::Context::default();
    let mut app = PmttmApp::new(
        &ctx,
        DesktopConfig {
            offline_test: true,
            ..Default::default()
        },
    );
    app.set_status_for_test(sample_status());

    let run_frame = |app: &mut PmttmApp,
                     os_fs: Option<bool>,
                     events: Vec<Event>,
                     frame_modifiers: Modifiers|
     -> Vec<ViewportCommand> {
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            modifiers: frame_modifiers,
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .fullscreen = os_fs;
        let out = ctx.run_ui(raw, |ui| app.render_ui(ui));
        out.viewport_output
            .get(&ViewportId::ROOT)
            .map(|v| v.commands.clone())
            .unwrap_or_default()
    };

    // Initial settle (windowed).
    let _ = run_frame(&mut app, Some(false), vec![], Modifiers::NONE);
    assert!(!app.is_camera_fullscreen());

    // 1. Ctrl+F where Ctrl was released in the same frame (frame modifiers NONE,
    //    key event carries CTRL) must NOT trigger fullscreen.
    let cmds = run_frame(
        &mut app,
        Some(false),
        vec![
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::CTRL,
            },
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(!app.is_camera_fullscreen());
    assert!(!cmds.contains(&ViewportCommand::Fullscreen(true)));

    // 2. Fresh F enters fullscreen and emits Fullscreen(true); held autorepeat F
    //    (while F remains in keys_down) must NOT toggle back out!
    let cmds = run_frame(
        &mut app,
        Some(false),
        vec![Event::Key {
            key: Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(true)));

    for _ in 0..3 {
        let cmds = run_frame(
            &mut app,
            Some(true),
            vec![Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: true,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(
            app.is_camera_fullscreen(),
            "held repeat Key::F should not toggle fullscreen"
        );
        assert!(!cmds.contains(&ViewportCommand::Fullscreen(false)));
    }
    let _ = run_frame(
        &mut app,
        Some(true),
        vec![Event::Key {
            key: Key::F,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );

    // Fresh F11 exits fullscreen once; subsequent held autorepeat F11 must NOT re-enter!
    let cmds = run_frame(
        &mut app,
        Some(true),
        vec![Event::Key {
            key: Key::F11,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(!app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(false)));

    for _ in 0..3 {
        let cmds = run_frame(
            &mut app,
            Some(false),
            vec![Event::Key {
                key: Key::F11,
                physical_key: None,
                pressed: true,
                repeat: true,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert!(
            !app.is_camera_fullscreen(),
            "held repeat Key::F11 should not re-enter fullscreen"
        );
        assert!(!cmds.contains(&ViewportCommand::Fullscreen(true)));
    }
    let _ = run_frame(
        &mut app,
        Some(false),
        vec![Event::Key {
            key: Key::F11,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );

    // Re-enter fullscreen and confirm before testing delayed native ack race (N2).
    let cmds = run_frame(
        &mut app,
        Some(false),
        vec![
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(true)));
    let _ = run_frame(&mut app, Some(true), vec![], Modifiers::NONE);

    // 3. Delayed native ack race (N2): Esc sends Fullscreen(false), then user
    //    presses F before the OS confirms windowed mode; even if an extra stale
    //    Some(true) frame renders before the delayed Some(false) ack arrives,
    //    camera_fullscreen stays true and a later exit still restores windowed.
    let cmds = run_frame(
        &mut app,
        Some(true),
        vec![
            Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(!app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(false)));

    // Re-enter fullscreen while OS still reports stale Some(true).
    let cmds = run_frame(
        &mut app,
        Some(true),
        vec![
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(true)));

    // Extra stale Some(true) frame before OS emits the delayed windowed ack.
    let _ = run_frame(&mut app, Some(true), vec![], Modifiers::NONE);
    assert!(app.is_camera_fullscreen());

    // Delayed windowed confirmation arrives from the earlier Esc.
    let _ = run_frame(&mut app, Some(false), vec![], Modifiers::NONE);
    assert!(
        app.is_camera_fullscreen(),
        "delayed native windowed ack must not cancel re-entered fullscreen"
    );

    // OS settles back to fullscreen, then external WM exit clears camera_fullscreen.
    let _ = run_frame(&mut app, Some(true), vec![], Modifiers::NONE);
    let _ = run_frame(&mut app, Some(false), vec![], Modifiers::NONE);
    assert!(
        !app.is_camera_fullscreen(),
        "external OS fullscreen exit should sync camera_fullscreen off"
    );

    // Re-enter fullscreen, confirm, then programmatic set_tab(Runs) exits and
    // restores windowed mode cleanly (S2).
    let cmds = run_frame(
        &mut app,
        Some(false),
        vec![
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(true)));
    let _ = run_frame(&mut app, Some(true), vec![], Modifiers::NONE);
    app.set_tab(&ctx, WorkbenchTab::Runs);
    let cmds = run_frame(&mut app, Some(true), vec![], Modifiers::NONE);
    assert!(!app.is_camera_fullscreen());
    assert!(cmds.contains(&ViewportCommand::Fullscreen(false)));
    let _ = run_frame(&mut app, Some(false), vec![], Modifiers::NONE);

    // 4. Pre-existing WM fullscreen: entering and exiting camera fullscreen must
    //    NOT send Fullscreen(false) to disturb the user's WM fullscreen state.
    app.set_tab(&ctx, WorkbenchTab::Live);
    let _ = run_frame(&mut app, Some(true), vec![], Modifiers::NONE);
    let cmds = run_frame(
        &mut app,
        Some(true),
        vec![
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(app.is_camera_fullscreen());
    assert!(!cmds.contains(&ViewportCommand::Fullscreen(true)));

    let cmds = run_frame(
        &mut app,
        Some(true),
        vec![
            Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    assert!(!app.is_camera_fullscreen());
    assert!(!cmds.contains(&ViewportCommand::Fullscreen(false)));
}

#[test]
fn offline_printer_shows_offline_state_and_wraps_long_camera_errors() {
    let mut status = sample_status();
    status.printer_reachable = false;
    status.printer.state = "FINISHED".into();
    status.printer.temp_nozzle = Some(27.7);
    status.printer.temp_bed = Some(25.7);
    status.safety.armed = true;
    status.safety.bed_clear_confirmed_at_ms = Some(1_798_355_000_000);
    status.last_printer_error = Some(
        "printer HTTP error: error sending request for url (http://printer.local/api/v1/status)"
            .into(),
    );
    status.metrics = Some(LiveMetrics {
        configured: true,
        packet_count: 10,
        filament_loaded: Some(true),
        side_filament_loaded: Some(true),
        loaded_filament: Some("PLA".into()),
        ..Default::default()
    });

    let long_cam_err = "daemon returned 503 Service Unavailable: ffmpeg exited: [tcp @ 0x5900702d7b80] Connection to tcp://camera.local:554?timeout=0 failed: No route to host\n[in#0 @ 0x5900702d4cc0] Error opening input: No route to host\nError opening input file rtsp://camera.local:554/live.";

    let mut harness = workbench(status.clone());
    harness.state_mut().set_files_for_test(FileListResponse {
        storage: "usb".into(),
        path: "/usb/".into(),
        files: vec![StorageFile {
            name: "PART~1.BGC".into(),
            display_name: "Part_PLA_020.bgcode".into(),
            path: "PART~1.BGC".into(),
            file_type: "PRINT_FILE".into(),
            size_bytes: Some(420_000),
            m_timestamp: Some(1_798_355_000),
            thumbnail_path: None,
        }],
    });
    harness
        .state_mut()
        .set_live_camera_error_for_test(Some(long_cam_err.into()));

    for (w, h) in [(1440.0, 900.0), (920.0, 620.0)] {
        harness.set_size(vec2(w, h)).run();

        // Top bar reports OFFLINE instead of stale cached FINISHED / temperatures / metrics.
        assert!(harness.query_by_label("OFFLINE").is_some());
        assert!(harness.query_by_label("FINISHED").is_none());
        assert!(harness.query_by_label("Noz 27.7/0°C").is_none());
        assert!(harness.query_by_label("Bed 25.7/0°C").is_none());
        assert!(harness.query_by_label("Fil PLA").is_none());
        assert!(
            harness
                .query_by_label(
                    "Printer offline (last seen FINISHED): printer HTTP error: error sending request for url (http://printer.local/api/v1/status)"
                )
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Printer offline · last seen prusa-core-one (FINISHED)")
                .is_some()
        );
        assert!(
            harness
                .query_by_label("Printer is offline / unreachable.")
                .is_some()
        );
        // Inspect Bed and Start Print are both disabled while offline even when armed + bed clear.
        assert!(
            harness
                .get_by_label("Inspect Bed")
                .accesskit_node()
                .is_disabled()
        );
        assert!(
            harness
                .get_by_label("Start Print")
                .accesskit_node()
                .is_disabled()
        );

        // Long ffmpeg camera error wraps strictly inside the camera column and above telemetry.
        let cam_hdr = harness.get_by_label("BUDDY3D CAMERA").rect();
        let files_hdr = harness.get_by_label("USB PRINT FILES").rect();
        let telem_hdr = harness.get_by_label("TELEMETRY & ACTIVE JOB").rect();
        let err_label = harness.get_by_label(long_cam_err).rect();
        assert!(
            err_label.left() >= cam_hdr.left() - 2.0,
            "camera error overflowed left at {w}: err={err_label:?} cam={cam_hdr:?}"
        );
        assert!(
            err_label.right() < files_hdr.left(),
            "camera error overflowed into USB files at {w}: err={err_label:?} files={files_hdr:?}"
        );
        assert!(
            err_label.bottom() < telem_hdr.top(),
            "camera error overflowed vertically into telemetry at {w}x{h}: err={err_label:?} telem={telem_hdr:?}"
        );

        // Double-clicking on the wrapped camera error enters and exits fullscreen cleanly.
        let err_center = err_label.center();
        harness
            .input_mut()
            .events
            .push(eframe::egui::Event::PointerMoved(err_center));
        for _ in 0..2 {
            harness
                .input_mut()
                .events
                .push(eframe::egui::Event::PointerButton {
                    pos: err_center,
                    button: eframe::egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: eframe::egui::Modifiers::NONE,
                });
            harness
                .input_mut()
                .events
                .push(eframe::egui::Event::PointerButton {
                    pos: err_center,
                    button: eframe::egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: eframe::egui::Modifiers::NONE,
                });
        }
        harness.run();
        assert!(
            harness.state().is_camera_fullscreen(),
            "double-clicking wrapped camera error should enter fullscreen at {w}x{h}"
        );
        harness.key_press(eframe::egui::Key::Escape);
        harness.run();
        assert!(!harness.state().is_camera_fullscreen());
    }

    // With a stale frame + camera error, CAM ERR sits strictly LEFT of Fullscreen
    // (never overlapping or intercepting clicks) at 920px, 1059px, and 1440px.
    let ctx = harness.ctx.clone();
    harness.state_mut().set_live_frame_for_test(&ctx, 1280, 720);
    for (w, h) in [(920.0, 620.0), (1059.0, 620.0), (1440.0, 900.0)] {
        harness.set_size(vec2(w, h)).run();
        let cam_err_pill = harness.get_by_label("CAM ERR").rect();
        let fs_btn = harness.get_by_label("Fullscreen").rect();
        assert!(
            cam_err_pill.right() <= fs_btn.left(),
            "CAM ERR overlapped Fullscreen at {w}: pill={cam_err_pill:?} fs={fs_btn:?}"
        );
        harness.get_by_label("Fullscreen").click();
        harness.run();
        assert!(
            harness.state().is_camera_fullscreen(),
            "Fullscreen click was intercepted at {w}"
        );
        harness.get_by_label("Exit Fullscreen").click();
        harness.run();
        assert!(!harness.state().is_camera_fullscreen());
    }

    // Cached PAUSED print going offline keeps Resume (disabled) rather than flipping
    // to Pause, keeps STOP Print enabled, and hides stale fullscreen job progress.
    let mut paused_offline = status.clone();
    paused_offline.printer.state = "PAUSED".into();
    paused_offline.job = Some(ActiveJob {
        id: 7,
        state: "PAUSED".into(),
        progress: 60.0,
        time_remaining_s: Some(1260),
        time_printing_s: Some(900),
        display_name: Some("PausedPart.bgcode".into()),
        file_name: None,
        file_path: None,
        size_bytes: None,
    });
    harness
        .state_mut()
        .set_status_for_test(paused_offline.clone());
    harness.set_size(vec2(1440.0, 900.0)).run();
    assert!(harness.query_by_label("Pause").is_none());
    assert!(
        harness
            .get_by_label("Resume")
            .accesskit_node()
            .is_disabled(),
        "Resume must stay disabled while printer is offline"
    );
    assert!(
        !harness
            .get_by_label("STOP Print")
            .accesskit_node()
            .is_disabled(),
        "STOP Print must remain enabled for cached active prints even while offline"
    );
    harness.get_by_label("Fullscreen").click();
    harness.run();
    assert!(
        harness.query_by_label("60.0% · 21m 00s left").is_none(),
        "stale fullscreen job progress should be hidden while offline"
    );
    harness.key_press(eframe::egui::Key::Escape);
    harness.run();

    // When printer comes back online, normal state, temp pills, Inspect Bed, and Start Print unlock.
    status.printer_reachable = true;
    status.last_printer_error = None;
    harness.state_mut().set_status_for_test(status);
    harness.state_mut().set_live_camera_error_for_test(None);
    harness.run();
    assert!(harness.query_by_label("FINISHED").is_some());
    assert!(harness.query_by_label("Noz 27.7/0°C").is_some());
    assert!(harness.query_by_label("CAM ERR").is_none());
    assert!(
        !harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !harness
            .get_by_label("Start Print")
            .accesskit_node()
            .is_disabled()
    );

    // If pmttmd itself becomes unreachable (status_error), top bar switches to OFFLINE.
    harness
        .state_mut()
        .set_status_error_for_test(Some("connection refused".into()));
    harness.run();
    assert!(harness.query_by_label("OFFLINE").is_some());
    assert!(harness.query_by_label("Noz 27.7/0°C").is_none());
    assert!(
        harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        harness
            .get_by_label("Start Print")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn reconnect_during_paused_button_press_never_triggers_unintended_resume() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let resume_hit = Arc::new(AtomicBool::new(false));
    let resume_bg = Arc::clone(&resume_hit);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let resume_bg = Arc::clone(&resume_bg);
            thread::spawn(move || {
                let mut s = stream;
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let line = req.lines().next().unwrap_or("");
                if line.starts_with("POST /api/v1/job/resume ") {
                    resume_bg.store(true, Ordering::SeqCst);
                }
                let body = if line.starts_with("GET /api/v1/files") {
                    r#"{"storage":"usb","path":"/usb/","files":[]}"#
                } else {
                    r#"{"ok":true,"message":"ok"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });

    let cfg = DesktopConfig {
        daemon_url: format!("http://{addr}"),
        camera_live: false,
        ..Default::default()
    };
    let mut app = PmttmApp::new(&eframe::egui::Context::default(), cfg);

    // Armed PAUSED job currently offline.
    let mut paused_offline = sample_status();
    paused_offline.printer_reachable = false;
    paused_offline.printer.state = "PAUSED".into();
    paused_offline.safety.armed = true;
    app.set_status_for_test(paused_offline.clone());

    let mut harness = Harness::builder()
        .with_size(vec2(1280.0, 720.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), app);
    pmttm_chat_theme().apply(&harness.ctx);
    harness.step();

    // Pointer press over the disabled Resume button while offline.
    let btn_center = harness.get_by_label("Resume").rect().center();
    harness
        .input_mut()
        .events
        .push(eframe::egui::Event::PointerMoved(btn_center));
    harness
        .input_mut()
        .events
        .push(eframe::egui::Event::PointerButton {
            pos: btn_center,
            button: eframe::egui::PointerButton::Primary,
            pressed: true,
            modifiers: eframe::egui::Modifiers::NONE,
        });
    harness.step();

    // Printer reconnects as PAUSED before mouse release.
    let mut paused_online = paused_offline;
    paused_online.printer_reachable = true;
    harness.state_mut().set_status_for_test(paused_online);
    harness
        .input_mut()
        .events
        .push(eframe::egui::Event::PointerButton {
            pos: btn_center,
            button: eframe::egui::PointerButton::Primary,
            pressed: false,
            modifiers: eframe::egui::Modifiers::NONE,
        });
    harness.step();

    thread::sleep(Duration::from_millis(120));
    assert!(
        !resume_hit.load(Ordering::SeqCst),
        "reconnecting between mouse-down and mouse-up must not dispatch Resume"
    );
}

#[test]
fn startup_connecting_state_and_daemon_switch_clear_stale_controls() {
    let app = PmttmApp::new(
        &eframe::egui::Context::default(),
        DesktopConfig {
            offline_test: true,
            ..Default::default()
        },
    );
    let mut harness = Harness::builder()
        .with_size(vec2(1440.0, 900.0))
        .build_ui_state(|ui, app: &mut PmttmApp| app.render_ui(ui), app);
    pmttm_chat_theme().apply(&harness.ctx);
    harness.step();

    // Before first status poll, top bar and USB card agree on CONNECTING (not offline).
    assert!(harness.query_by_label("CONNECTING").is_some());
    assert!(harness.query_by_label("Connecting to pmttmd…").is_some());
    assert!(
        harness
            .query_by_label("Printer is offline / unreachable.")
            .is_none()
    );
    assert!(
        harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );

    // Populate an armed online status, then change daemon URL in Settings:
    // cached status must clear back to CONNECTING with Inspect Bed disabled.
    let mut online = sample_status();
    online.safety.armed = true;
    harness.state_mut().set_status_for_test(online);
    harness.run();
    assert!(
        !harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );

    harness.get_by_label("Settings").click();
    harness.run();
    let url_input = harness.get_by_label("pmttmd daemon URL");
    url_input.click();
    url_input.type_text("/alt");
    harness.run();
    harness.get_by_label("Save Settings").click();
    harness.run();
    harness.get_by_label("Close").click();
    harness.run();

    assert!(harness.query_by_label("CONNECTING").is_some());
    assert!(
        harness
            .get_by_label("Inspect Bed")
            .accesskit_node()
            .is_disabled()
    );
}
