//! The real program, in a throwaway data folder, on a loopback port.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The proxy and the VPN guard are in the settings: when they can't be read, no torrent may start without them.
#[test]
fn damaged_settings_stop_the_start_with_a_plain_message() {
    let dir = std::env::temp_dir().join(format!("drift-srv-bad-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), "{ not json").unwrap();
    // Twice: the first start must not make the second one look like a first run.
    for _ in 0..2 {
        let mut server = Command::new(env!("CARGO_BIN_EXE_drift-server"))
            .arg("--data-dir")
            .arg(&dir)
            .args(["--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while server.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let ended = server.try_wait().unwrap();
        let _ = server.kill();
        let said = String::from_utf8_lossy(&server.wait_with_output().unwrap().stderr).into_owned();
        assert!(ended.is_some_and(|s| !s.success()), "it started anyway: {said}");
        assert!(said.contains("settings.json") && said.contains("proxy"), "{said}");
        assert!(!dir.join("session").exists(), "the torrent engine was started");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
