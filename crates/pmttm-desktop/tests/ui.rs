use eframe::egui::vec2;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use pmttm_core::{
    ActiveJob, ActiveRecording, CameraStatus, PrinterStatus, RunMetadata, RunOutcome, SafetyState,
    StatusResponse, StorageInfo,
};
use pmttm_desktop::app::{DesktopConfig, PmttmApp, WorkbenchTab};
use pmttm_desktop::chat_dock::pmttm_chat_theme;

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
        rating: Some(5),
        notes: Vec::new(),
    }]);

    harness.step();
    assert!(harness.state_mut().chat_dock_mut().open);

    harness.state_mut().set_tab(WorkbenchTab::Runs);
    harness.step();
    assert!(harness.query_by_label("Open review").is_some());
    assert!(harness.query_by_label("Ask Chat to review").is_some());
}
