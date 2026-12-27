use egui_kittest::{Harness, kittest::Queryable};
use pmttm_core::{
    CameraStatus, PrinterStatus, RunMetadata, RunOutcome, SafetyState, StatusResponse, StorageInfo,
};
use pmttm_desktop::app::{DesktopConfig, PmttmApp, WorkbenchTab};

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
    }
}

#[test]
fn desktop_workbench_renders_live_and_runs_tabs_with_chat_dock() {
    let mut app = PmttmApp::new(
        &eframe::egui::Context::default(),
        DesktopConfig {
            offline_test: true,
            ..Default::default()
        },
    );
    app.set_status_for_test(sample_status());
    app.set_runs_for_test(vec![RunMetadata {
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

    let mut harness = Harness::builder()
        .with_size(eframe::egui::vec2(1440.0, 900.0))
        .build_ui_state(
            |ui, app: &mut PmttmApp| {
                app.render_ui(ui);
            },
            app,
        );

    harness.step();
    assert!(harness.state_mut().chat_dock_mut().open);

    harness.state_mut().set_tab(WorkbenchTab::Runs);
    harness.step();
    assert!(harness.query_by_label("Open review").is_some());
    assert!(harness.query_by_label("Ask Chat to review").is_some());
}
