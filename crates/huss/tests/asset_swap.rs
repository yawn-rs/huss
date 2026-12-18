use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn write(path: &Path, text: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

#[test]
#[cfg(unix)]
fn non_rs_asset_change_triggers_swap_and_on_swap_hook() {
    let dir = std::env::temp_dir().join(format!("huss-asset-swap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"libpkg\", \"app\"]\n",
    );
    write(
        &dir.join("huss.toml"),
        r#"[[watch]]
path = "locales"
ext = ["ftl"]
owner = "libpkg/src/m2.rs"
"#,
    );
    write(&dir.join("assets/msg.json"), "hello-v1");
    write(&dir.join("locales/en.ftl"), "greeting-v1");

    write(
        &dir.join("libpkg/Cargo.toml"),
        "[package]\nname = \"libpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &dir.join("libpkg/src/lib.rs"),
        "pub mod m1;\npub mod m2;\npub mod m3;\npub mod m4;\npub mod m5;\n",
    );
    write(
        &dir.join("libpkg/src/m1.rs"),
        "pub fn msg() -> &'static str { include_str!(\"../../assets/msg.json\") }\n",
    );
    write(
        &dir.join("libpkg/src/m2.rs"),
        "pub fn ftl() -> &'static str { include_str!(\"../../locales/en.ftl\") }\n",
    );
    write(&dir.join("libpkg/src/m3.rs"), "pub fn h3() -> u32 { 3 }\n");
    write(&dir.join("libpkg/src/m4.rs"), "pub fn h4() -> u32 { 4 }\n");
    write(&dir.join("libpkg/src/m5.rs"), "pub fn h5() -> u32 { 5 }\n");

    write(
        &dir.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nlibpkg = { path = \"../libpkg\" }\n",
    );
    write(
        &dir.join("app/src/main.rs"),
        r#"use std::sync::{OnceLock, RwLock};

static CACHED: OnceLock<RwLock<(String, String, u32)>> = OnceLock::new();

fn cached() -> &'static RwLock<(String, String, u32)> {
    CACHED.get_or_init(|| {
        RwLock::new((
            libpkg::m1::msg().to_string(),
            libpkg::m2::ftl().to_string(),
            0,
        ))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn __huss_on_swap(ptr: *const u8, len: usize) {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = std::str::from_utf8(bytes).unwrap_or("");
    if text.contains("libpkg__m1") || text.contains("libpkg__m2") {
        let mut g = cached().write().unwrap();
        g.0 = libpkg::m1::msg().to_string();
        g.1 = libpkg::m2::ftl().to_string();
        g.2 += 1;
    }
}

fn main() {
    let pid = std::process::id();
    loop {
        let (a, b, n) = cached().read().unwrap().clone();
        println!("OUT pid={pid} {a}|{b}|hooks={n}");
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}
"#,
    );

    let huss_bin = env!("CARGO_BIN_EXE_huss");
    let mut child = Command::new(huss_bin)
        .args(["run", "-p", "app"])
        .current_dir(&dir)
        .env("HUSS_SPLIT_LINES", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn huss");

    let (tx, rx) = mpsc::channel::<(bool, String)>();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let tx_out = tx.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx_out.send((true, line));
        }
    });
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send((false, line));
        }
    });

    let mut log = Vec::new();
    let wait_for = |needle: &str, timeout: Duration, log: &mut Vec<String>| -> String {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok((is_out, line)) => {
                    log.push(format!("{} {line}", if is_out { "OUT" } else { "ERR" }));
                    if line.contains("swap failed") {
                        panic!("unexpected swap failure: {line}\nlog:\n{}", log.join("\n"));
                    }
                    if is_out && line.contains(needle) {
                        return line;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        panic!("timed out waiting for {needle:?}\nlog:\n{}", log.join("\n"));
    };

    let first = wait_for("hello-v1|greeting-v1|hooks=0", Duration::from_secs(60), &mut log);
    let pid = first
        .split_whitespace()
        .find(|w| w.starts_with("pid="))
        .expect("pid in output")
        .to_string();

    std::thread::sleep(Duration::from_millis(800));

    // 1. Edit auto-discovered include_str! asset (assets/msg.json)
    write(&dir.join("assets/msg.json"), "hello-v2");
    let line = wait_for("hello-v2|greeting-v1|hooks=1", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted on include_str! asset edit: {line}");

    // 2. Edit huss.toml watched asset (locales/en.ftl)
    write(&dir.join("locales/en.ftl"), "greeting-v2");
    let line = wait_for("hello-v2|greeting-v2|hooks=2", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted on huss.toml watched asset edit: {line}");

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
