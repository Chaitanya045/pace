//! Real end-to-end interoperability test between `pace-client-core` and the live `pace` host binary.

use pace_client_core::client::{ClientConfig, ClientError, ConnectionState, PaceClientCore};
use pace_client_core::ffi::parse_pairing_qr;
use pace_client_core::identity::ClientIdentity;
use serde_json::json;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use uuid::Uuid;

struct TestDaemonGuard {
    child: Option<Child>,
    temp_dir: PathBuf,
}

impl TestDaemonGuard {
    fn shutdown_and_cleanup(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

impl Drop for TestDaemonGuard {
    fn drop(&mut self) {
        self.shutdown_and_cleanup();
    }
}

fn resolve_pace_binary() -> PathBuf {
    if let Some(env_bin) = std::env::var_os("PACE_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return p;
        }
        panic!("PACE_BIN points to a missing file: {}", p.display());
    }

    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let exe = format!("pace{}", std::env::consts::EXE_SUFFIX);
    let debug_bin = workspace_root.join("target/debug").join(&exe);
    if debug_bin.is_file() {
        return debug_bin;
    }
    let release_bin = workspace_root.join("target/release").join(&exe);
    if release_bin.is_file() {
        return release_bin;
    }

    panic!(
        "pace host binary not found at {} or {}; build it first with `cargo build --locked --bin pace` (or set PACE_BIN)",
        debug_bin.display(),
        release_bin.display()
    );
}

#[tokio::test]
async fn live_pace_daemon_pair_rpc_audio_and_revoke_interop() {
    let pace_bin = resolve_pace_binary();

    let temp_dir = std::env::temp_dir().join(format!("pace-interop-{}", Uuid::new_v4().simple()));
    let mut guard = TestDaemonGuard {
        child: None,
        temp_dir: temp_dir.clone(),
    };
    let xdg_config = temp_dir.join("config");
    let xdg_data = temp_dir.join("data");
    let xdg_cache = temp_dir.join("cache");
    let xdg_state = temp_dir.join("state");
    let empty_assets = temp_dir.join("empty-assets");
    for dir in [
        &xdg_config,
        &xdg_data,
        &xdg_cache,
        &xdg_state,
        &empty_assets,
    ] {
        fs::create_dir_all(dir).expect("failed to create isolated interop directory");
    }

    let mut cmd = Command::new(&pace_bin);
    cmd.arg("pair")
        .arg("--assets-dir")
        .arg(&empty_assets)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CACHE_HOME", &xdg_cache)
        .env("XDG_STATE_HOME", &xdg_state)
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().unwrap_or_else(|e| {
        panic!("failed to spawn `{}` pair: {e}", pace_bin.display());
    });
    let stdout = child.stdout.take().expect("daemon stdout must be piped");
    let stderr = child.stderr.take().expect("daemon stderr must be piped");
    guard.child = Some(child);

    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let (uri_tx, uri_rx) = mpsc::channel::<String>();

    let logs_out = Arc::clone(&logs);
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(rest) = line.split_once("Pairing URI:").map(|(_, r)| r.trim())
                && rest.starts_with("pace://p1?")
            {
                let _ = uri_tx.send(rest.to_string());
            }
            let mut buf = logs_out.lock().unwrap();
            if buf.len() < 200 {
                buf.push(format!("[stdout] {line}"));
            }
        }
    });

    let logs_err = Arc::clone(&logs);
    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let mut buf = logs_err.lock().unwrap();
            if buf.len() < 200 {
                buf.push(format!("[stderr] {line}"));
            }
        }
    });

    let pairing_uri = uri_rx.recv_timeout(Duration::from_secs(15)).unwrap_or_else(|e| {
        let dump = logs.lock().unwrap().join("\n");
        panic!("Timed out waiting for `Pairing URI:` from `pace pair` ({e}). Daemon output:\n{dump}");
    });

    let preview = parse_pairing_qr(pairing_uri.clone())
        .expect("pairing URI emitted by `pace pair` should parse cleanly");
    assert!(
        !preview.is_manual_code,
        "QR URI emitted by `pace pair` should carry a full token, not a manual code"
    );

    let client_cfg = if preview.direct_addrs.is_empty() {
        ClientConfig::default()
    } else {
        ClientConfig::local_only()
    };
    let identity = ClientIdentity::generate().expect("client identity generation should succeed");
    let client = PaceClientCore::new(identity, client_cfg, None)
        .expect("PaceClientCore::new should succeed");

    // 1. Pair with the live daemon via QR URI.
    let paired = client
        .pair_with_qr(&pairing_uri, "Pixel Test")
        .await
        .unwrap_or_else(|e| {
            let dump = logs.lock().unwrap().join("\n");
            panic!("pair_with_qr failed: {e}. Preview={preview:?}\nDaemon output:\n{dump}");
        });
    assert_eq!(paired.host_endpoint_id, preview.host_endpoint_id);
    assert!(
        paired.device_id.starts_with("dev_"),
        "unexpected device_id: {}",
        paired.device_id
    );
    assert!(!paired.host_name.is_empty());

    // 2. Verify devices.json exists with mode 0600 on Unix and records the paired device_id.
    let devices_path = xdg_config.join("pace").join("devices.json");
    assert!(
        devices_path.is_file(),
        "expected devices.json at {}",
        devices_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&devices_path)
            .expect("stat devices.json")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "devices.json must have 0600 permissions, got {:o}",
            mode
        );
    }
    let devices_raw = fs::read_to_string(&devices_path).expect("read devices.json");
    assert!(
        devices_raw.contains(&paired.device_id),
        "devices.json should contain paired device_id {}",
        paired.device_id
    );

    // 3. Connect authenticated session.
    client
        .connect(&paired, true)
        .await
        .expect("connect to live daemon should succeed");
    assert_eq!(client.state(), ConnectionState::Connected);

    // 4. Exercise control-plane RPCs + API key secret-hygiene check.
    let snapshot_before = client
        .get_snapshot()
        .await
        .expect("host.get_snapshot should succeed");
    assert!(snapshot_before.is_object());

    let catalog = client
        .get_models_catalog()
        .await
        .expect("models.catalog should succeed");
    assert!(catalog.is_object());

    let keys_before = client.list_keys().await.expect("keys.list should succeed");
    assert!(keys_before.get("keys").is_some());

    let test_secret = "sk-test-interop-not-real-12345";
    let set_resp = client
        .set_api_key("openai", test_secret, false)
        .await
        .expect("keys.set with validate=false should succeed offline");
    assert!(
        !set_resp.to_string().contains(test_secret),
        "keys.set response must never echo raw API key"
    );

    let keys_after = client
        .list_keys()
        .await
        .expect("keys.list after set should succeed");
    let keys_after_raw = keys_after.to_string();
    assert!(
        !keys_after_raw.contains(test_secret),
        "keys.list must never echo raw API key"
    );
    let openai_configured = keys_after["keys"]
        .as_array()
        .expect("keys.list must return keys array")
        .iter()
        .any(|entry| {
            entry.get("provider").and_then(|v| v.as_str()) == Some("openai")
                && entry.get("configured").and_then(|v| v.as_bool()) == Some(true)
        });
    assert!(
        openai_configured,
        "keys.list must show openai configured=true; got: {keys_after_raw}"
    );

    let snapshot_after = client
        .get_snapshot()
        .await
        .expect("host.get_snapshot after keys.set should succeed");
    assert!(
        !snapshot_after.to_string().contains(test_secret),
        "host.get_snapshot must never echo raw API key"
    );

    // 5. Browse workspaces & apply config patch.
    let browse = client
        .browse_workspaces(None)
        .await
        .expect("workspaces.browse should succeed");
    assert!(browse.is_object());

    let apply_resp = client
        .apply_config(json!({ "host_denoiser": "off" }))
        .await
        .expect("config.apply should succeed");
    assert_eq!(
        apply_resp.get("applied").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        apply_resp["active_config"]["audio"]["host_denoiser"].as_str(),
        Some("off")
    );
    // Cancel any background asset download job triggered against empty-assets.
    let _ = client.cancel_assets(None).await;

    // 6. Push 5 x 20 ms 48 kHz capture PCM16 frames and poll 24 kHz playback.
    let frame_48k: Vec<i16> = (0..960)
        .map(|i| {
            let phase = (i as f32) * std::f32::consts::TAU * 440.0 / 48_000.0;
            (phase.sin() * 8_000.0) as i16
        })
        .collect();
    for _ in 0..5 {
        client
            .push_capture_pcm16(48_000, &frame_48k)
            .expect("push_capture_pcm16 should succeed");
    }
    let playback = client
        .poll_playback_pcm16()
        .expect("poll_playback_pcm16 should succeed");
    assert_eq!(playback.len(), 480);
    assert!(
        client.audio_stats().uplink_frames_sent >= 5,
        "expected uplink_frames_sent >= 5, got {}",
        client.audio_stats().uplink_frames_sent
    );

    // 7. Revoke this device and wait for state == Revoked.
    let revoke_res = client.revoke_device(&paired.device_id).await;
    // The daemon may send the RPC response before closing with CLOSE_REVOKED, or close concurrently.
    if let Err(err) = revoke_res {
        assert!(
            matches!(err, ClientError::Revoked),
            "expected Ok or Revoked from self-revoke, got {err}"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while client.state() != ConnectionState::Revoked && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        client.state(),
        ConnectionState::Revoked,
        "client did not transition to Revoked within 5s"
    );

    // 8. Reconnecting with revoked credentials must fail with AuthFailed or Revoked.
    let reconnect_err = client
        .connect(&paired, true)
        .await
        .expect_err("reconnecting a revoked device must fail");
    assert!(
        matches!(
            reconnect_err,
            ClientError::AuthFailed(_) | ClientError::Revoked
        ),
        "expected AuthFailed or Revoked on reconnect, got: {reconnect_err}"
    );

    // Verify RAII cleanup removes temp dir and terminates daemon cleanly.
    guard.shutdown_and_cleanup();
    assert!(
        !temp_dir.exists(),
        "expected temp dir {} to be removed",
        temp_dir.display()
    );
}
