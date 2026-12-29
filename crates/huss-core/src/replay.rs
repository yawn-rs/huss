use crate::cargo::{Artifact, CargoRun, KillGroup, Parsed, own_group, parse_json_line};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Instant, SystemTime};

pub const LOG_ENV: &str = "YAWN_REPLAY_LOG";
/// Cargo wraps every crate of the build in it, not only the members of the workspace: the libraries
/// of a project are path dependencies outside the generated workspace
const WRAPPER_ENV: &str = "RUSTC_WRAPPER";
const WORKSPACE_WRAPPER_ENV: &str = "RUSTC_WORKSPACE_WRAPPER";
/// The directories whose crates are noted (the project and its libraries); the other crates only
/// pass through
const ROOTS_ENV: &str = "YAWN_REPLAY_ROOTS";
/// The wrapper that was set before this one, which still has to run rustc
const INNER_ENV: &str = "YAWN_REPLAY_INNER";

/// When `yawn` is started by cargo as its rustc wrapper, notes the command line for later
/// replay and then becomes rustc
pub fn shim() -> Option<ExitCode> {
    let log = std::env::var_os(LOG_ENV)?;
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let rustc = args.get(1)?;
    if Path::new(rustc).file_stem().is_none_or(|s| s != "rustc") {
        return None;
    }
    let mut argv: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let original = argv.clone();
    let hot = ours_in(&argv).then(|| crate::hot::rewrite(&mut argv)).flatten();
    let log_it = |argv: &[String]| {
        let name = argv.iter().position(|a| a == "--crate-name").and_then(|i| argv.get(i + 1));
        let ours = match (std::env::var_os(ROOTS_ENV), std::env::var_os("CARGO_MANIFEST_DIR")) {
            (Some(roots), Some(dir)) => {
                std::env::split_paths(&roots).any(|r| Path::new(&dir).starts_with(r))
            }
            _ => true,
        };
        if let Some(name) = name
            && ours
            && name != "___"
            && !name.starts_with("build_script")
            && !argv.iter().any(|a| a.starts_with("--print"))
        {
            let env: Vec<(String, String)> = std::env::vars().collect();
            let cwd = std::env::current_dir().unwrap_or_default();
            let line = serde_json::json!({ "cwd": cwd, "argv": argv, "env": env }).to_string();
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                let _ = writeln!(f, "{line}");
            }
        }
    };
    let rustc_command = |argv: &[String]| {
        let mut c = match std::env::var_os(INNER_ENV) {
            Some(inner) => {
                let mut c = Command::new(inner);
                c.args(argv);
                c
            }
            None => {
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..]);
                c
            }
        };
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                c.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    Ok(())
                });
            }
        }
        c
    };
    if let Some(hot) = hot {
        // the copy that can be swapped is compiled first: a function it does not compile with (a
        // future that is not `Send` once boxed, say) is left as it is, and when the rest does not
        // compile either the crate is built from its own sources, without swaps
        let mut held: Vec<String>;
        let mut attempts = 0;
        let mut run_argv: Vec<String>;
        let mut group_logs: Vec<Vec<String>>;
        let mut turned_off = false;
        let mut split_user_error = false;
        let ok = loop {
        run_argv = argv.clone();
        group_logs = Vec::new();
        match crate::split::compile(&argv, &hot, &rustc_command) {
            crate::split::Outcome::Whole => {}
            crate::split::Outcome::Split { argv: a, groups } => {
                run_argv = a;
                group_logs = groups;
            }
            crate::split::Outcome::Killed(sig) => {
                return Some(ExitCode::from((128 + sig) as u8));
            }
            crate::split::Outcome::Invalid(errors) => {
                for e in &errors {
                    eprintln!("huss: syntax error in {e}");
                }
                eprintln!("huss: not compiling the crate until the syntax is fixed");
                return Some(ExitCode::FAILURE);
            }
            crate::split::Outcome::Failed(lines) => {
                // a function that does not compile as a swap is left out first; a crate that
                // still does not come apart is built whole, with its swaps
                held = lines;
                attempts += 1;
                if std::env::var_os("HUSS_SHOW_HELD").is_some() {
                    for l in &held {
                        { use std::io::Write; if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::var("HUSS_SHOW_HELD").unwrap_or_default()) { let _ = writeln!(f, "HELD {}", l.chars().take(8000).collect::<String>()); } }
                    }
                }
                if attempts <= 20 && hot.exclude(&held) {
                    continue;
                }
                // the whole crate in one rustc can take all the memory there is, so it is not built
                // only to find a mistake of the code again
                if let Some(errors) = crate::split::own_errors(&argv, &held, &rustc_command) {
                    held = errors;
                    split_user_error = true;
                    break false;
                }
                if crate::split::turn_off(&hot, &held) {
                    eprintln!("huss: {} did not come apart, building it whole, which takes more memory", hot.pkg);
                    attempts = 0;
                    turned_off = true;
                    continue;
                }
                split_user_error = true;
                break false;
            }
        }
        let mut cmd = rustc_command(&run_argv);
        cmd.stderr(Stdio::piped());
        let started = std::time::Instant::now();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("yawn: cannot run rustc: {e}");
                return Some(ExitCode::FAILURE);
            }
        };
        held = Vec::new();
        if let Some(err) = child.stderr.take() {
            use std::io::BufRead;
            for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                // what says a stage is done lets cargo start the crates that wait for it
                if line.contains("\"artifact\"") {
                    eprintln!("{line}");
                } else {
                    held.push(line);
                }
            }
        }
        let status = child.wait();
        #[cfg(unix)]
        if let Ok(s) = &status {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = s.signal() {
                return Some(ExitCode::from((128 + sig) as u8));
            }
        }
        if let Some(file) = std::env::var_os("HUSS_TIMES") {
            use std::io::Write;
            let name = run_argv.iter().position(|a| a == "--crate-name").and_then(|i| run_argv.get(i + 1)).cloned().unwrap_or_default();
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
                let _ = writeln!(f, "{name} {:.2}", started.elapsed().as_secs_f32());
            }
        }
        if status.as_ref().is_ok_and(|s| s.success()) {
            break true;
        }
        attempts += 1;
        if std::env::var_os("HUSS_SHOW_HELD").is_some() {
            for l in &held {
                { use std::io::Write; if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::var("HUSS_SHOW_HELD").unwrap_or_default()) { let _ = writeln!(f, "HELD {}", l.chars().take(8000).collect::<String>()); } }
            }
        }
        if attempts > 20 || !hot.exclude(&held) {
            break false;
        }
        };
        if !ok && turned_off {
            crate::split::turn_on(&hot);
        }
        if ok {
            for line in held {
                eprintln!("{line}");
            }
            crate::hot::fix_depinfo(&argv, &hot.copy, &hot.src_dir);
            if !group_logs.is_empty() {
                crate::split::depinfo(&argv, &group_logs, &hot.copy, &hot.src_dir);
                for g in &group_logs {
                    log_it(g);
                }
            }
            log_it(&run_argv);
            return Some(ExitCode::SUCCESS);
        }
        if split_user_error {
            for line in held {
                eprintln!("{line}");
            }
            return Some(ExitCode::FAILURE);
        }
        crate::hot::not_hot(&held);
        // the sources as they are, with what `rewrite` added after the arguments of cargo: the
        // crates this one uses were built with the runtime and are only read with it
        let mut whole = argv.clone();
        whole[..original.len()].clone_from_slice(&original);
        let mut cmd = rustc_command(&whole);
        let status = cmd.status();
        log_it(&whole);
        return Some(match status {
            Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
            Err(e) => {
                eprintln!("yawn: cannot run rustc: {e}");
                ExitCode::FAILURE
            }
        });
    }
    log_it(&argv);
    let mut cmd = match std::env::var_os(INNER_ENV) {
        Some(inner) => {
            let mut c = Command::new(inner);
            c.arg(rustc);
            c
        }
        None => Command::new(rustc),
    };
    cmd.args(&args[2..]);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        eprintln!("yawn: cannot run rustc: {}", cmd.exec());
        Some(ExitCode::FAILURE)
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(s) => Some(ExitCode::from(s.code().unwrap_or(1) as u8)),
            Err(_) => Some(ExitCode::FAILURE),
        }
    }
}

/// Whether the crate being compiled is one of the project's own
fn ours_in(argv: &[String]) -> bool {
    let name = argv.iter().position(|a| a == "--crate-name").and_then(|i| argv.get(i + 1));
    name.is_some_and(|n| n != "___" && !n.starts_with("build_script"))
        && !argv.iter().any(|a| a.starts_with("--print"))
        && match (std::env::var_os(ROOTS_ENV), std::env::var_os("CARGO_MANIFEST_DIR")) {
            (Some(roots), Some(dir)) => {
                std::env::split_paths(&roots).any(|r| Path::new(&dir).starts_with(r))
            }
            _ => false,
        }
}

#[derive(Clone)]
struct Cmd {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    cwd: PathBuf,
    out_dir: PathBuf,
    key: String,
    externs: Vec<String>,
    linked: bool,
    /// Where in the log the command was read, so the latest of two for a crate can be told
    seq: u64,
}

impl Cmd {
    fn parse(line: &str) -> Option<Cmd> {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let strings = |x: &serde_json::Value| -> Vec<String> {
            x.as_array()
                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let argv = strings(v.get("argv")?);
        let env = v
            .get("env")?
            .as_array()?
            .iter()
            .filter_map(|p| {
                let p = p.as_array()?;
                Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))
            })
            .collect();
        let cwd = PathBuf::from(v.get("cwd")?.as_str()?);
        let (mut name, mut extra, mut out_dir) = (None, String::new(), None);
        let (mut externs, mut linked) = (Vec::new(), false);
        let mut i = 1;
        while i < argv.len() {
            let a = argv[i].as_str();
            let next = argv.get(i + 1).map(String::as_str).unwrap_or("");
            let codegen = a.strip_prefix("-C").filter(|c| !c.is_empty()).or(if a == "-C" {
                Some(next)
            } else {
                None
            });
            if let Some(c) = codegen
                && let Some(e) = c.strip_prefix("extra-filename=")
            {
                extra = e.to_string();
            }
            match a {
                "--crate-name" => name = Some(next.to_string()),
                "--out-dir" => out_dir = Some(PathBuf::from(next)),
                "--crate-type" => linked |= matches!(next, "bin" | "cdylib"),
                "--extern" => {
                    if let Some((_, path)) = next.split_once('=')
                        && let Some(stem) = Path::new(path).file_stem().and_then(|s| s.to_str())
                    {
                        externs.push(stem.strip_prefix("lib").unwrap_or(stem).to_string());
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let name = name?;
        Some(Cmd {
            key: format!("{name}{extra}"),
            argv,
            env,
            cwd,
            out_dir: out_dir?,
            externs,
            linked,
            seq: 0,
        })
    }
}

struct DepInfo {
    stamp: (SystemTime, u64),
    targets: Vec<PathBuf>,
    sources: Vec<PathBuf>,
    external: bool,
}

fn split_escaped(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn read_dep_info(path: &Path, cwd: &Path) -> Option<DepInfo> {
    let meta = std::fs::metadata(path).ok()?;
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().find(|l| !l.starts_with('#') && l.contains(": "))?;
    let (targets, sources) = line.split_once(": ")?;
    let abs = |s: String| {
        let p = PathBuf::from(s);
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    let sources: Vec<PathBuf> = split_escaped(sources).into_iter().map(abs).collect();
    let external = sources.iter().all(|s| {
        let s = s.to_string_lossy();
        s.contains("/registry/src/") || s.contains("/git/checkouts/") || s.contains("/rustlib/")
    });
    Some(DepInfo {
        stamp: (meta.modified().ok()?, meta.len()),
        targets: split_escaped(targets).into_iter().map(abs).collect(),
        sources,
        external,
    })
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

static EXTRA_MANIFEST: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A workspace that is generated next to the project (relative to its root) and whose manifests
/// and `crates/*` also say when cargo has to plan again
pub fn set_extra_manifest(relative: &str) {
    let _ = EXTRA_MANIFEST.set(relative.to_string());
}

/// Whether `c` is how the last cargo run built its crate. Libraries are named by their hashed
/// file; a linked binary or cdylib keeps only the crate name, so its newest command stands in.
fn live(c: &Cmd, cmds: &HashMap<String, Cmd>, current: &HashSet<String>) -> bool {
    if current.contains(&c.key) {
        return true;
    }
    let name = c.key.rsplit_once('-').map_or(c.key.as_str(), |(n, _)| n);
    c.linked
        && current.contains(name)
        && !cmds
            .values()
            .any(|o| o.linked && o.seq > c.seq && o.key.starts_with(&format!("{name}-")))
}

/// `stale` and what depends on it, among the commands of the last cargo run. The log also keeps
/// commands of crates the build no longer has (or has under another hash, after its dependencies
/// changed); replaying those builds against today's sources and fails.
fn dependents(
    cmds: &HashMap<String, Cmd>,
    current: &HashSet<String>,
    mut dirty: HashSet<String>,
) -> HashSet<String> {
    loop {
        let before = dirty.len();
        for c in cmds.values().filter(|c| live(c, cmds, current)) {
            if c.externs.iter().any(|e| dirty.contains(e)) {
                dirty.insert(c.key.clone());
            }
        }
        if dirty.len() == before {
            return dirty;
        }
    }
}

/// Changes when anything cargo needs to re-plan changes: manifests, lockfiles, config
fn manifest_stamp(root: &Path) -> u64 {
    let mut files: Vec<PathBuf> = ["Cargo.toml", "Cargo.lock", "build.rs", "rust-toolchain.toml"]
        .iter()
        .map(|f| root.join(f))
        .collect();
    files.push(root.join(".cargo/config.toml"));
    if let Some(extra) = EXTRA_MANIFEST.get() {
        files.push(root.join(extra));
        if let Some(dir) = root.join(extra).parent() {
            files.push(dir.join("Cargo.lock"));
            if let Ok(rd) = std::fs::read_dir(dir.join("crates")) {
                for e in rd.flatten() {
                    files.push(e.path().join("Cargo.toml"));
                }
            }
        }
    }
    files.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for f in files {
        match std::fs::read(&f) {
            Ok(bytes) => (f, bytes).hash(&mut h),
            Err(_) => f.hash(&mut h),
        }
    }
    h.finish()
}

/// A rustc command cargo ran, to run again with other arguments
#[derive(Clone)]
pub struct Recorded {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub out_dir: PathBuf,
}

impl From<&Cmd> for Recorded {
    fn from(c: &Cmd) -> Recorded {
        Recorded {
            argv: c.argv.clone(),
            env: c.env.clone(),
            cwd: c.cwd.clone(),
            out_dir: c.out_dir.clone(),
        }
    }
}

/// Runs a recorded rustc command; `Ok(false)` when it failed (its diagnostics went to `on`, or
/// its plain stderr and exit status as [`Parsed::Other`] when it failed without them)
pub fn run_recorded(
    argv: &[String],
    env: &[(String, String)],
    cwd: &Path,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
) -> std::io::Result<bool> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .env_clear()
        .envs(
            env.iter()
                .filter(|(k, _)| !matches!(k.as_str(), "CARGO_MAKEFLAGS" | "MAKEFLAGS" | "MFLAGS"))
                .map(|(k, v)| (k, v)),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    own_group(&mut cmd);
    let child = cmd.spawn()?;
    let pid = child.id();
    kill.set(pid);
    let out = child.wait_with_output();
    kill.release(pid);
    let out = out?;
    let failed = !out.status.success();
    let mut had_diag = false;
    for line in String::from_utf8_lossy(&out.stderr).lines() {
        if line.contains("\"$message_type\":\"diagnostic\"") {
            if let Some(p) =
                parse_json_line(&format!(r#"{{"reason":"compiler-message","message":{line}}}"#))
            {
                if matches!(&p, Parsed::Diagnostic(d) if d.level == crate::event::Level::Error) {
                    had_diag = true;
                }
                on(&p);
            }
        } else if failed && !line.trim().is_empty() {
            // a crash or an IO error has no JSON; without these the failure reads as empty
            on(&Parsed::Other(line.to_string()));
        }
    }
    if failed && !had_diag {
        on(&Parsed::Other(format!("rustc ({}) {}", argv[0], out.status)));
    }
    Ok(!failed)
}

pub struct Lane {
    root: PathBuf,
    log: PathBuf,
    pos: u64,
    stamp: u64,
    cmds: HashMap<String, Cmd>,
    finals: Vec<Artifact>,
    deps: HashMap<PathBuf, DepInfo>,
    current: HashSet<String>,
    complete: bool,
    seq: u64,
    /// The project and its libraries: where the crates whose commands are noted live
    roots: Vec<PathBuf>,
}

impl Lane {
    /// `None` when replay is switched off or something else already wraps rustc
    pub fn new(root: &Path, crates: &[PathBuf], log: PathBuf) -> Option<Lane> {
        if std::env::var_os("YAWN_NO_REPLAY").is_some()
            || std::env::var_os(WORKSPACE_WRAPPER_ENV).is_some()
        {
            return None;
        }
        let mut roots = vec![root.to_path_buf()];
        roots.extend(crates.iter().cloned());
        // the commands of an earlier session stay valid while the manifests are the same;
        // when manifests changed, keep the log so fresh crates that cargo skips stay recorded
        // once the next cargo build completes
        let kept = std::fs::read_to_string(log.with_extension("stamp"))
            .ok()
            .and_then(|t| t.trim().parse::<u64>().ok())
            .filter(|stamp| {
                *stamp == manifest_stamp(root) && std::fs::metadata(&log).is_ok_and(|m| m.len() > 0)
            });
        Some(Lane {
            root: root.to_path_buf(),
            log,
            pos: 0,
            stamp: kept.unwrap_or(0),
            cmds: HashMap::new(),
            finals: Vec::new(),
            deps: HashMap::new(),
            current: HashSet::new(),
            complete: false,
            seq: 0,
            roots,
        })
    }

    /// The environment that makes cargo report its rustc commands
    pub fn env(&self) -> Vec<(String, String)> {
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned());
        let mut env = vec![(LOG_ENV.to_string(), self.log.to_string_lossy().into_owned())];
        if let Ok(roots) = std::env::join_paths(&self.roots) {
            env.push((ROOTS_ENV.to_string(), roots.to_string_lossy().into_owned()));
        }
        if let Some(inner) = std::env::var_os(WRAPPER_ENV) {
            env.push((INNER_ENV.to_string(), inner.to_string_lossy().into_owned()));
        }
        if let Ok(exe) = exe {
            env.push((WRAPPER_ENV.to_string(), exe));
        }
        env
    }

    /// The rustc command of a crate of the workspace, as cargo last ran it
    pub fn recorded(&mut self, crate_name: &str) -> Option<Recorded> {
        if self.manifests_changed() {
            return None;
        }
        self.learn();
        let prefix = format!("{crate_name}-");
        let mut found: Vec<&Cmd> =
            self.cmds.values().filter(|c| c.key.starts_with(&prefix)).collect();
        found.sort_by_key(|c| (!self.current.contains(&c.key), std::cmp::Reverse(c.seq)));
        if std::env::var_os("YAWN_PROFILE_REC").is_some()
            && (crate_name.ends_with("layer1") || crate_name.ends_with("layer0_2"))
        {
            eprintln!(
                "REC {crate_name}: {} candidates, current {} of {}, picked current={:?}",
                found.len(),
                self.current.len(),
                self.cmds.len(),
                found.first().map(|c| self.current.contains(&c.key))
            );
        }
        found.first().copied().map(Recorded::from)
    }

    /// The manifests are not the ones the recorded commands were made for: their `--extern`s and
    /// sources may be out of date, and only a cargo run (see `try_run`) brings them up to date
    pub fn manifests_changed(&self) -> bool {
        self.stamp != manifest_stamp(&self.root)
    }

    /// The command that links the server binary
    pub fn recorded_bin(&mut self, crate_name: &str) -> Option<Recorded> {
        if self.manifests_changed() {
            return None;
        }
        self.learn();
        let prefix = format!("{crate_name}-");
        self.cmds
            .values()
            .filter(|c| {
                c.linked
                    && (c.key == crate_name || c.key.starts_with(&prefix))
                    && c.argv.iter().any(|a| a == "bin")
            })
            .max_by_key(|c| (self.current.contains(&c.key), c.seq))
            .map(Recorded::from)
    }

    /// The command that links the client module
    pub fn recorded_root(&mut self) -> Option<Recorded> {
        if self.manifests_changed() {
            return None;
        }
        self.learn();
        self.cmds
            .values()
            .filter(|c| c.linked && c.argv.iter().any(|a| a == "cdylib"))
            .max_by_key(|c| (self.current.contains(&c.key), c.seq))
            .map(Recorded::from)
    }

    /// A cargo run starts: its artifact messages name every unit of the build graph
    pub fn begin(&mut self) {
        self.current.clear();
        self.complete = false;
    }

    pub fn complete(&mut self) {
        self.complete = true;
        self.compact();
        // cargo may have written the lockfile while it ran: the commands are those of the manifests as they are now
        self.stamp = manifest_stamp(&self.root);
        if self.stamp != 0 {
            let _ = std::fs::write(self.log.with_extension("stamp"), self.stamp.to_string());
        }
    }

    /// The commands in the log are those of the manifests as they are now: the next start may use
    /// them, and the crates cargo finds fresh are left as they are
    pub fn keep(&mut self) {
        self.compact();
        self.stamp = manifest_stamp(&self.root);
        let _ = std::fs::write(self.log.with_extension("stamp"), self.stamp.to_string());
    }

    fn compact(&mut self) {
        self.learn();
        if self.complete && !self.current.is_empty() {
            let live_keys: HashSet<String> = self
                .cmds
                .values()
                .filter(|c| live(c, &self.cmds, &self.current) || c.key.ends_with("-huss"))
                .map(|c| c.key.clone())
                .collect();
            self.cmds.retain(|k, _| live_keys.contains(k));
        }
        if self.cmds.is_empty() {
            return;
        }
        let mut entries: Vec<&Cmd> = self.cmds.values().collect();
        entries.sort_by_key(|c| c.seq);
        let tmp = self.log.with_extension("log.tmp");
        let Ok(mut f) = std::fs::File::create(&tmp) else { return };
        let mut written = 0u64;
        for c in entries {
            let line = serde_json::json!({ "cwd": c.cwd, "argv": c.argv, "env": c.env }).to_string();
            if writeln!(f, "{line}").is_err() {
                let _ = std::fs::remove_file(&tmp);
                return;
            }
            written += line.len() as u64 + 1;
        }
        drop(f);
        if std::fs::rename(&tmp, &self.log).is_ok() {
            self.pos = written;
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub fn kept(&self) -> bool {
        self.stamp != 0
    }

    pub fn note(&mut self, a: &Artifact) {
        if let Some(stem) = a.files.first().and_then(|f| f.file_stem()).and_then(|s| s.to_str()) {
            self.current.insert(stem.strip_prefix("lib").unwrap_or(stem).to_string());
        }
        if a.executable.is_some()
            || a.files.iter().any(|f| f.extension().is_some_and(|e| e == "wasm"))
        {
            self.finals.retain(|f| f.name != a.name);
            self.finals.push(a.clone());
        }
    }

    fn learn(&mut self) {
        let Ok(mut f) = std::fs::File::open(&self.log) else { return };
        if f.seek(SeekFrom::Start(self.pos)).is_err() {
            return;
        }
        let mut text = String::new();
        if f.read_to_string(&mut text).is_err() {
            return;
        }
        self.pos += text.len() as u64;
        for line in text.lines() {
            if let Some(mut c) = Cmd::parse(line) {
                self.seq += 1;
                c.seq = self.seq;
                self.cmds.insert(c.key.clone(), c);
            }
        }
    }

    /// Units whose sources are newer than their output, or `None` when that can't be told
    fn stale(&mut self) -> Option<HashSet<String>> {
        let mut dirs = HashSet::new();
        for c in self.cmds.values() {
            let mut p = c.out_dir.as_path();
            while let Some(parent) = p.parent() {
                if matches!(p.file_name().and_then(|n| n.to_str()), Some("build" | "deps")) {
                    dirs.insert(parent.to_path_buf());
                    break;
                }
                p = parent;
            }
        }
        let cwd = self.cmds.values().next()?.cwd.clone();
        let mut stale = HashSet::new();
        let mut seen = HashSet::new();
        for profile in dirs {
            let mut files = Vec::new();
            if let Ok(rd) = std::fs::read_dir(profile.join("deps")) {
                files.extend(rd.flatten().map(|e| e.path()));
            }
            if let Ok(pkgs) = std::fs::read_dir(profile.join("build")) {
                for pkg in pkgs.flatten() {
                    if let Ok(hashes) = std::fs::read_dir(pkg.path()) {
                        for h in hashes.flatten() {
                            if let Ok(rd) = std::fs::read_dir(h.path().join("out")) {
                                files.extend(rd.flatten().map(|e| e.path()));
                            }
                        }
                    }
                }
            }
            for d in files.into_iter().filter(|p| p.extension().is_some_and(|e| e == "d")) {
                let Some(key) = d.file_stem().and_then(|s| s.to_str()).map(str::to_string) else {
                    continue;
                };
                if key.starts_with("build_script") || !self.current.contains(&key) {
                    continue;
                }
                let meta = std::fs::metadata(&d).ok()?;
                let stamp = (meta.modified().ok()?, meta.len());
                if self.deps.get(&d).is_none_or(|i| i.stamp != stamp) {
                    self.deps.insert(d.clone(), read_dep_info(&d, &cwd)?);
                }
                seen.insert(d.clone());
                let info = &self.deps[&d];
                if info.external {
                    continue;
                }
                let out = info.targets.iter().filter_map(|t| mtime(t)).min();
                let missing = info.targets.iter().any(|t| !t.exists());
                let src: Option<Vec<SystemTime>> = info.sources.iter().map(|s| mtime(s)).collect();
                let is_stale = match (out, src) {
                    (Some(out), Some(src)) if !missing => src.iter().any(|s| *s > out),
                    _ => true,
                };
                if is_stale {
                    stale.insert(key);
                }
            }
        }
        self.deps.retain(|k, _| seen.contains(k));
        Some(stale)
    }

    /// Rebuilds what an edit touched by running rustc directly. `None` sends the build to cargo
    pub fn try_run(&mut self, kill: &KillGroup, on: &mut dyn FnMut(&Parsed)) -> Option<CargoRun> {
        let start = Instant::now();
        if self.manifests_changed() {
            return None;
        }
        self.learn();
        if !self.complete || self.finals.is_empty() || self.cmds.is_empty() {
            return None;
        }
        let stale = self.stale()?;
        if stale.is_empty() || stale.iter().any(|k| !self.cmds.contains_key(k)) {
            return None;
        }
        let dirty = dependents(&self.cmds, &self.current, stale);
        let mut order: Vec<String> = Vec::new();
        let mut waves: Vec<Vec<String>> = Vec::new();
        let mut left: Vec<&String> = dirty.iter().collect();
        while !left.is_empty() {
            let (ready, rest): (Vec<&String>, Vec<&String>) = left.into_iter().partition(|k| {
                self.cmds[*k].externs.iter().all(|e| !dirty.contains(e) || order.contains(e))
            });
            if ready.is_empty() {
                return None;
            }
            let wave: Vec<String> = ready.into_iter().cloned().collect();
            order.extend(wave.iter().cloned());
            waves.push(wave);
            left = rest;
        }
        let width = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let mut said = Vec::new();
        for wave in &waves {
            for chunk in wave.chunks(width) {
                let outs: Vec<Option<std::process::Output>> = std::thread::scope(|scope| {
                    let jobs: Vec<_> = chunk
                        .iter()
                        .map(|key| {
                            let c = &self.cmds[key];
                            scope.spawn(move || {
                                let mut cmd = Command::new(&c.argv[0]);
                                cmd.args(&c.argv[1..])
                                    .current_dir(&c.cwd)
                                    .env_clear()
                                    .envs(
                                        c.env
                                            .iter()
                                            .filter(|(k, _)| {
                                                !matches!(
                                                    k.as_str(),
                                                    "CARGO_MAKEFLAGS" | "MAKEFLAGS" | "MFLAGS"
                                                )
                                            })
                                            .map(|(k, v)| (k, v)),
                                    )
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::piped())
                                    .stderr(Stdio::piped());
                                own_group(&mut cmd);
                                let child = cmd.spawn().ok()?;
                                let pid = child.id();
                                kill.set(pid);
                                let out = child.wait_with_output();
                                kill.release(pid);
                                out.ok()
                            })
                        })
                        .collect();
                    jobs.into_iter().map(|j| j.join().ok().flatten()).collect()
                });
                if kill.cut() {
                    return Some(CargoRun {
                        ok: false,
                        duration: start.elapsed(),
                        ..Default::default()
                    });
                }
                for out in outs {
                    let out = out?;
                    for line in String::from_utf8_lossy(&out.stderr).lines() {
                        if line.contains("\"$message_type\":\"diagnostic\"")
                            && let Some(p) = parse_json_line(&format!(
                                r#"{{"reason":"compiler-message","message":{line}}}"#
                            ))
                        {
                            said.push(p);
                        }
                    }
                    if !out.status.success() {
                        return None;
                    }
                }
            }
        }
        // only now: after a failed replay cargo builds again and reports what's really wrong
        for p in &said {
            on(p);
        }
        for key in &order {
            let c = &self.cmds[key];
            if !c.linked {
                continue;
            }
            let hit = self.finals.iter().find_map(|a| {
                let dst = a.executable.clone().or_else(|| {
                    a.files.iter().find(|f| f.extension().is_some_and(|e| e == "wasm")).cloned()
                })?;
                let src = c.out_dir.join(dst.file_name()?);
                src.is_file().then_some((src, dst))
            });
            let (src, dst) = hit?;
            let _ = std::fs::remove_file(&dst);
            std::fs::hard_link(&src, &dst)
                .or_else(|_| std::fs::copy(&src, &dst).map(|_| ()))
                .ok()?;
        }
        let mut run = CargoRun { ok: true, duration: start.elapsed(), ..Default::default() };
        for a in &self.finals {
            let mut a = a.clone();
            a.fresh = false;
            on(&Parsed::Artifact(a.clone()));
            run.artifacts.push(a);
        }
        Some(run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(key: &str, externs: &[&str]) -> (String, Cmd) {
        let c = Cmd {
            argv: Vec::new(),
            env: Vec::new(),
            cwd: PathBuf::new(),
            out_dir: PathBuf::new(),
            key: key.into(),
            externs: externs.iter().map(|e| e.to_string()).collect(),
            linked: false,
            seq: 0,
        };
        (key.into(), c)
    }

    fn linked(key: &str, externs: &[&str], seq: u64) -> (String, Cmd) {
        let (key, mut c) = cmd(key, externs);
        c.linked = true;
        c.seq = seq;
        (key, c)
    }

    #[test]
    fn dependents_skip_commands_of_an_older_build() {
        let cmds: HashMap<String, Cmd> = [
            cmd("route-1", &[]),
            cmd("routes-new", &["route-1", "added-1"]),
            // the same crate before `added` existed: another hash, still in the log
            cmd("routes-old", &["route-1"]),
            cmd("app-1", &["routes-new"]),
            linked("server-1", &["app-1"], 2),
            // an older link of the same binary
            linked("server-0", &["route-1"], 1),
        ]
        .into_iter()
        .collect();
        let current: HashSet<String> = ["route-1", "routes-new", "added-1", "app-1", "server"]
            .map(String::from)
            .into();
        let mut dirty: Vec<String> = dependents(&cmds, &current, ["route-1".to_string()].into())
            .into_iter()
            .collect();
        dirty.sort();
        assert_eq!(dirty, ["app-1", "route-1", "routes-new", "server-1"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_without_json_still_says_something() {
        let argv = ["sh", "-c", "echo boom >&2; exit 3"].map(String::from);
        let env = vec![("PATH".to_string(), std::env::var("PATH").unwrap_or_default())];
        let mut lines = Vec::new();
        let ok = run_recorded(&argv, &env, Path::new("."), &KillGroup::default(), &mut |p| {
            if let Parsed::Other(l) = p {
                lines.push(l.clone())
            }
        })
        .unwrap();
        assert!(!ok);
        assert_eq!(lines[0], "boom");
        assert!(lines[1].contains("exit status: 3"), "{lines:?}");
    }

    #[test]
    fn manifest_change_keeps_fresh_crate_commands_and_prunes_stale_hashes() {
        let dir = std::env::temp_dir().join(format!(
            "huss-replay-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("Cargo.toml");
        let log = dir.join("replay.log");
        std::fs::write(&manifest, "[package]\nname = \"a\"\nversion = \"0.1.0\"\n").unwrap();

        let append = |name: &str, hash: &str| {
            let line = serde_json::json!({
                "cwd": dir,
                "argv": [
                    "rustc",
                    "--crate-name", name,
                    "--out-dir", dir.join("deps"),
                    "-C", format!("extra-filename=-{hash}"),
                ],
                "env": []
            })
            .to_string();
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
            writeln!(f, "{line}").unwrap();
        };
        let art = |name: &str, hash: &str, fresh: bool| Artifact {
            name: name.into(),
            kinds: vec!["lib".into()],
            files: vec![dir.join("deps").join(format!("lib{name}-{hash}.rlib"))],
            executable: None,
            fresh,
        };

        // Initial cargo build records both `fresh_crate` and `dirty_crate`.
        let mut lane = Lane::new(&dir, &[], log.clone()).unwrap();
        lane.begin();
        append("fresh_crate", "111");
        append("dirty_crate", "aaa");
        lane.note(&art("fresh_crate", "111", false));
        lane.note(&art("dirty_crate", "aaa", false));
        lane.complete();

        assert!(lane.recorded("fresh_crate").is_some());
        assert!(lane.recorded("dirty_crate").is_some());

        // Manifest changes: `try_run` falls back to cargo, which only recompiles `dirty_crate`.
        std::fs::write(&manifest, "[package]\nname = \"a\"\nversion = \"0.2.0\"\n").unwrap();
        assert!(lane.manifests_changed());
        assert!(lane.recorded("fresh_crate").is_none());
        assert!(lane.try_run(&KillGroup::default(), &mut |_| {}).is_none());

        lane.begin();
        append("dirty_crate", "bbb");
        lane.note(&art("fresh_crate", "111", true));
        lane.note(&art("dirty_crate", "bbb", false));
        lane.complete();

        // Both crates remain recorded, and the obsolete `dirty_crate-aaa` hash was pruned.
        assert!(!lane.manifests_changed());
        assert!(lane.recorded("fresh_crate").is_some());
        let dirty = lane.recorded("dirty_crate").unwrap();
        assert!(dirty.argv.iter().any(|a| a == "extra-filename=-bbb"), "{:?}", dirty.argv);
        assert!(!lane.cmds.contains_key("dirty_crate-aaa"));

        // A new Lane started after another manifest change also preserves fresh crates.
        std::fs::write(&manifest, "[package]\nname = \"a\"\nversion = \"0.3.0\"\n").unwrap();
        let mut lane2 = Lane::new(&dir, &[], log.clone()).unwrap();
        assert!(lane2.manifests_changed());
        lane2.begin();
        lane2.note(&art("fresh_crate", "111", true));
        lane2.note(&art("dirty_crate", "bbb", true));
        lane2.complete();
        assert!(lane2.recorded("fresh_crate").is_some());
        assert!(lane2.recorded("dirty_crate").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
