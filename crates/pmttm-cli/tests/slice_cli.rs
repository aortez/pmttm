#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pmttm-cli-slice-{label}-{}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn fake_bgcode_bytes() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"GCDE");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());

    let push_raw = |buf: &mut Vec<u8>, btype: u16, body: &[u8]| {
        buf.extend_from_slice(&btype.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(body);
        buf.extend_from_slice(&0u32.to_le_bytes());
    };
    push_raw(&mut out, 0, b"Producer=PrusaSlicer 2.9.4\n");
    push_raw(
        &mut out,
        3,
        b"printer_model=COREONE\nfilament_type=PLA\nnozzle_diameter=0.4\nlayer_height=0.2\nfill_density=15%\ntemperature=225\nbed_temperature=60\n",
    );

    push_raw(
        &mut out,
        4,
        b"estimated printing time (normal mode)=18m 12s\ntotal filament used [g]=7.40\n",
    );
    push_raw(&mut out, 1, b"G28\nG1 X10 Y10 E0.5\n");
    out
}

fn write_fake_slicer(dir: &Path, fixture: &Path) -> PathBuf {
    let p = dir.join("fake-prusa-slicer.sh");
    let body = format!(
        r#"#!/bin/sh
set -eu
out=""
for a in "$@"; do
  case "$a" in
    --output=*) out="${{a#--output=}}" ;;
  esac
done
cp "{}" "$out"
"#,
        fixture.display()
    );
    fs::write(&p, body).unwrap();
    let mut perms = fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&p, perms).unwrap();
    p
}

fn pmttm_bin() -> &'static str {
    env!("CARGO_BIN_EXE_pmttm")
}

#[test]
fn cli_slice_works_offline_and_emits_structured_json() {
    let dir = temp_dir("offline");
    let model = dir.join("bracket.stl");
    fs::write(&model, b"solid b\nendsolid b\n").unwrap();
    let cfg = dir.join("profile.ini");
    fs::write(&cfg, "printer_model = COREONE\n").unwrap();
    let fixture = dir.join("fixture.bgcode");
    let bgcode = fake_bgcode_bytes();
    fs::write(&fixture, &bgcode).unwrap();
    let slicer = write_fake_slicer(&dir, &fixture);

    let out = Command::new(pmttm_bin())
        .args([
            "--url",
            "http://127.0.0.1:1",
            "--json",
            "slice",
            model.to_str().unwrap(),
            "--config",
            cfg.to_str().unwrap(),
            "--slicer",
            slicer.to_str().unwrap(),
            "--layer-height",
            "0.2",
            "--fill-density",
            "15%",
            "--center",
            "125,110",
        ])
        .output()
        .expect("run pmttm slice");

    assert!(
        out.status.success(),
        "pmttm slice failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json output");
    assert_eq!(json["binary_gcode"], true);
    assert_eq!(json["bytes"], bgcode.len() as u64);
    assert_eq!(json["metadata"]["printer_model"], "COREONE");
    assert_eq!(json["metadata"]["estimated_time"], "18m 12s");
    assert!(json.get("uploaded").is_none());
    assert!(dir.join("bracket.bgcode").is_file());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_slice_upload_sends_bgcode_and_never_starts_print() {
    let dir = temp_dir("upload");
    let model = dir.join("clip.stl");
    fs::write(&model, b"solid c\nendsolid c\n").unwrap();
    let cfg = dir.join("profile.ini");
    fs::write(&cfg, "printer_model = COREONE\n").unwrap();
    let fixture = dir.join("fixture.bgcode");
    let bgcode = fake_bgcode_bytes();
    fs::write(&fixture, &bgcode).unwrap();
    let slicer = write_fake_slicer(&dir, &fixture);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_reqs = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let start_called = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::new(AtomicBool::new(false));
    let captured_bg = Arc::clone(&captured_reqs);
    let start_bg = Arc::clone(&start_called);
    let stop_bg = Arc::clone(&server_stop);

    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !stop_bg.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let end = header_end.unwrap_or(raw.len());
                    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
                    let req_line = head.lines().next().unwrap_or("").to_owned();
                    if req_line.contains("/print/start") {
                        start_bg.store(true, Ordering::SeqCst);
                    }
                    let body = raw[end..].to_vec();
                    captured_bg.lock().unwrap().push((req_line, body.clone()));

                    let resp_body = format!(
                        r#"{{"ok":true,"remote_path":"/usb/custom.bgcode","bytes":{}}}"#,
                        body.len()
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let out = Command::new(pmttm_bin())
        .args([
            "--url",
            &format!("http://{addr}"),
            "--json",
            "slice",
            model.to_str().unwrap(),
            "--config",
            cfg.to_str().unwrap(),
            "--slicer",
            slicer.to_str().unwrap(),
            "--upload",
            "--remote-name",
            "custom.bgcode",
            "--no-overwrite",
        ])
        .output()
        .expect("run pmttm slice --upload");

    server_stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "pmttm slice --upload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!start_called.load(Ordering::SeqCst));

    let reqs = captured_reqs.lock().unwrap().clone();
    assert_eq!(
        reqs.len(),
        1,
        "expected exactly one upload request: {reqs:?}"
    );
    let (req_line, uploaded_bytes) = &reqs[0];
    assert!(
        req_line.starts_with("POST /api/v1/files/upload?"),
        "unexpected request: {req_line}"
    );
    assert!(req_line.contains("name=custom.bgcode"), "{req_line}");
    assert!(req_line.contains("overwrite=false"), "{req_line}");
    assert_eq!(uploaded_bytes, &bgcode);

    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["uploaded"]["remote_path"], "/usb/custom.bgcode");
    assert_eq!(json["uploaded"]["bytes"], bgcode.len() as u64);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_rejects_remote_name_without_upload() {
    let out = Command::new(pmttm_bin())
        .args(["slice", "part.stl", "--remote-name", "part.bgcode"])
        .output()
        .expect("run pmttm");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--upload"), "unexpected stderr: {stderr}");
}
