//! The real program, asked to stop while a browser follows its events.
#![cfg(windows)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
}
const CTRL_BREAK: u32 = 1;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;

/// A simulator that notes when it is asked to end. Only `cargo test --workspace` builds it.
fn install_simulator(data: &Path) -> bool {
    let exe = Path::new(env!("CARGO_BIN_EXE_drift-server")).with_file_name("drift-example-simulator-plugin.exe");
    if !exe.exists() {
        eprintln!("{} isn't built, so the simulator part is not tested", exe.display());
        return false;
    }
    let dir = data.join("plugins/sim");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(exe, dir.join("plugin.exe")).unwrap();
    std::fs::write(dir.join("plugin.json"), r#"{"id":"sim","name":"Sim","version":"1.0.0","api":1,"kinds":["simulator"],"exec":["plugin.exe"]}"#).unwrap();
    true
}

fn running(exe: &Path) -> bool {
    // A program that runs can't be opened for writing.
    std::fs::OpenOptions::new().write(true).open(exe).is_err()
}

#[test]
fn it_stops_soon_with_a_browser_connected_and_takes_its_simulators_along() {
    let dir = std::env::temp_dir().join(format!("drift-srv-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let simulator = install_simulator(&dir);
    std::fs::write(dir.join("settings.json"), r#"{"schema":1,"dht":false,"plugins":["sim"]}"#).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_drift-server"))
        .arg("--data-dir")
        .arg(&dir)
        .args(["--bind", "127.0.0.1:0"])
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(server.stdout.take().unwrap());
    let (mut addr, mut token, mut line) = (String::new(), String::new(), String::new());
    while token.is_empty() && out.read_line(&mut line).unwrap() > 0 {
        if let Some((_, a)) = line.split_once("http://") {
            addr = a.trim().into();
        }
        if line.starts_with("Access token") {
            token = line.rsplit(' ').next().unwrap().trim().into();
        }
        line.clear();
    }

    let mut events = TcpStream::connect(&addr).unwrap();
    events.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    write!(events, "GET /api/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n").unwrap();
    let mut got = [0u8; 4096];
    let n = events.read(&mut got).unwrap();
    assert!(got[..n].starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&got[..n]));
    let plugin = dir.join("plugins/sim/plugin.exe");
    if simulator {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !running(&plugin) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(running(&plugin), "the simulator never started");
    }

    // SAFETY: two plain numbers; the group is the server's own.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK, server.id()) } != 0;
    if !sent {
        let _ = server.kill();
        panic!("couldn't send the signal: {}", std::io::Error::last_os_error());
    }
    let asked = Instant::now();
    while server.try_wait().unwrap().is_none() && asked.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = server.try_wait().unwrap();
    let _ = server.kill();
    let _ = server.wait();
    assert!(ended.is_some_and(|s| s.success()), "{ended:?} after {:?}", asked.elapsed());
    assert!(asked.elapsed() < Duration::from_secs(9), "docker kills after 10 s");
    // The events end instead of breaking off, so the browser knows to connect again.
    let mut rest = Vec::new();
    events.read_to_end(&mut rest).unwrap();
    assert!(rest.ends_with(b"0\r\n\r\n"), "{}", String::from_utf8_lossy(&rest));
    assert!(!simulator || !running(&plugin), "the simulator was left running");
    let _ = std::fs::remove_dir_all(&dir);
}
