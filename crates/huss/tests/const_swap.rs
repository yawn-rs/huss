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
fn split_package_constants_swap_with_dependents() {
    let dir = std::env::temp_dir().join(format!("huss-const-swap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"libpkg\", \"app\"]\n",
    );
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
        "const PRIV: u32 = 10;\npub fn priv_val() -> u32 { PRIV }\n",
    );
    write(
        &dir.join("libpkg/src/m2.rs"),
        "pub const UNUSED_PUB: u32 = 100;\npub fn unused_pub_val() -> u32 { UNUSED_PUB }\n",
    );
    write(
        &dir.join("libpkg/src/m3.rs"),
        "pub const SHARED: u32 = 1000;\npub fn shared_val() -> u32 { SHARED }\n",
    );
    write(&dir.join("libpkg/src/m4.rs"), "pub fn h4() -> u32 { 4 }\n");
    write(&dir.join("libpkg/src/m5.rs"), "pub fn h5() -> u32 { 5 }\n");

    write(
        &dir.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nlibpkg = { path = \"../libpkg\" }\n",
    );
    write(
        &dir.join("app/src/main.rs"),
        r#"fn report() -> String {
    format!("{}:{}:{}", libpkg::m1::priv_val(), libpkg::m2::unused_pub_val(), libpkg::m3::SHARED)
}

fn main() {
    let pid = std::process::id();
    loop {
        println!("OUT pid={pid} {}", report());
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

    let first = wait_for("10:100:1000", Duration::from_secs(60), &mut log);
    let pid = first
        .split_whitespace()
        .find(|w| w.starts_with("pid="))
        .expect("pid in output")
        .to_string();

    // Confirm libpkg was actually split
    assert!(
        dir.join("target/huss/split/libpkg.json").is_file(),
        "expected libpkg to be split"
    );
    // Let huss finish prewarm/prime and register its file watcher
    std::thread::sleep(Duration::from_millis(800));

    // 1. Private constant in split library package with dependent app
    write(
        &dir.join("libpkg/src/m1.rs"),
        "const PRIV: u32 = 20;\npub fn priv_val() -> u32 { PRIV }\n",
    );
    let line = wait_for("20:100:1000", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted on private const edit: {line}");

    // 2. Public constant in split library package NOT used by app
    write(
        &dir.join("libpkg/src/m2.rs"),
        "pub const UNUSED_PUB: u32 = 200;\npub fn unused_pub_val() -> u32 { UNUSED_PUB }\n",
    );
    let line = wait_for("20:200:1000", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted on unused pub const edit: {line}");

    // 3. Public constant in split library package USED by app
    write(
        &dir.join("libpkg/src/m3.rs"),
        "pub const SHARED: u32 = 2000;\npub fn shared_val() -> u32 { SHARED }\n",
    );
    let line = wait_for("20:200:2000", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted on shared pub const edit: {line}");

    // 4. Subsequent edit in app must keep seeing the updated SHARED=2000
    write(
        &dir.join("app/src/main.rs"),
        r#"fn report() -> String {
    format!("v2:{}:{}:{}", libpkg::m1::priv_val(), libpkg::m2::unused_pub_val(), libpkg::m3::SHARED)
}

fn main() {
    let pid = std::process::id();
    loop {
        println!("OUT pid={pid} {}", report());
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}
"#,
    );
    let line = wait_for("v2:20:200:2000", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted on subsequent app edit: {line}");

    // 5. Add a brand-new module file (new split sub-crate) in libpkg
    write(
        &dir.join("libpkg/src/m6.rs"),
        "pub fn extra() -> u32 { 7 }\n",
    );
    write(
        &dir.join("libpkg/src/lib.rs"),
        "pub mod m1;\npub mod m2;\npub mod m3;\npub mod m4;\npub mod m5;\npub mod m6;\n",
    );
    std::thread::sleep(Duration::from_millis(1200));

    // 6. Edit another sub-crate (m1) in a later swap to import & call the new sub-crate (m6)
    write(
        &dir.join("libpkg/src/m1.rs"),
        "const PRIV: u32 = 20;\npub fn priv_val() -> u32 { PRIV + crate::m6::extra() }\n",
    );
    let line = wait_for("v2:27:200:2000", Duration::from_secs(30), &mut log);
    assert!(line.contains(&pid), "restarted when importing swap-created sub-crate: {line}");

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
