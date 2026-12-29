//! `huss`: hot swap for any cargo workspace (a bot, a worker, a server that is not a Yawn app).
//!
//! The workspace is built with `huss` as cargo's rustc wrapper. For the crates of the workspace the
//! wrapper compiles a copy of their sources in which the functions can be replaced while the
//! program runs (see `huss-runtime`). When a function body is edited the copy of that file is made
//! again, the crate is compiled once more as a library and linked into a shared object that the
//! running program loads; anything the swap cannot express (a new item, a changed signature, a
//! new file) builds and starts the program again.

use crate::cargo::{self, KillGroup, Parsed};
use crate::event::Level;
use crate::native::{Native, SideError};
use crate::replay::Lane;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DIR_ENV: &str = "YAWN_HOT_DIR";
const RUNTIME_ENV: &str = "YAWN_HOT_RT";
pub const RELEASE_ENV: &str = "HUSS_RELEASE";

pub fn is_release() -> bool {
    std::env::var_os(RELEASE_ENV).is_some()
}

fn is_release_args(args: &[String]) -> bool {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == "--release" || a == "-r" {
            return true;
        }
        if a == "--profile" {
            if let Some(p) = iter.next()
                && p != "dev"
            {
                return true;
            }
        } else if let Some(p) = a.strip_prefix("--profile=")
            && p != "dev"
        {
            return true;
        }
    }
    false
}
/// The runtime without the constant that carries its own text
fn runtime_source() -> &'static str {
    huss_runtime::SOURCE.split("// huss:source").next().unwrap_or(huss_runtime::SOURCE)
}

/// Why `huss` could not start or go on
#[derive(Debug)]
pub struct HotError(pub String);

impl HotError {
    pub fn new(message: impl Into<String>) -> Self {
        HotError(message.into())
    }
}

impl std::fmt::Display for HotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HotError {}

impl From<std::io::Error> for HotError {
    fn from(e: std::io::Error) -> Self {
        HotError(format!("i/o error: {e}"))
    }
}

fn terminal_width() -> usize {
    #[cfg(unix)]
    {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
            return size.ws_col as usize;
        }
    }
    80
}

fn terminal_rows() -> usize {
    #[cfg(unix)]
    {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_row > 0 {
            return size.ws_row as usize;
        }
    }
    0
}

#[cfg(unix)]
static PINNED_ROWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(unix)]
static STOP_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn on_stop_signal(_: libc::c_int) {
    let fd = STOP_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

#[cfg(unix)]
fn stop_on_signals(kill: Arc<KillGroup>) {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    STOP_FD.store(fds[1], std::sync::atomic::Ordering::Relaxed);
    let read_end = fds[0];
    std::thread::spawn(move || {
        let mut byte = 0u8;
        loop {
            let n = unsafe { libc::read(read_end, (&mut byte as *mut u8).cast(), 1) };
            if n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
        kill.kill();
        let rows = PINNED_ROWS.load(std::sync::atomic::Ordering::Relaxed);
        if rows > 0 {
            let text = format!("\x1b7\x1b[{rows};1H\x1b[K\x1b[r\x1b8\n");
            unsafe { libc::write(2, text.as_ptr().cast(), text.len()) };
        }
        unsafe { libc::_exit(130) };
    });
    unsafe {
        libc::signal(libc::SIGINT, on_stop_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_stop_signal as *const () as usize);
        libc::signal(libc::SIGHUP, on_stop_signal as *const () as usize);
    }
}

struct Pinned {
    rows: usize,
}

impl Pinned {
    fn new() -> Option<Pinned> {
        let rows = terminal_rows();
        if rows < 6 {
            return None;
        }
        eprint!("\n\x1b[1;{}r\x1b[{};1H", rows - 1, rows - 1);
        #[cfg(unix)]
        PINNED_ROWS.store(rows, std::sync::atomic::Ordering::Relaxed);
        Some(Pinned { rows })
    }

    fn draw(&self, line: &str) {
        eprint!("\x1b7\x1b[{};1H{line}\x1b[K\x1b8", self.rows);
    }
}

impl Drop for Pinned {
    fn drop(&mut self) {
        eprint!("\x1b7\x1b[{};1H\x1b[K\x1b[r\x1b8", self.rows);
        #[cfg(unix)]
        PINNED_ROWS.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

fn progress_line(done: u32, total: u32, running: &[String], width: usize) -> String {
    let bar = (width / 4).clamp(10, 60) - 2;
    let filled = if total == 0 { 0 } else { (done as usize * bar / total as usize).min(bar) };
    let fill = match filled {
        0 => " ".repeat(bar),
        f if f >= bar => "=".repeat(bar),
        f => format!("{}>{}", "=".repeat(f - 1), " ".repeat(bar - f)),
    };
    let head = format!("[{fill}] {done}/{total}: ");
    let room = width.saturating_sub(12 + 1 + head.chars().count() + 1);
    let mut names = String::new();
    for (i, n) in running.iter().enumerate() {
        let add = if i == 0 { n.clone() } else { format!(", {n}") };
        if names.chars().count() + add.chars().count() > room {
            if !names.is_empty() || room > 0 {
                let keep = room.saturating_sub(names.chars().count() + 1);
                names.extend(add.chars().take(keep));
                names.push('…');
            }
            break;
        }
        names.push_str(&add);
    }
    format!("\x1b[1m\x1b[96m    Building\x1b[0m {head}{names}")
}

fn styled() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn say(text: impl AsRef<str>) {
    let text = text.as_ref();
    if !styled() {
        eprintln!("huss: {text}");
    } else if let Some(rest) = text.strip_prefix("running ") {
        let name = Path::new(rest).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| rest.to_string());
        eprintln!("\x1b[3;38;2;32;201;190mhuss huss huss\x1b[0m running {name}");
    } else {
        eprintln!("\x1b[3;38;2;32;201;190mhuss\x1b[0m {text}");
    }
}

fn hash_of(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn write_if_changed(path: &Path, content: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).is_ok_and(|old| old == content) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, content)?;
    Ok(true)
}

fn exclusion_file(pkg: &str) -> Option<PathBuf> {
    Some(Path::new(&std::env::var_os(DIR_ENV)?).join("exclude").join(format!("{pkg}.txt")))
}

/// The functions of a crate that the mirror leaves as they are
fn exclusions(pkg: &str) -> Vec<String> {
    exclusion_file(pkg)
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|t| t.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn file_hash(path: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::fs::read(path).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// The huss that is running: another one may rewrite a function that this one cannot
fn tool_stamp() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Ok(meta) = std::env::current_exe().and_then(std::fs::metadata) {
        meta.len().hash(&mut h);
        meta.modified().ok().hash(&mut h);
    }
    h.finish()
}

/// Notes which sources the exclusions of a crate were found with
fn stamp_exclusions(file: &Path, src_dir: &Path, all: &[String]) {
    let mut text = format!("{}\n{}\n", tool_stamp(), src_dir.display());
    for unit in all.iter().filter_map(|n| n.split_once('|')).map(|(unit, _)| unit).collect::<BTreeSet<_>>() {
        text.push_str(&format!("{} {unit}\n", file_hash(&src_dir.join(unit))));
    }
    let _ = std::fs::write(file.with_extension("src"), text);
}

/// Forgets the exclusions in files that changed since, and keeps the others. Finding one again
/// costs another compile of its crate
fn prune_exclusions(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = e.path();
        if file.extension().is_none_or(|x| x != "txt") {
            continue;
        }
        let noted = std::fs::read_to_string(file.with_extension("src")).unwrap_or_default();
        let mut lines = noted.lines();
        let same_tool = lines.next().and_then(|l| l.parse::<u64>().ok()) == Some(tool_stamp());
        let src_dir = PathBuf::from(lines.next().unwrap_or_default());
        let valid: BTreeSet<&str> = lines
            .filter_map(|l| l.split_once(' '))
            .filter(|(hash, unit)| same_tool && hash.parse() == Ok(file_hash(&src_dir.join(unit))))
            .map(|(_, unit)| unit)
            .collect();
        let known = std::fs::read_to_string(&file).unwrap_or_default();
        let kept: Vec<&str> =
            known.lines().filter(|n| n.split_once('|').is_some_and(|(unit, _)| valid.contains(unit))).collect();
        if kept.is_empty() {
            let _ = std::fs::remove_file(file.with_extension("src"));
            let _ = std::fs::remove_file(&file);
        } else {
            let _ = std::fs::write(&file, kept.join("\n"));
        }
    }
}

/// The functions an error of the mirror is about: the mirror names what it makes
fn blamed(held: &[String], copy: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for l in held {
        let file = serde_json::from_str::<serde_json::Value>(l).ok().and_then(|v| {
            let spans = v["spans"].as_array()?;
            let span = spans.iter().find(|s| s["is_primary"] == true).or_else(|| spans.first())?;
            let name = span["file_name"].as_str()?;
            let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != "." && *p != "..").collect();
            (0..parts.len()).find_map(|k| {
                let rest = parts[k..].join("/");
                copy.join(&rest).is_file().then_some(rest)
            })
        });
        let narrowed = serde_json::from_str::<serde_json::Value>(l).ok().map(|v| {
            let mut text = v["message"].as_str().unwrap_or_default().to_string();
            for s in v["spans"].as_array().into_iter().flatten().filter(|s| s["is_primary"] == true) {
                text.push(' ');
                text.push_str(s["label"].as_str().unwrap_or_default());
                for t in s["text"].as_array().into_iter().flatten() {
                    let line = t["text"].as_str().unwrap_or_default();
                    let from = (t["highlight_start"].as_u64().unwrap_or(1) as usize).saturating_sub(1);
                    let to = t["highlight_end"].as_u64().unwrap_or(0) as usize;
                    let from = (0..=from.min(line.len())).rev().find(|i| line.is_char_boundary(*i)).unwrap_or(0);
                    let to = (to.min(line.len())..=line.len()).find(|i| line.is_char_boundary(*i)).unwrap_or(line.len());
                    text.push(' ');
                    text.push_str(line.get(from..to.max(from)).unwrap_or_default());
                }
            }
            text
        });
        let own = narrowed.filter(|t| t.contains("__yawn_body_") || t.contains("__yawn_boxed_"));
        let text = own.as_deref().unwrap_or(l.as_str());
        for marker in ["__yawn_body_", "__yawn_boxed_"] {
            let mut rest = text;
            while let Some(i) = rest.find(marker) {
                rest = &rest[i + marker.len()..];
                let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
                if end > 0 {
                    let name = &rest[..end];
                    // the error can be where the function is used (a future that is not `Send`):
                    // then the file it points at is not the one that holds it
                    let defines = file.as_ref().filter(|f| {
                        std::fs::read_to_string(copy.join(f))
                            .is_ok_and(|text| text.contains(&format!("fn {marker}{name}")))
                    });
                    out.push(match defines {
                        Some(f) => format!("{f}|{name}"),
                        None => name.to_string(),
                    });
                }
            }
        }
    }
    out.extend(not_send(held, copy));
    out.sort();
    out.dedup();
    out
}

/// The replaceable async functions that a "future cannot be sent" error names: a body behind a
/// boxed future is not `Send` for the callers that need it to be, and rustc names the function
/// itself, without anything the mirror made
fn not_send(held: &[String], copy: &Path) -> Vec<String> {
    let mut names = BTreeSet::new();
    for l in held.iter().filter(|l| l.contains("cannot be sent between threads")) {
        for rest in l.split("async fn body of ").skip(1) {
            let path = rest.split(['<', '(', '`', '}']).next().unwrap_or_default();
            if let Some(name) = path.rsplit("::").next().filter(|n| !n.is_empty()) {
                names.insert(name.to_string());
            }
        }
    }
    let mut files = Vec::new();
    let mut dirs = vec![copy.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(path);
            } else if path.extension().is_some_and(|x| x == "rs")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                files.push((path, text));
            }
        }
    }
    // the function itself need not be a replaceable one: what it awaits can be, and rustc does not
    // say which. So every replaceable async function of its module and those below is left out
    let scopes: Vec<PathBuf> = files
        .iter()
        .filter(|(_, text)| {
            names.iter().any(|n| text.contains(&format!("fn {n}(")) || text.contains(&format!("fn {n}<")))
        })
        .map(|(path, _)| match path.parent() {
            Some(dir) if path.file_name().is_some_and(|f| f == "mod.rs") => dir.to_path_buf(),
            _ => path.clone(),
        })
        .collect();
    let mut out = Vec::new();
    for (path, text) in &files {
        let Ok(file) = path.strip_prefix(copy) else { continue };
        if !scopes.iter().any(|scope| path.starts_with(scope)) {
            continue;
        }
        // an `impl Trait` return is boxed as well, and held over an `await` is no more `Send`
        for marker in ["async fn __yawn_body_", "fn __yawn_boxed_"] {
            for (at, _) in text.match_indices(marker) {
                let name: String =
                    text[at + marker.len()..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                out.push(format!("{}|{name}", file.display()));
            }
        }
    }
    out
}

/// The mirror of one source file: what the crate is compiled from instead of the file
fn mirrored(pkg: &str, src_dir: &Path, file: &Path) -> std::io::Result<String> {
    let text = std::fs::read_to_string(file)?;
    let unit = file
        .strip_prefix(src_dir)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    huss_transform::set_excluded(&exclusions(pkg));
    huss_transform::set_runtime("::huss_runtime");
    huss_transform::EVERYWHERE.store(true, std::sync::atomic::Ordering::Relaxed);
    huss_transform::GENERICS.store(true, std::sync::atomic::Ordering::Relaxed);
    huss_transform::set_tag(pkg);
    let dir = file.parent().unwrap_or(src_dir);
    Ok(huss_transform::transform(&text, dir, &unit)
        .or_else(|| huss_transform::statics_only(&text, &unit))
        .unwrap_or(text))
}

/// What makes a program load the libraries of a swap by itself: it runs before `main`
pub(crate) const START: &str = "\n#[used]\n#[cfg_attr(target_os = \"linux\", unsafe(link_section = \".init_array\"))]\n#[cfg_attr(target_os = \"macos\", unsafe(link_section = \"__DATA,__mod_init_func\"))]\nstatic __YAWN_HOT_START: extern \"C\" fn() = { extern \"C\" fn start() { ::huss_runtime::start(); } start };\n";

fn skipped(name: &str) -> bool {
    matches!(name, "target" | ".git" | ".yawn" | "node_modules")
}

/// Makes the copy of the directory of a crate root that the crate is compiled from, and returns the
/// path of the root file in it
fn mirror_tree(pkg: &str, root_file: &Path, copy: &Path) -> std::io::Result<PathBuf> {
    let src_dir = root_file.parent().unwrap_or(Path::new("."));
    fn walk(
        pkg: &str,
        src_dir: &Path,
        dir: &Path,
        copy: &Path,
        root_file: &Path,
    ) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type()?.is_dir() {
                if !skipped(&name) {
                    walk(pkg, src_dir, &path, copy, root_file)?;
                }
                continue;
            }
            let rel = path.strip_prefix(src_dir).unwrap_or(&path);
            let out = copy.join(rel);
            if path.extension().is_some_and(|x| x == "rs") {
                let mut text = mirrored(pkg, src_dir, &path)?;
                if path == root_file {
                    text = huss_transform::lift_unsafe_ban(text);
                    text.push_str(START);
                }
                write_if_changed(&out, text.as_bytes())?;
            } else {
                write_if_changed(&out, &std::fs::read(&path)?)?;
            }
        }
        Ok(())
    }
    walk(pkg, src_dir, src_dir, copy, root_file)?;
    Ok(copy.join(root_file.file_name().unwrap_or_default()))
}

/// Links what a package has beside its sources (images, shaders) to the same place beside their
/// copy: an `include_bytes!` that goes up from a source file has to find it there too
fn link_package_dirs(manifest_dir: &Path, sources: &Path, copy_of_package: &Path) {
    let Some(sources) = sources.components().next() else { return };
    let Ok(entries) = std::fs::read_dir(manifest_dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if skipped(&text) || text.starts_with('.') || text.ends_with(".rs") || name == sources.as_os_str() {
            continue;
        }
        let target = copy_of_package.join(&name);
        if target.symlink_metadata().is_ok() {
            continue;
        }
        let _ = std::fs::create_dir_all(copy_of_package);
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(entry.path(), target);
    }
}

fn mirror_copy(hot: &Path, pkg: &str, manifest_dir: &Path, root_file: &Path) -> (PathBuf, PathBuf) {
    let src_dir = root_file.parent().unwrap_or(Path::new("."));
    let rel = src_dir.strip_prefix(manifest_dir).unwrap_or(Path::new(""));
    let package = hot.join("mirror").join(pkg);
    link_package_dirs(manifest_dir, rel, &package);
    (package.join(rel), src_dir.to_path_buf())
}

/// When cargo runs `yawn` as rustc for a crate of the workspace: compiles a replaceable copy of its
/// sources. Returns what to fix in the dependency file afterwards
pub struct Rewritten {
    pub copy: PathBuf,
    pub src_dir: PathBuf,
    root_file: PathBuf,
    pub(crate) pkg: String,
    pub(crate) hot: PathBuf,
    pub(crate) release: bool,
}

impl Rewritten {
    /// Leaves the functions the compiler refused as they are, and makes the copy again. `false`
    /// when there was nothing new to leave out
    pub fn exclude(&self, held: &[String]) -> bool {
        if self.release {
            return false;
        }
        let known = exclusions(&self.pkg);
        let fresh: Vec<String> = blamed(held, &self.copy).into_iter().filter(|n| !known.contains(n)).collect();
        let Some(file) = exclusion_file(&self.pkg) else { return false };
        if fresh.is_empty() {
            return false;
        }
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut all = known;
        all.extend(fresh);
        if std::fs::write(&file, all.join("\n")).is_err() {
            return false;
        }
        stamp_exclusions(&file, &self.src_dir, &all);
        mirror_tree(&self.pkg, &self.root_file, &self.copy).is_ok()
    }
}

pub fn rewrite(argv: &mut Vec<String>) -> Option<Rewritten> {
    let hot = PathBuf::from(std::env::var_os(DIR_ENV)?);
    let release = is_release();
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    let pkg = std::env::var("CARGO_PKG_NAME").ok()?;
    if argv.iter().any(|a| a == "proc-macro" || a == "--test") {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let at = argv.iter().enumerate().skip(1).position(|(i, a)| {
        a.ends_with(".rs") && !a.starts_with('-') && !matches!(argv[i - 1].as_str(), "--extern" | "-L")
    })? + 1;
    let root_file = {
        let p = PathBuf::from(&argv[at]);
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    if release {
        let src_dir = root_file.parent().unwrap_or(Path::new(".")).to_path_buf();
        return Some(Rewritten { copy: src_dir.clone(), src_dir, root_file, pkg, hot, release: true });
    }
    let runtime = std::env::var_os(RUNTIME_ENV)?;
    let (copy, src_dir) = mirror_copy(&hot, &pkg, &manifest_dir, &root_file);
    let mirror_root = match mirror_tree(&pkg, &root_file, &copy) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("huss: cannot copy {}: {e}", src_dir.display());
            return None;
        }
    };
    argv[at] = mirror_root.to_string_lossy().into_owned();
    // a generic function is found by the symbol of its instance, which has to be the same in every
    // build of the crate and has to be visible to the crates that use it
    argv.extend(["-C".into(), "symbol-mangling-version=v0".into(), "-Z".into(), "share-generics=yes".into()]);
    argv.push("--extern".into());
    argv.push(format!("huss_runtime={}", runtime.to_string_lossy()));
    // the crates that use the runtime are read with it, so it has to be found by search too
    if let Some(dir) = Path::new(&runtime).parent() {
        argv.push("-L".into());
        argv.push(format!("dependency={}", dir.display()));
    }
    if argv.windows(2).any(|w| w[0] == "--crate-type" && w[1] == "bin") && cfg!(target_os = "linux")
    {
        // the libraries of a swap resolve the program's own functions and statics by name
        argv.push("-C".into());
        argv.push("link-arg=-Wl,--export-dynamic".into());
        argv.push("-C".into());
        argv.push("link-arg=-Wl,--no-gc-sections".into());
    }
    Some(Rewritten { copy, src_dir, root_file, pkg, hot, release: false })
}

/// The dependency file names the files of the copy; cargo has to see the sources
pub fn fix_depinfo(argv: &[String], copy: &Path, src_dir: &Path) {
    let value = |flag: &str| argv.iter().position(|a| a == flag).and_then(|i| argv.get(i + 1));
    let (Some(out), Some(name)) = (value("--out-dir"), value("--crate-name")) else { return };
    let Ok(rd) = std::fs::read_dir(out) else { return };
    // rustc names the files as it was told to: by an absolute path or by one from where it runs
    let mut pairs = vec![(copy.to_string_lossy().into_owned(), src_dir.to_string_lossy().into_owned())];
    if let Ok(cwd) = std::env::current_dir()
        && let (Ok(from), Ok(to)) = (copy.strip_prefix(&cwd), src_dir.strip_prefix(&cwd))
    {
        pairs.push((from.to_string_lossy().into_owned(), to.to_string_lossy().into_owned()));
    }
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if (n.starts_with(&format!("{name}-")) || n.starts_with(&format!("lib{name}-")) || n == format!("{name}.d") || n == format!("lib{name}.d"))
            && n.ends_with(".d")
            && let Ok(text) = std::fs::read_to_string(e.path())
        {
            let mut fixed = text.clone();
            for (from, to) in &pairs {
                if !from.is_empty() {
                    fixed = fixed.replace(from, to);
                }
            }
            if fixed != text {
                let _ = std::fs::write(e.path(), fixed);
            }
        }
    }
}

struct Member {
    name: String,
    dir: PathBuf,
    /// The workspace packages it depends on
    deps: Vec<String>,
}

fn members(ws: &Path) -> Result<(PathBuf, Vec<Member>), HotError> {
    let out = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(ws)
        .output()
        .map_err(|e| HotError::new(format!("cannot run cargo: {e}")))?;
    if !out.status.success() {
        return Err(HotError::new(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| HotError::new(format!("cargo metadata: {e}")))?;
    let root = PathBuf::from(v["workspace_root"].as_str().unwrap_or("."));
    let names: BTreeSet<String> = v["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect();
    let list = v["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let manifest = PathBuf::from(p["manifest_path"].as_str()?);
            let deps = p["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["name"].as_str())
                .filter(|n| names.contains(*n))
                .map(str::to_string)
                .collect();
            Some(Member { name: p["name"].as_str()?.to_string(), dir: manifest.parent()?.to_path_buf(), deps })
        })
        .collect();
    Ok((root, list))
}

fn build_runtime(hot: &Path) -> Result<(PathBuf, bool), HotError> {
    let dir = hot.join("rt");
    let src = dir.join("huss_runtime.rs");
    let rlib = dir.join("libhuss_runtime.rlib");
    let stamp = dir.join("stamp");
    let key = format!("{:016x}", hash_of(runtime_source()));
    if rlib.is_file() && std::fs::read_to_string(&stamp).is_ok_and(|s| s == key) {
        return Ok((rlib, false));
    }
    std::fs::create_dir_all(&dir).map_err(|e| HotError::new(e.to_string()))?;
    std::fs::write(&src, runtime_source()).map_err(|e| HotError::new(e.to_string()))?;
    let out = Command::new("rustc")
        .args(["--edition=2024", "--crate-type=rlib", "--crate-name=huss_runtime", "-Copt-level=0", "-Cdebuginfo=0", "--out-dir"])
        .arg(&dir)
        .arg(&src)
        .output()
        .map_err(|e| HotError::new(format!("cannot run rustc: {e}")))?;
    if !out.status.success() {
        return Err(HotError::new(format!(
            "cannot compile the runtime: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let _ = std::fs::write(&stamp, key);
    Ok((rlib, true))
}

struct Run {
    child: Child,
    reload_failed: Arc<std::sync::atomic::AtomicBool>,
}

/// Where `huss` was started, the directory the program runs in as it would under `cargo run`
static LAUNCH_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn spawn(exe: &Path, ws: &Path, run_dir: &Path, program_args: &[String]) -> Result<Run, HotError> {
    let _ = std::fs::create_dir_all(run_dir);
    let _ = std::fs::write(run_dir.join("native.json"), "[]");
    let mut cmd = Command::new(exe);
    cmd.args(program_args)
        .current_dir(LAUNCH_DIR.get().map(PathBuf::as_path).unwrap_or(ws))
        .env("YAWN_DEV", "1")
        .env("YAWN_DEV_DIR", run_dir)
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only a system call between fork and exec
        unsafe {
            cmd.pre_exec(|| {
                // the program does not outlive `huss`, however that ends
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
    }
    let mut child =
        cmd.spawn().map_err(|e| HotError::new(format!("cannot run {}: {e}", exe.display())))?;
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(err) = child.stderr.take() {
        let failed = failed.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                if line.starts_with("huss: could not load") {
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        });
    }
    Ok(Run { child, reload_failed: failed })
}

fn stop(run: &mut Run) {
    let _ = run.child.kill();
    let _ = run.child.wait();
}

struct Hot {
    ws: PathBuf,
    hot: PathBuf,
    run_dir: PathBuf,
    members: Vec<Member>,
    cargo_args: Vec<String>,
    program_args: Vec<String>,
    lane: Arc<Mutex<Lane>>,
    env: Vec<(String, String)>,
    kill: Arc<KillGroup>,
    native: Native,
    exe: PathBuf,
    state: BTreeMap<PathBuf, String>,
    /// Packages whose generic functions changed since the last swap
    generic_changed: BTreeSet<String>,
    /// The generic functions whose bodies changed, by name
    generic_names: BTreeSet<String>,
    /// Constants, macros and types an edit changed, by package
    changed_names: BTreeMap<String, BTreeSet<String>>,
    /// The groups of a split package that a change of layout was built into together
    layout_set: BTreeMap<String, BTreeSet<String>>,
    /// What the manifests and build scripts said when the program was built, without comments and blank lines
    manifests: BTreeMap<PathBuf, String>,
    /// Of those, the ones whose type others can name: what depends on them is built in too
    layout_wide: BTreeMap<String, BTreeSet<String>>,
    layout_names: BTreeMap<String, BTreeSet<String>>,
    /// The packages that are compiled as several crates, with those
    splits: BTreeMap<String, Vec<crate::split::Part>>,
    /// Metadata of workspace packages (and their split sub-crates) rebuilt in earlier swaps,
    /// so later swaps of dependent packages keep seeing the updated constants and macros
    pkg_rebuilt: BTreeMap<String, PathBuf>,
    /// Library packages whose public items/files changed during a swap without rebuilding their
    /// facade `.rmeta`. If a downstream package fails to resolve an item from one of these, huss
    /// triggers a full rebuild instead of treating it as a user compile error.
    stale_facades: BTreeSet<String>,
    /// Owner `.rs` files marked dirty by a watched non-`.rs` asset change (force fresh rustc)
    asset_owners: BTreeSet<PathBuf>,
    /// Non-`.rs` asset files changed in the current batch (used to re-run matching build.rs checks)
    changed_assets: BTreeSet<PathBuf>,
    /// True after a full rebuild fails so the next change retries the rebuild instead of trying a swap
    /// against half-built split crates or a stale running binary
    needs_rebuild: bool,
    /// Release / non-dev profile build: split crates in parallel without hot-swap instrumentation
    release: bool,
}

impl Hot {
    fn build(&mut self) -> Result<(), HotError> {
        let t = Instant::now();
        let mut args: Vec<&str> = vec!["build"];
        args.extend(self.cargo_args.iter().map(String::as_str));
        let mut exe = None;
        let mut errors = Vec::new();
        let mut last = Instant::now();
        let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
        if !tty {
            say("building");
        }
        let mut pinned: Option<Pinned> = None;
        let run = cargo::run_with(&args, &self.ws, &self.kill, &self.env, |p| match p {
            Parsed::Progress { done, total, running } => {
                if tty {
                    if last.elapsed() >= Duration::from_millis(80) {
                        last = Instant::now();
                        let line = progress_line(*done, *total, running, terminal_width());
                        if pinned.is_none() {
                            pinned = Pinned::new();
                        }
                        match &pinned {
                            Some(p) => p.draw(&line),
                            None => eprint!("\r{line}\x1b[K"),
                        }
                    }
                } else if last.elapsed() >= Duration::from_secs(4) {
                    last = Instant::now();
                    let names: Vec<&str> = running.iter().map(String::as_str).take(3).collect();
                    say(format!("building {done}/{total} {} ({:.0}s)", names.join(", "), t.elapsed().as_secs_f32()));
                }
            }
            Parsed::Artifact(a) => {
                if let Some(e) = &a.executable
                    && a.kinds.iter().any(|k| k == "bin")
                {
                    exe = Some(e.clone());
                }
            }
            Parsed::Diagnostic(d) if d.level == Level::Error => {
                errors.push(format_diag(d));
            }
            _ => {}
        })
        .map_err(|e| HotError::new(e.to_string()))?;
        if pinned.take().is_none() && tty {
            eprint!("\r\x1b[K");
        }
        self.print_errors(&errors);
        if !run.ok {
            for l in run.other.iter().rev().take(80).rev() {
                say(l);
            }
            return Err(HotError::new("the build failed"));
        }
        let exe = exe.ok_or_else(|| HotError::new("the build made no executable (pass `-p <package>` or `--bin <name>`)"))?;
        self.exe = exe;
        if !self.release {
            self.native.set_app_exe(&self.exe);
            self.native.reset(&self.run_dir);
            let _ = std::fs::remove_dir_all(self.hot.join("native-tmp"));
            self.splits = crate::split::load_plans(&self.hot);
            self.snapshot();
        }
        say(format!("built in {:.1}s", t.elapsed().as_secs_f32()));
        Ok(())
    }

    /// The mirrors as the build made them, to tell which edits a swap can carry
    fn snapshot(&mut self) {
        self.manifests.clear();
        for m in &self.members {
            for name in ["Cargo.toml", "build.rs"] {
                let path = m.dir.join(name);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    self.manifests.insert(path.clone(), meaningful(&path, &text));
                }
            }
        }
        self.state.clear();
        self.layout_set.clear();
        self.layout_wide.clear();
        self.layout_names.clear();
        self.pkg_rebuilt.clear();
        self.stale_facades.clear();
        for m in &self.members {
            let mut files = Vec::new();
            collect(&m.dir.join("src"), &mut files);
            for f in files {
                if let Ok(text) = mirrored(&m.name, &m.dir.join("src"), &f) {
                    self.state.insert(f, text);
                }
            }
        }
    }

    fn member_of(&self, file: &Path) -> Option<&Member> {
        self.members.iter().find(|m| file.starts_with(m.dir.join("src")))
    }

    /// `Some(packages)` when every edit only changes function bodies
    fn swappable(&mut self, files: &BTreeSet<PathBuf>) -> Option<BTreeSet<String>> {
        let mut packages = BTreeSet::new();
        let mut generic_changed = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut changed_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut stale_facades: Vec<String> = Vec::new();
        for f in files {
            let m = self.member_of(f)?;
            let has_dependents = !self.dependents(&BTreeSet::from([m.name.clone()])).is_empty();
            let new = mirrored(&m.name, &m.dir.join("src"), f).ok()?;
            let Some(old) = self.state.get(f) else {
                // a file the program was not built with: all of it is new to the program
                if self.splits.contains_key(&m.name) {
                    if has_dependents {
                        stale_facades.push(m.name.clone());
                    }
                    packages.insert(m.name.clone());
                    continue;
                }
                return None;
            };
            let marks = |t: &str| -> Vec<String> {
                t.lines()
                    .filter(|l| {
                        l.starts_with(huss_transform::SKELETON) || l.starts_with(huss_transform::SIGS)
                    })
                    .map(str::to_string)
                    .collect()
            };
            let (a, b) = (marks(old), marks(&new));
            if a != b && has_dependents && has_added_or_removed_item(old, &new) {
                stale_facades.push(m.name.clone());
            }
            let moved = if a.is_empty() || a == b { Some(Vec::new()) } else { only_adds(old, &new) };
            let moved = moved.map(|list| {
                list.into_iter()
                    .map(|n| match n.strip_prefix('@') {
                        Some(s) if huss_transform::enum_appended(old, &new, s) => format!("+{s}"),
                        _ => n,
                    })
                    .collect::<Vec<_>>()
            });
            if let Some(names) = &moved && !names.is_empty() {
                changed_names.entry(m.name.clone()).or_default().extend(names.iter().cloned());
            }
            if a.is_empty() || moved.is_none() {
                if std::env::var_os("YAWN_PROFILE").is_some() {
                    eprintln!("SIDE-PROF not swappable: {} (marks empty: {})", f.display(), a.is_empty());
                    for (x, y) in a.iter().zip(b.iter()).filter(|(x, y)| x != y).take(2) {
                        eprintln!("SIDE-PROF   old {}\nSIDE-PROF   new {}", &x[..x.len().min(300)], &y[..y.len().min(300)]);
                    }
                }
                return None;
            }
            if std::env::var_os("YAWN_PROFILE").is_some() {
                eprintln!("SIDE-PROF swappable: {} (marks equal: {})", f.display(), a == b);
            }
            let (ga, gb) = (huss_transform::gens(old), huss_transform::gens(&new));
            if ga != gb {
                let mut here: Vec<String> = Vec::new();
                for (k, v) in ga.iter().chain(gb.iter()) {
                    if ga.get(k) != gb.get(k) || ga.get(k) != Some(v) {
                        if let Some((_, name)) = k.split_once('.') {
                            here.push(name.to_string());
                        }
                    }
                }
                if !local_generics(&new, &here) {
                    generic_changed.push(m.name.clone());
                }
                names.extend(here);
            }
            packages.insert(m.name.clone());
        }
        self.generic_changed.extend(generic_changed);
        self.generic_names.extend(names);
        self.stale_facades.extend(stale_facades);
        for (pkg, pkg_names) in changed_names {
            self.changed_names.entry(pkg).or_default().extend(pkg_names);
        }
        Some(packages)
    }

    /// The packages that depend on `of`, however far
    fn dependents(&self, of: &BTreeSet<String>) -> BTreeSet<String> {
        let mut found: BTreeSet<String> = BTreeSet::new();
        loop {
            let before = found.len();
            for m in &self.members {
                if m.deps.iter().any(|d| of.contains(d) || found.contains(d)) {
                    found.insert(m.name.clone());
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    /// The packages that `p` depends on, however far
    fn dependencies(&self, p: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut todo = vec![p.to_string()];
        while let Some(n) = todo.pop() {
            if let Some(m) = self.members.iter().find(|m| m.name == n) {
                for d in &m.deps {
                    if found.insert(d.clone()) {
                        todo.push(d.clone());
                    }
                }
            }
        }
        found
    }

    /// If `pkg` failed to resolve a symbol from a workspace dependency whose exports changed in an
    /// earlier swap (without rebuilding its facade `.rmeta`), returns that dependency's name so
    /// huss can trigger a full rebuild instead of treating it as a broken user edit.
    fn stale_dep_error(&self, pkg: &str, errors: &[String]) -> Option<String> {
        if self.stale_facades.is_empty() {
            return None;
        }
        let deps = self.dependencies(pkg);
        let stale: Vec<(&String, String)> = deps
            .iter()
            .filter(|d| self.stale_facades.contains(*d))
            .map(|d| (d, d.replace('-', "_")))
            .collect();
        if stale.is_empty() {
            return None;
        }
        for err in errors {
            let is_resolve_err = err.contains("[E0425]")
                || err.contains("[E0432]")
                || err.contains("[E0433]")
                || err.contains("[E0412]")
                || err.contains("[E0599]")
                || err.contains("[E0603]")
                || err.contains("[E0609]");
            if !is_resolve_err {
                continue;
            }
            for (pkg_name, crate_name) in &stale {
                if mentions_word(err, crate_name) {
                    return Some((*pkg_name).clone());
                }
            }
        }
        None
    }
    fn real_path(&self, text: &str) -> String {
        let mut out = text.to_string();
        for m in &self.members {
            let from = format!("{}/", self.hot.join("mirror").join(&m.name).display());
            out = out.replace(&from, &format!("{}/", m.dir.display()));
            let split = format!("{}/", self.hot.join("split").join(&m.name).join("src").display());
            out = out.replace(&split, &format!("{}/src/", m.dir.display()));
        }
        out
    }

    fn print_errors(&self, errors: &[String]) {
        for line in errors {
            if let Some(rendered) = line.strip_prefix('\0') {
                eprint!("{}", self.real_path(rendered));
            } else {
                say(format!("error: {}", self.real_path(line)));
            }
        }
    }

    fn swap(&mut self, packages: &BTreeSet<String>, files: &BTreeSet<PathBuf>) -> Result<(), Swap> {
        // the instances of a generic function are compiled into the crates that use it: those are
        // built again against the new one, in the order of their dependencies
        let mut all: BTreeSet<String> = packages.clone();
        let mut changed = std::mem::take(&mut self.generic_changed);
        let mut changed_by_pkg = std::mem::take(&mut self.changed_names);
        let asset_owners = std::mem::take(&mut self.asset_owners);
        let changed_assets = std::mem::take(&mut self.changed_assets);
        if !changed_assets.is_empty() {
            let mut checked_pkgs: BTreeSet<String> = BTreeSet::new();
            for owner in &asset_owners {
                if let Some(m) = self.member_of(owner)
                    && checked_pkgs.insert(m.name.clone())
                {
                    check_build_script(&self.hot, m, &changed_assets)?;
                }
            }
        }
        for owner in &asset_owners {
            if let Some(m) = self.member_of(owner)
                && let Some(text) = self.state.get(owner)
            {
                let consts = const_names_in(text);
                if !consts.is_empty() {
                    changed_by_pkg.entry(m.name.clone()).or_default().extend(consts);
                }
            }
        }
        let mut dep_const_users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut const_producers: BTreeSet<String> = BTreeSet::new();

        for (p, pkg_names) in &changed_by_pkg {
            let const_macro: BTreeSet<String> = pkg_names
                .iter()
                .filter(|n| !n.starts_with('@') && !n.starts_with('+'))
                .cloned()
                .collect();
            if const_macro.is_empty() {
                continue;
            }
            let Some(m) = self.members.iter().find(|m| m.name == *p) else { continue };
            let src_dir = m.dir.join("src");
            let mut edited_texts: Vec<String> = Vec::new();
            let mut pkg_texts: Vec<(PathBuf, String)> = Vec::new();
            for (f, old_text) in &self.state {
                if !f.starts_with(&src_dir) {
                    continue;
                }
                if files.contains(f) {
                    edited_texts.push(old_text.clone());
                    if let Ok(new_text) = mirrored(p, &src_dir, f) {
                        edited_texts.push(new_text.clone());
                        pkg_texts.push((f.clone(), new_text));
                    } else {
                        pkg_texts.push((f.clone(), old_text.clone()));
                    }
                } else {
                    pkg_texts.push((f.clone(), old_text.clone()));
                }
            }
            for (f, text) in &pkg_texts {
                let hit: BTreeSet<String> = const_macro
                    .iter()
                    .filter(|n| mentions_word(text, n))
                    .cloned()
                    .collect();
                if hit.is_empty() {
                    continue;
                }
                if !self.splits.contains_key(p) {
                    check_outside(text, f, &hit)?;
                }
                let gens = huss_transform::gens(text);
                if !gens.is_empty() {
                    let gnames: Vec<String> = gens
                        .keys()
                        .filter_map(|k| k.split_once('.').map(|(_, n)| n.to_string()))
                        .collect();
                    if !local_generics(text, &gnames) {
                        changed.insert(p.clone());
                        self.generic_names.extend(gnames);
                    }
                }
            }
            let edited_refs: Vec<&str> = edited_texts.iter().map(String::as_str).collect();
            let all_refs: Vec<&str> = pkg_texts.iter().map(|(_, t)| t.as_str()).collect();
            let exported: BTreeSet<String> = const_macro
                .iter()
                .filter(|n| {
                    if let Some(bare) = n.strip_suffix('!') {
                        is_exported_macro(&all_refs, &edited_refs, bare)
                    } else {
                        edited_refs.iter().any(|t| is_public_const(t, n))
                    }
                })
                .cloned()
                .collect();
            if exported.is_empty() {
                continue;
            }
            let dependents = self.dependents(&BTreeSet::from([p.clone()]));
            for q in dependents {
                if q == *p {
                    continue;
                }
                let Some(qm) = self.members.iter().find(|m| m.name == q) else { continue };
                let q_src = qm.dir.join("src");
                for (f, text) in &self.state {
                    if !f.starts_with(&q_src) {
                        continue;
                    }
                    let hit: BTreeSet<String> = exported
                        .iter()
                        .filter(|n| mentions_word(text, n))
                        .cloned()
                        .collect();
                    if hit.is_empty() {
                        continue;
                    }
                    check_outside(text, f, &hit)?;
                    dep_const_users.entry(q.clone()).or_default().extend(hit);
                    const_producers.insert(p.clone());
                }
            }
        }

        if !changed.is_empty() {
            all.extend(self.dependents(&changed));
        }
        all.extend(dep_const_users.keys().cloned());
        if !const_producers.is_empty() {
            let below_producers = self.dependents(&const_producers);
            let snapshot: Vec<String> = all.iter().cloned().collect();
            for q in snapshot {
                for d in self.dependencies(&q) {
                    if below_producers.contains(&d) {
                        all.insert(d);
                    }
                }
            }
        }
        let need_facade: BTreeSet<String> = all
            .iter()
            .filter(|p| {
                self.splits.contains_key(*p)
                    && all.iter().any(|other| other != *p && self.dependencies(other).contains(*p))
            })
            .cloned()
            .collect();
        let mut order: Vec<String> = Vec::new();
        while order.len() < all.len() {
            let before = order.len();
            for p in &all {
                if !order.contains(p) && self.dependencies(p).iter().all(|d| !all.contains(d) || order.contains(d)) {
                    order.push(p.clone());
                }
            }
            if order.len() == before {
                return Err(Swap::Restart("a dependency cycle".into()));
            }
        }
        let names = std::mem::take(&mut self.generic_names);
        let mut rebuilt: BTreeMap<String, PathBuf> = self.pkg_rebuilt.clone();
        for p in &order {
            let edited = packages.contains(p);
            let mut pkg_changed = changed_by_pkg.remove(p).unwrap_or_default();
            let for_const = dep_const_users.contains_key(p);
            if let Some(dep_names) = dep_const_users.get(p) {
                pkg_changed.extend(dep_names.iter().cloned());
            }
            let has_rebuilt_dep = self.dependencies(p).iter().any(|d| rebuilt.contains_key(d));
            if self.splits.contains_key(p) {
                let t = Instant::now();
                let all_groups = changed.contains(p) || (!edited && !for_const);
                self.swap_split(p, files, all_groups, pkg_changed, need_facade.contains(p), has_rebuilt_dep, &asset_owners, &mut rebuilt)?;
                say(format!(
                    "{p} {} in {:.2}s",
                    if edited {
                        "swapped"
                    } else if for_const {
                        "rebuilt for a constant or macro that changed"
                    } else {
                        "rebuilt for a generic function that changed"
                    },
                    t.elapsed().as_secs_f32()
                ));
                continue;
            }
            let m = self.members.iter().find(|m| &m.name == p).ok_or(Swap::Restart("unknown package".into()))?;
            // the copy the crate is compiled from, made again from the edited files
            let t = Instant::now();
            let krate = p.replace('-', "_");
            let recorded = {
                let mut lane = self.lane.lock().unwrap_or_else(|e| e.into_inner());
                lane.recorded(&krate).or_else(|| lane.recorded_bin(&krate))
            };
            let mut rec = match recorded {
                Some(r) => r,
                // a package the program does not use
                None if !edited => continue,
                None => return Err(Swap::Restart("no recorded compile command".into())),
            };
            let deps = self.dependencies(p);
            for (dep, path) in &rebuilt {
                if let Some(dir) = path.parent() {
                    let l = format!("dependency={}", dir.display());
                    if !rec.argv.windows(2).any(|w| w[0] == "-L" && w[1] == l) {
                        rec.argv.push("-L".into());
                        rec.argv.push(l);
                    }
                }
                if !deps.contains(dep) {
                    continue;
                }
                let name = dep.replace('-', "_");
                let mut found = false;
                for i in 0..rec.argv.len().saturating_sub(1) {
                    if rec.argv[i] == "--extern"
                        && let Some((n, _)) = rec.argv[i + 1].split_once('=')
                        && n.trim_start_matches("noprelude:") == name
                    {
                        rec.argv[i + 1] = format!("{n}={}", path.display());
                        found = true;
                    }
                }
                if !found {
                    rec.argv.push("--extern".into());
                    rec.argv.push(format!("{name}={}", path.display()));
                }
            }
            let root = rec
                .argv
                .iter()
                .find(|a| a.ends_with(".rs") && a.contains("/mirror/"))
                .cloned()
                .ok_or(Swap::Restart("the recorded command is not a mirror one".into()))?;
            let copy = Path::new(&root)
                .parent()
                .map(Path::to_path_buf)
                .ok_or(Swap::Restart("no copy dir".into()))?;
            let src_dir = m.dir.join("src");
            let manifest_rel = copy.strip_prefix(self.hot.join("mirror").join(p)).unwrap_or(Path::new(""));
            let real_src = m.dir.join(manifest_rel);
            let mut fresh = Vec::new();
            for f in files.iter().filter(|f| f.starts_with(&src_dir)) {
                let Ok(rel) = f.strip_prefix(&real_src) else { continue };
                let plain = mirrored(p, &real_src, f).map_err(|e| Swap::Restart(e.to_string()))?;
                let mut text = plain.clone();
                if copy.join(rel) == Path::new(&root) {
                    text.push_str(START);
                }
                write_if_changed(&copy.join(rel), text.as_bytes())
                    .map_err(|e| Swap::Restart(e.to_string()))?;
                fresh.push((f.clone(), plain));
            }
            // every instance of a generic function the crate can make is built, not only those a
            // public function reaches: the program may call any of them
            rec.argv.push("-C".into());
            rec.argv.push("link-dead-code=yes".into());
            // a program stays one, so that the symbols of its instances are the ones the running
            // program has (the identity of a crate says whether it is an executable); only its objects are kept
            let program = rec.argv.windows(2).any(|w| w[0] == "--crate-type" && w[1] == "bin");
            let mut errors = Vec::new();
            if asset_owners.iter().any(|f| f.starts_with(&src_dir)) {
                let _ = std::fs::remove_dir_all(self.hot.join("native-incr").join(p));
            }
            let rlib = crate::native::rustc_emit(&self.hot, "native-tmp", p, &rec, &self.kill, &mut |parsed| {
                match parsed {
                    Parsed::Diagnostic(d) if d.level == Level::Error => {
                        errors.push(format_diag(d));
                    }
                    Parsed::Other(line) => errors.push(line.clone()),
                    _ => {}
                }
            }, if program { "--emit=obj" } else { "--emit=link,metadata" })
            .map_err(|e| {
                self.print_errors(&errors);
                match e {
                    SideError::Failed => {
                        if let Some(dep) = self.stale_dep_error(p, &errors) {
                            Swap::Restart(format!("{dep} has new or changed exports not yet in its compiled metadata"))
                        } else {
                            Swap::Broken
                        }
                    }
                    other => Swap::Restart(format!("{other:?}")),
                }
            })?;
            self.native
                .link_parts(p, &[(rlib.clone(), false)], &self.run_dir)
                .map_err(|e| Swap::Restart(format!("{e:?}")))?;
            if !program {
                let meta = rlib.with_extension("rmeta");
                rebuilt.insert(p.clone(), if meta.is_file() { meta } else { rlib });
            }
            self.state.extend(fresh);
            say(format!(
                "{p} {} in {:.2}s",
                if edited {
                    "swapped"
                } else if for_const {
                    "rebuilt for a constant or macro that changed"
                } else {
                    "rebuilt for a generic function that changed"
                },
                t.elapsed().as_secs_f32()
            ));
        }
        if !names.is_empty() {
            self.covered(&names)?;
        }
        // Persist rebuilt metadata for:
        // - internal split sub-crates (SVH-checked per-crate by `use_rebuilt` in `swap_split`), and
        // - workspace packages whose dependents were actually rebuilt against them (generic or
        //   exported const/macro changes). A plain body-only swap of a library like `shared` does
        //   NOT rebuild its dependents, so persisting its `.rmeta` would collide with the old copy
        //   referenced by sibling workspace crates.
        self.pkg_rebuilt.retain(|k, _| rebuilt.contains_key(k));
        for (k, v) in rebuilt {
            let is_member = self.members.iter().any(|m| m.name == k);
            if !is_member || changed.contains(&k) || const_producers.contains(&k) {
                self.pkg_rebuilt.insert(k, v);
            }
        }
        Ok(())
    }

    /// A package that is compiled as several crates: only those that hold an edited file are built
    /// again (all of them when a generic function changed, because its instances are in the others)
    fn swap_split(
        &mut self,
        p: &str,
        files: &BTreeSet<PathBuf>,
        all_groups: bool,
        mut changed_names: BTreeSet<String>,
        need_facade: bool,
        has_rebuilt_dep: bool,
        asset_owners: &BTreeSet<PathBuf>,
        rebuilt: &mut BTreeMap<String, PathBuf>,
    ) -> Result<(), Swap> {
        let restart = |m: &str| Swap::Restart(m.to_string());
        let m = self.members.iter().find(|m| m.name == p).ok_or(restart("unknown package"))?;
        let src_dir = m.dir.join("src");
        let copy = self.hot.join("mirror").join(p).join("src");
        let parts = self.splits.get(p).cloned().ok_or(restart("no split"))?;
        let root_name = parts
            .iter()
            .find(|c| c.facade)
            .and_then(|f| f.main_file.clone())
            .ok_or(restart("no root file"))?;
        crate::split::set_products(&self.hot, p);
        let mut edited_copies: BTreeSet<PathBuf> = BTreeSet::new();
        let mut fresh = Vec::new();
        let t_all = Instant::now();
        let mut asset_copies: BTreeSet<PathBuf> = BTreeSet::new();
        for f in files.iter().filter(|f| f.starts_with(&src_dir)) {
            let Ok(rel) = f.strip_prefix(&src_dir) else { continue };
            let plain = mirrored(p, &src_dir, f).map_err(|e| Swap::Restart(e.to_string()))?;
            write_if_changed(&copy.join(rel), plain.as_bytes()).map_err(|e| Swap::Restart(e.to_string()))?;
            edited_copies.insert(copy.join(rel));
            if asset_owners.contains(f) {
                asset_copies.insert(copy.join(rel));
            }
            fresh.push((f.clone(), plain));
        }
        let prof = std::env::var_os("YAWN_PROFILE").is_some();
        let t = Instant::now();
        let now = crate::split::regenerate(&self.hot, p, &copy.join(&root_name), &parts, &edited_copies)
            .map_err(|e| Swap::Restart(e))?;
        if prof {
            eprintln!("SIDE-PROF {p} regenerate {:?}", t.elapsed());
        }
        let mut layout_seeds: BTreeSet<String> =
            changed_names.iter().filter_map(|n| n.strip_prefix('@').map(str::to_string)).collect();
        let appended: Vec<String> = changed_names.iter().filter_map(|n| n.strip_prefix('+').map(str::to_string)).collect();
        changed_names.retain(|n| !n.starts_with('@') && !n.starts_with('+'));
        if !appended.is_empty() {
            let mut fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let mut exposed: BTreeSet<String> = BTreeSet::new();
            for c in now.iter() {
                for f in &c.files {
                    let Ok(text) = std::fs::read_to_string(f) else { continue };
                    let t = huss_transform::types(&text);
                    for (k, v) in t.fields {
                        fields.entry(k).or_default().extend(v);
                    }
                    exposed.extend(t.exposed);
                }
            }
            loop {
                let before = exposed.len();
                for (k, v) in &fields {
                    if exposed.contains(k) {
                        exposed.extend(v.iter().cloned());
                    }
                }
                if exposed.len() == before {
                    break;
                }
            }
            for e in appended {
                if exposed.contains(&e) {
                    layout_seeds.insert(e);
                } else {
                    changed_names.insert(e);
                }
            }
        }
        let below = |roots: &BTreeSet<String>| -> BTreeSet<String> {
            let mut found: BTreeSet<String> = BTreeSet::new();
            loop {
                let before = found.len();
                for c in now.iter() {
                    if c.deps.iter().any(|d| roots.contains(d) || found.contains(d)) {
                        found.insert(c.name.clone());
                    }
                }
                if found.len() == before {
                    return found;
                }
            }
        };
        let mut layout_hit = false;
        let mut layout_names: BTreeSet<String> = self.layout_names.get(p).cloned().unwrap_or_default();
        let mut layout: BTreeSet<String> = self.layout_set.get(p).cloned().unwrap_or_default();
        layout.retain(|n| now.iter().any(|c| &c.name == n));
        let mut wide: BTreeSet<String> = self.layout_wide.get(p).cloned().unwrap_or_default();
        wide.retain(|n| layout.contains(n));
        if !layout_seeds.is_empty() {
            if std::env::var_os("HUSS_LAYOUT").is_some_and(|v| v == "0") {
                return Err(restart("a type changed"));
            }
            if !self.dependents(&BTreeSet::from([p.to_string()])).is_empty() {
                return Err(restart("a type changed and other packages use the package"));
            }
            let mut fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let mut roots: BTreeSet<String> = BTreeSet::new();
            let mut public: BTreeSet<String> = BTreeSet::new();
            for c in now.iter() {
                for f in &c.files {
                    let Ok(text) = std::fs::read_to_string(f) else { continue };
                    let t = huss_transform::types(&text);
                    for (k, v) in t.fields {
                        fields.entry(k).or_default().extend(v);
                    }
                    roots.extend(t.roots);
                    public.extend(t.public);
                }
            }
            let mut touched = layout_seeds.clone();
            loop {
                let before = touched.len();
                for (name, inside) in &fields {
                    if inside.iter().any(|i| touched.contains(i)) {
                        touched.insert(name.clone());
                    }
                }
                if touched.len() == before {
                    break;
                }
            }
            let mut alive = roots.clone();
            loop {
                let before = alive.len();
                for n in alive.clone() {
                    if let Some(inside) = fields.get(&n) {
                        alive.extend(inside.iter().cloned());
                    }
                }
                if alive.len() == before {
                    break;
                }
            }
            if let Some(held) = touched.iter().find(|n| alive.contains(*n)) {
                return Err(restart(&format!("the type {held} is held by a static or by the state of the app")));
            }
            let facade_has = now.iter().filter(|c| c.facade).flat_map(|c| c.files.iter()).any(|f| {
                std::fs::read_to_string(f).is_ok_and(|t| touched.iter().any(|n| mentions_word(&t, n)))
            });
            if facade_has {
                return Err(restart("a type changed and the crate that names the others uses it"));
            }
            let mut naming: BTreeSet<String> = BTreeSet::new();
            for c in now.iter().filter(|c| !c.facade) {
                for f in &c.files {
                    if std::fs::read_to_string(f).is_ok_and(|t| touched.iter().any(|n| mentions_word(&t, n))) {
                        naming.insert(c.name.clone());
                    }
                }
            }
            layout_names.extend(touched.iter().cloned());
            let open = touched.iter().any(|n| public.contains(n));
            if open {
                wide.extend(naming.iter().cloned());
            }
            layout.extend(naming);
            if std::env::var_os("YAWN_PROFILE").is_some() {
                eprintln!("SIDE-PROF layout change of {touched:?}");
            }
        }
        if !layout.is_empty() {
            let wanted_now = |c: &crate::split::Part| {
                all_groups
                    || !layout_seeds.is_empty()
                    || c.files.iter().any(|f| edited_copies.contains(f))
                    || match parts.iter().find(|b| b.name == c.name) {
                        Some(b) => b.deps != c.deps,
                        None => true,
                    }
            };
            let reach: BTreeSet<String> = layout.union(&below(&wide)).cloned().collect();
            let touching = now
                .iter()
                .any(|c| !c.facade && wanted_now(c) && (reach.contains(&c.name) || c.deps.iter().any(|d| wide.contains(d))));
            if touching && (!layout_seeds.is_empty() || all_groups) {
                layout_hit = true;
                layout = reach;
                if layout.len() > 60 {
                    return Err(restart(&format!("a change of layout reaches {} crates", layout.len())));
                }
                for c in now.iter().filter(|c| layout.contains(&c.name)) {
                    for f in &c.files {
                        let Ok(text) = std::fs::read_to_string(f) else { continue };
                        let cold = huss_transform::cold_names(&text);
                        if let Some(n) = cold.iter().find(|n| layout_names.contains(*n)) {
                            return Err(restart(&format!("a change of layout reaches a function that is not swapped: {n} in {}", f.display())));
                        }
                    }
                }
            }
        }
        let mut users: BTreeSet<String> = BTreeSet::new();
        let mut definers: BTreeSet<String> = BTreeSet::new();
        if !changed_names.is_empty() {
            for c in now.iter().filter(|c| !c.facade) {
                for f in &c.files {
                    let Ok(text) = std::fs::read_to_string(f) else { continue };
                    if !changed_names.iter().any(|n| mentions_word(&text, n)) {
                        continue;
                    }
                    users.insert(c.name.clone());
                    check_outside(&text, f, &changed_names)?;
                    if changed_names.iter().any(|n| text.contains(&format!("const {n}")) || text.contains(&format!("macro_rules! {}", n.trim_end_matches('!')))) || edited_copies.contains(f) {
                        definers.insert(c.name.clone());
                    }
                }
            }
            if !definers.is_empty() {
                let deps_of = |n: &str| -> Vec<String> {
                    now.iter().find(|p| p.name == n).map(|p| p.deps.clone()).unwrap_or_default()
                };
                let mut over: BTreeSet<String> = definers.clone();
                loop {
                    let before = over.len();
                    for c in now.iter().filter(|c| !c.facade) {
                        if c.deps.iter().any(|d| over.contains(d)) {
                            over.insert(c.name.clone());
                        }
                    }
                    if over.len() == before {
                        break;
                    }
                }
                let mut between: BTreeSet<String> = BTreeSet::new();
                for u in users.iter().cloned().collect::<Vec<_>>() {
                    let mut todo = deps_of(&u);
                    let mut seen: BTreeSet<String> = BTreeSet::new();
                    while let Some(n) = todo.pop() {
                        if !seen.insert(n.clone()) {
                            continue;
                        }
                        if over.contains(&n) && !definers.contains(&n) {
                            between.insert(n.clone());
                        }
                        todo.extend(deps_of(&n));
                    }
                }
                users.extend(between);
            }
            let facade_text = now.iter().filter(|c| c.facade).flat_map(|c| c.files.iter()).any(|f| {
                std::fs::read_to_string(f).is_ok_and(|t| {
                    let body = without_use_lines(&t);
                    changed_names.iter().any(|n| mentions_word(&body, n))
                })
            });
            if facade_text {
                return Err(restart("a constant or macro changed and the crate that names the others uses it"));
            }
        }
        let moved = |c: &crate::split::Part| match parts.iter().find(|b| b.name == c.name) {
            Some(b) => b.deps != c.deps,
            None => true,
        };
        let structural = now.iter().any(|c| !c.facade && moved(c)) || parts.len() != now.len();
        let mut wanted_names: BTreeSet<String> = now
            .iter()
            .filter(|c| {
                !c.facade
                    && (all_groups
                        || moved(c)
                        || users.contains(&c.name)
                        || (!layout.is_empty() && layout.contains(&c.name) && layout_hit)
                        || c.files.iter().any(|f| edited_copies.contains(f)))
            })
            .map(|c| c.name.clone())
            .collect();
        if has_rebuilt_dep && !all_groups {
            // sub-crates of `p` that `wanted_names` depend on were compiled against the older
            // workspace dependency; rebuild those ancestors too so rustc sees one version of it
            let mut todo: Vec<String> = wanted_names.iter().cloned().collect();
            while let Some(n) = todo.pop() {
                if let Some(part) = now.iter().find(|q| q.name == n) {
                    for d in &part.deps {
                        if wanted_names.insert(d.clone()) {
                            todo.push(d.clone());
                        }
                    }
                }
            }
        }
        if need_facade {
            // rebuilding the facade crate against the new sub-crates requires every sub-crate that
            // transitively depends on them to be rebuilt too, so the facade sees a single SVH
            let above: BTreeSet<String> = below(&wanted_names)
                .into_iter()
                .filter(|n| now.iter().any(|c| !c.facade && c.name == *n))
                .collect();
            wanted_names.extend(above);
        }
        {
            // Any transitive sub-crate dependency that has no artifact on disk yet (e.g. a newly
            // cut sub-crate) must be built before the sub-crate that imports it
            let mut lane = self.lane.lock().unwrap_or_else(|e| e.into_inner());
            let mut todo: Vec<String> = wanted_names.iter().cloned().collect();
            while let Some(n) = todo.pop() {
                if let Some(part) = now.iter().find(|q| q.name == n) {
                    for d in &part.deps {
                        if !wanted_names.contains(d)
                            && !rebuilt.contains_key(d)
                            && crate::split::product(&mut lane, d).is_none()
                        {
                            wanted_names.insert(d.clone());
                            todo.push(d.clone());
                        }
                    }
                }
            }
        }
        {
            // Ensure every sub-crate between any upstream crate being rebuilt now (or already in
            // `rebuilt`, e.g. a newly added `pub fn` from an earlier save) and any downstream
            // crate in `wanted_names` is also rebuilt, so `use_rebuilt` does not fall back to an
            // older copy of the upstream crate and hide its new/changed API or constant.
            let mut over_wanted: BTreeSet<String> =
                definers.iter().chain(wanted_names.iter()).cloned().collect();
            loop {
                let before = over_wanted.len();
                for c in now.iter().filter(|c| !c.facade) {
                    if c.deps.iter().any(|d| over_wanted.contains(d)) {
                        over_wanted.insert(c.name.clone());
                    }
                }
                if over_wanted.len() == before {
                    break;
                }
            }
            let mut over_all: BTreeSet<String> =
                over_wanted.iter().chain(rebuilt.keys()).cloned().collect();
            loop {
                let before = over_all.len();
                for c in now.iter().filter(|c| !c.facade) {
                    if c.deps.iter().any(|d| over_all.contains(d)) {
                        over_all.insert(c.name.clone());
                    }
                }
                if over_all.len() == before {
                    break;
                }
            }
            let mut todo: Vec<String> = wanted_names.iter().cloned().collect();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            while let Some(u) = todo.pop() {
                if let Some(part) = now.iter().find(|q| q.name == u) {
                    for d in &part.deps {
                        if seen.insert(d.clone()) {
                            if over_wanted.contains(d)
                                || (over_all.contains(d) && !rebuilt.contains_key(d))
                            {
                                wanted_names.insert(d.clone());
                            }
                            todo.push(d.clone());
                        }
                    }
                }
            }
        }
        let wanted: Vec<&crate::split::Part> = now
            .iter()
            .filter(|c| !c.facade && wanted_names.contains(&c.name))
            .collect();
        if prof && wanted.len() > 3 {
            for c in &wanted {
                eprintln!(
                    "SIDE-PROF wanted {} all={} moved={} users={} layout={} edited={}",
                    c.name,
                    all_groups,
                    moved(c),
                    users.contains(&c.name),
                    !layout.is_empty() && layout.contains(&c.name) && layout_hit,
                    c.files.iter().any(|f| edited_copies.contains(f))
                );
            }
        }
        let mut order: Vec<&crate::split::Part> = Vec::new();
        while order.len() < wanted.len() {
            let before = order.len();
            for c in &wanted {
                if !order.iter().any(|o| o.name == c.name)
                    && c.deps.iter().all(|d| !wanted.iter().any(|w| &w.name == d) || order.iter().any(|o| &o.name == d))
                {
                    order.push(c);
                }
            }
            if order.len() == before {
                return Err(restart("a dependency cycle in the split"));
            }
        }
        let mut together: Vec<(PathBuf, bool)> = Vec::new();
        let ws_deps = self.dependencies(p);
        let (lane, hot, kill) = (&self.lane, &self.hot, &self.kill);
        let build = |c: &crate::split::Part, rebuilt: &BTreeMap<String, PathBuf>| -> Result<PathBuf, Fail> {
            let restart = |m: &str| Fail::Swap(Swap::Restart(m.to_string()));
            let mut rec = {
                let mut lane = lane.lock().unwrap_or_else(|e| e.into_inner());
                match lane.recorded(&c.name) {
                    Some(r) => r,
                    None => {
                        let split_dir = self.hot.join("split").join(p);
                        crate::split::template(&mut lane, &parts, &c.name, &split_dir)
                            .ok_or_else(|| Swap::Restart(format!("no recorded compile command for the crate {} of the split ({} parts)", c.name, parts.len())))?
                    }
                }
            };
            {
                let mut lane = lane.lock().unwrap_or_else(|e| e.into_inner());
                let mut closure: Vec<String> = c.deps.clone();
                let mut at = 0;
                while at < closure.len() {
                    if let Some(part) = now.iter().find(|q| q.name == closure[at]) {
                        for d in &part.deps {
                            if !closure.contains(d) {
                                closure.push(d.clone());
                            }
                        }
                    }
                    at += 1;
                }
                // Compute the largest SVH-consistent subset of `closure ∩ rebuilt`:
                // 1. If an un-rebuilt (old) crate `o` in `closure` depends on `dep`, we cannot use
                //    `NEW dep` alongside `OLD o`.
                // 2. If `NEW dep` was compiled against `NEW d` (`d ∈ rebuilt`), we cannot use
                //    `NEW dep` if `d` fell back to `OLD d`.
                let mut use_rebuilt: BTreeSet<String> = closure
                    .iter()
                    .filter(|d| rebuilt.contains_key(*d))
                    .cloned()
                    .collect();
                loop {
                    let before = use_rebuilt.len();
                    let snapshot = use_rebuilt.clone();
                    use_rebuilt.retain(|dep| {
                        // Rule 1: no old crate in `closure` may depend on `dep`
                        let needed_old = closure.iter().any(|o| {
                            !snapshot.contains(o)
                                && now
                                    .iter()
                                    .find(|part| part.name == *o)
                                    .is_some_and(|part| part.deps.contains(dep))
                        });
                        if needed_old {
                            return false;
                        }
                        // Rule 2: if `dep` depends on a rebuilt crate `d` that fell back to old,
                        // `dep` must fall back to old too
                        let dep_fell_back = now
                            .iter()
                            .find(|part| part.name == *dep)
                            .is_some_and(|part| {
                                part.deps
                                    .iter()
                                    .any(|d| rebuilt.contains_key(d) && !snapshot.contains(d))
                            });
                        !dep_fell_back
                    });
                    if use_rebuilt.len() == before {
                        break;
                    }
                }
                for dep in &closure {
                    if !use_rebuilt.contains(dep) && rebuilt.contains_key(dep) && definers.contains(dep) && c.name != *dep {
                        return Err(restart("a changed constant would reach a crate through an older copy"));
                    }
                    let path = if use_rebuilt.contains(dep) {
                        rebuilt.get(dep).cloned()
                    } else {
                        crate::split::product(&mut lane, dep)
                    };
                    if path.is_none() && std::env::var_os("YAWN_PROFILE").is_some() {
                        eprintln!("SIDE-PROF no product for {dep} (needed by {})", c.name);
                    }
                    let Some(path) = path else { continue };
                    if let Some(dir) = path.parent() {
                        let l = format!("dependency={}", dir.display());
                        if !rec.argv.windows(2).any(|w| w[0] == "-L" && w[1] == l) {
                            rec.argv.push("-L".into());
                            rec.argv.push(l);
                        }
                    }
                    let mut found = false;
                    for i in 0..rec.argv.len().saturating_sub(1) {
                        if rec.argv[i] == "--extern"
                            && let Some((n, _)) = rec.argv[i + 1].split_once('=')
                            && n.trim_start_matches("noprelude:") == dep
                        {
                            rec.argv[i + 1] = format!("{n}={}", path.display());
                            found = true;
                        }
                    }
                    if !found {
                        rec.argv.push("--extern".into());
                        rec.argv.push(format!("{dep}={}", path.display()));
                    }
                }
                for (dep, path) in rebuilt {
                    // also for the parts of another package: its new facade names them, and only the old ones are in its own directory
                    if let Some(dir) = path.parent() {
                        let l = format!("dependency={}", dir.display());
                        if !rec.argv.windows(2).any(|w| w[0] == "-L" && w[1] == l) {
                            rec.argv.push("-L".into());
                            rec.argv.push(l);
                        }
                    }
                    if !ws_deps.contains(dep) {
                        continue;
                    }
                    let name = dep.replace('-', "_");
                    let mut found = false;
                    for i in 0..rec.argv.len().saturating_sub(1) {
                        if rec.argv[i] == "--extern"
                            && let Some((n, _)) = rec.argv[i + 1].split_once('=')
                            && n.trim_start_matches("noprelude:") == name
                        {
                            rec.argv[i + 1] = format!("{n}={}", path.display());
                            found = true;
                        }
                    }
                    if !found {
                        rec.argv.push("--extern".into());
                        rec.argv.push(format!("{name}={}", path.display()));
                    }
                }
            }
            rec.argv.push("-C".into());
            rec.argv.push("link-dead-code=yes".into());
            let mut errors = Vec::new();
            if c.files.iter().any(|f| asset_copies.contains(f)) {
                let _ = std::fs::remove_dir_all(hot.join("native-incr").join(&c.name));
            }
            let rlib = crate::native::rustc_emit(hot, "native-tmp", &c.name, &rec, kill, &mut |parsed| {
                match parsed {
                    Parsed::Diagnostic(d) if d.level == Level::Error => {
                        errors.push(format_diag(d));
                    }
                    Parsed::Other(line) => errors.push(line.clone()),
                    _ => {}
                }
            }, "--emit=link,metadata")
            .map_err(|e| Fail::Side(e, errors.clone()))?;
            Ok(rlib)
        };
        let mut pending: Vec<&crate::split::Part> = order;
        while !pending.is_empty() {
            let wave: Vec<&crate::split::Part> = pending
                .iter()
                .filter(|c| c.deps.iter().all(|d| !pending.iter().any(|q| &q.name == d)))
                .take(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8))
                .copied()
                .collect();
            if wave.is_empty() {
                return Err(restart("a dependency cycle in the split"));
            }
            let results: Vec<Result<PathBuf, Fail>> = std::thread::scope(|s| {
                let snapshot = &*rebuilt;
                let handles: Vec<_> = wave.iter().map(|c| s.spawn(|| build(c, snapshot))).collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err(Fail::Swap(Swap::Restart("a build thread panicked".into())))))
                    .collect()
            });
            pending.retain(|c| !wave.iter().any(|w| w.name == c.name));
            for (c, result) in wave.into_iter().zip(results) {
                let rlib = result.map_err(|e| match e {
                    Fail::Swap(s) => s,
                    Fail::Side(e, errors) => {
                        self.print_errors(&errors);
                        match e {
                            SideError::Failed if structural && is_split_mismatch_error(&errors) => {
                                Swap::Restart("the crates of the package are cut differently now".into())
                            }
                            SideError::Failed => {
                                if let Some(dep) = self.stale_dep_error(p, &errors) {
                                    Swap::Restart(format!("{dep} has new or changed exports not yet in its compiled metadata"))
                                } else {
                                    Swap::Broken
                                }
                            }
                            other => Swap::Restart(format!("{other:?}")),
                        }
                    }
                })?;
            if layout_hit && layout.contains(&c.name) {
                together.push((rlib.clone(), false));
            } else {
                self.native
                    .link_parts(&c.name, &[(rlib.clone(), false)], &self.run_dir)
                    .map_err(|e| Swap::Restart(format!("{e:?}")))?;
            }
            // Any previously-rebuilt sub-crate that transitively depends on `c.name` now holds a
            // stale `.rmeta` pointing at the overwritten SVH of `c.name`; evict it so later crates
            // don't try to load an `.rmeta` whose upstream SVH no longer exists on disk.
            for stale in below(&BTreeSet::from([c.name.clone()])) {
                rebuilt.remove(&stale);
            }
            let meta = rlib.with_extension("rmeta");
            rebuilt.insert(c.name.clone(), if meta.is_file() { meta } else { rlib });
            }
        }
        if !together.is_empty() {
            self.native
                .link_parts(&format!("layout-{p}"), &together, &self.run_dir)
                .map_err(|e| Swap::Restart(format!("{e:?}")))?;
        }
        if need_facade {
            let krate = p.replace('-', "_");
            let recorded = {
                let mut lane = self.lane.lock().unwrap_or_else(|e| e.into_inner());
                lane.recorded(&krate).or_else(|| lane.recorded_bin(&krate))
            };
            let mut rec = recorded.ok_or_else(|| restart("no recorded compile command for the facade crate"))?;
            for (dep, path) in rebuilt.iter() {
                if let Some(dir) = path.parent() {
                    let l = format!("dependency={}", dir.display());
                    if !rec.argv.windows(2).any(|w| w[0] == "-L" && w[1] == l) {
                        rec.argv.push("-L".into());
                        rec.argv.push(l);
                    }
                }
                let name = dep.replace('-', "_");
                for i in 0..rec.argv.len().saturating_sub(1) {
                    if rec.argv[i] == "--extern"
                        && let Some((n, _)) = rec.argv[i + 1].split_once('=')
                        && n.trim_start_matches("noprelude:") == name
                    {
                        rec.argv[i + 1] = format!("{n}={}", path.display());
                    }
                }
            }
            let mut errors = Vec::new();
            let rlib = crate::native::rustc_emit(
                &self.hot,
                "native-tmp",
                &format!("facade-{p}"),
                &rec,
                &self.kill,
                &mut |parsed| match parsed {
                    Parsed::Diagnostic(d) if d.level == Level::Error => {
                        errors.push(format_diag(d));
                    }
                    Parsed::Other(line) => errors.push(line.clone()),
                    _ => {}
                },
                "--emit=link,metadata",
            )
            .map_err(|e| {
                self.print_errors(&errors);
                match e {
                    SideError::Failed => {
                        if let Some(dep) = self.stale_dep_error(p, &errors) {
                            Swap::Restart(format!("{dep} has new or changed exports not yet in its compiled metadata"))
                        } else {
                            Swap::Broken
                        }
                    }
                    other => Swap::Restart(format!("{other:?}")),
                }
            })?;
            let meta = rlib.with_extension("rmeta");
            rebuilt.insert(p.to_string(), if meta.is_file() { meta } else { rlib });
        }
        if layout.is_empty() {
            self.layout_set.remove(p);
            self.layout_wide.remove(p);
            self.layout_names.remove(p);
        } else {
            self.layout_set.insert(p.to_string(), layout);
            self.layout_wide.insert(p.to_string(), wide);
            self.layout_names.insert(p.to_string(), layout_names);
        }
        self.splits.insert(p.to_string(), now);
        self.state.extend(fresh);
        if prof {
            eprintln!("SIDE-PROF {p} swap_split {:?}", t_all.elapsed());
        }
        Ok(())
    }

    /// Every instance of a changed generic function the program has has to be in a library: one
    /// that is not would go on running the old body
    fn covered(&self, names: &BTreeSet<String>) -> Result<(), Swap> {
        let wanted: Vec<String> = names.iter().map(|n| format!("__yawn_body_{n}_")).collect();
        let hit = |n: &str| {
            wanted.iter().any(|w| {
                n.match_indices(w.as_str()).any(|(at, _)| {
                    let after = &n.as_bytes()[at + w.len()..];
                    after.len() >= 8 && after[..8].iter().all(u8::is_ascii_hexdigit)
                })
            })
        };
        let Some(have) = crate::elf::elf_names(&self.exe, "") else { return Ok(()) };
        let mut instances: BTreeSet<String> = have.into_iter().filter(|n| hit(n)).collect();
        let list = std::fs::read_to_string(self.run_dir.join("native.json")).unwrap_or_default();
        let libs: Vec<String> = serde_json::from_str(&list).unwrap_or_default();
        for lib in libs {
            if let Some(found) = crate::elf::elf_names(Path::new(&lib), "") {
                instances.retain(|n| !found.contains(n));
            }
        }
        match instances.into_iter().next() {
            None => Ok(()),
            Some(n) => Err(Swap::Restart(format!("no library holds the instance {n}"))),
        }
    }
}

/// Whether an edit only added or took away functions, inherent `impl` blocks and `use`s, or
/// changed what is in them, and added trait impls: what the running program never looked at, so a
/// library built from the edited file can carry it
fn only_adds(old: &str, new: &str) -> Option<Vec<String>> {
    crate::classify::why_not(old, new).ok()
}

/// Whether `new` adds or removes an item name relative to `old` (as opposed to only changing
/// function bodies or the value/definition of an existing item).
fn has_added_or_removed_item(old: &str, new: &str) -> bool {
    let names = |t: &str| -> BTreeSet<String> {
        huss_transform::items(t)
            .into_iter()
            .filter_map(|s| {
                let (_, rest) = s.split_once('@')?;
                (!rest.starts_with('x')).then(|| rest.to_string())
            })
            .collect()
    };
    names(old) != names(new)
}

/// Why an edit did not become a swap
enum Fail {
    Swap(Swap),
    Side(SideError, Vec<String>),
}

impl From<Swap> for Fail {
    fn from(s: Swap) -> Fail {
        Fail::Swap(s)
    }
}

enum Swap {
    /// It does not compile: the program keeps running the last code that did
    Broken,
    /// The program has to be built and started again
    Restart(String),
}

pub(crate) fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    collect(dir, out)
}

/// Makes cargo compile the crates again by forgetting that it did
fn forget_fingerprints(target: &Path, names: &[String]) {
    let Ok(profiles) = std::fs::read_dir(target) else { return };
    for profile in profiles.flatten() {
        // the layout that keeps what a crate needs below `build/<crate>/<hash>/`
        if let Ok(rd) = std::fs::read_dir(profile.path().join("build")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().replace('-', "_");
                if names.iter().any(|name| *name == n)
                    && let Ok(hashes) = std::fs::read_dir(e.path())
                {
                    for h in hashes.flatten() {
                        let _ = std::fs::remove_dir_all(h.path().join("fingerprint"));
                    }
                }
            }
        }
        let Ok(rd) = std::fs::read_dir(profile.path().join(".fingerprint")) else { continue };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().replace('-', "_");
            if names.iter().any(|name| n.starts_with(&format!("{name}_")) && n[name.len() + 1..].chars().all(|c| c.is_ascii_hexdigit())) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if !skipped(&e.file_name().to_string_lossy()) {
                collect(&p, out);
            }
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Builds the workspace and runs the program, swapping the functions an edit changed. With
/// `--release` or a non-dev `--profile`, builds with crate splitting (no hot-swap overhead) and
/// runs the binary directly. `args` is what `cargo build` gets; what follows `--` goes to the
/// program
pub fn run(args: &[String]) -> Result<ExitCode, HotError> {
    run_with(args, false)
}

/// Builds the workspace with crate splitting and exits without running the program
pub fn build_only(args: &[String]) -> Result<ExitCode, HotError> {
    run_with(args, true)
}

fn run_with(args: &[String], build_only: bool) -> Result<ExitCode, HotError> {
    let (cargo_args, program_args): (Vec<String>, Vec<String>) = match args.iter().position(|a| a == "--") {
        Some(i) => (args[..i].to_vec(), args[i + 1..].to_vec()),
        None => (args.to_vec(), Vec::new()),
    };
    let release = is_release_args(&cargo_args);
    let cwd = std::env::current_dir().map_err(|e| HotError::new(e.to_string()))?;
    let _ = LAUNCH_DIR.set(cwd.clone());
    let (ws, members) = members(&cwd)?;
    let mut cargo_args = cargo_args;
    let chosen = cargo_args.iter().any(|a| {
        matches!(a.as_str(), "-p" | "--package" | "--workspace" | "--all" | "--bin" | "--example" | "--bins" | "--lib" | "--manifest-path")
            || a.starts_with("--package=")
            || a.starts_with("--bin=")
            || a.starts_with("--manifest-path=")
            || a.starts_with("-p") && a.len() > 2
    });
    if !chosen
        && let Some(here) = members.iter().filter(|m| cwd.starts_with(&m.dir)).max_by_key(|m| m.dir.components().count())
    {
        cargo_args.splice(0..0, ["-p".to_string(), here.name.clone()]);
    }
    let hot = ws.join("target").join("huss");
    let run_dir = hot.join("run");
    std::fs::create_dir_all(&hot).map_err(|e| HotError::new(e.to_string()))?;
    let _ = std::fs::remove_file(hot.join("not-hot.log"));
    // SAFETY: nothing else runs yet
    unsafe { std::env::set_var(DIR_ENV, &hot) };
    let runtime = if release {
        None
    } else {
        let (rt, rebuilt) = build_runtime(&hot)?;
        Some((rt, rebuilt))
    };
    let lane = Lane::new(&ws, &[], hot.join(if release { "replay-release.log" } else { "replay.log" }))
        .ok_or_else(|| HotError::new("rustc is already wrapped (RUSTC_WORKSPACE_WRAPPER or YAWN_NO_REPLAY is set)"))?;
    // a log that was started over (or a rebuilt huss_runtime with a new SVH) has stale
    // fingerprints for workspace crates: rebuild them once against the current runtime
    if let Some((_, runtime_rebuilt)) = &runtime
        && (*runtime_rebuilt || std::fs::metadata(hot.join("replay.log")).map(|m| m.len() == 0).unwrap_or(true))
    {
        let mut names: BTreeSet<String> = members.iter().map(|m| m.name.replace('-', "_")).collect();
        if let Ok(rd) = std::fs::read_dir(hot.join("mirror")) {
            for e in rd.flatten() {
                names.insert(e.file_name().to_string_lossy().replace('-', "_"));
            }
        }
        let names: Vec<String> = names.into_iter().collect();
        forget_fingerprints(&hot.join("target"), &names);
    }
    // what a copy leaves out of a changed file is found again when its crate is compiled
    if !release && !lane.kept() {
        prune_exclusions(&hot.join("exclude"));
    }
    let mut env = lane.env();
    env.push((DIR_ENV.into(), hot.to_string_lossy().into_owned()));
    if release {
        env.push((RELEASE_ENV.into(), "1".into()));
    } else if let Some((rt, _)) = &runtime {
        env.push((RUNTIME_ENV.into(), rt.to_string_lossy().into_owned()));
    }
    env.push(("CARGO_TARGET_DIR".into(), hot.join("target").to_string_lossy().into_owned()));
    let mut h = Hot {
        ws: ws.clone(),
        hot: hot.clone(),
        run_dir: run_dir.clone(),
        members,
        cargo_args,
        program_args,
        lane: Arc::new(Mutex::new(lane)),
        env,
        kill: {
            let kill = Arc::new(KillGroup::default());
            #[cfg(unix)]
            stop_on_signals(kill.clone());
            kill
        },
        native: Native::new(),
        exe: PathBuf::new(),
        state: BTreeMap::new(),
        generic_changed: BTreeSet::new(),
        generic_names: BTreeSet::new(),
        changed_names: BTreeMap::new(),
        layout_set: BTreeMap::new(),
        manifests: BTreeMap::new(),
        layout_wide: BTreeMap::new(),
        layout_names: BTreeMap::new(),
        splits: BTreeMap::new(),
        pkg_rebuilt: BTreeMap::new(),
        stale_facades: BTreeSet::new(),
        asset_owners: BTreeSet::new(),
        changed_assets: BTreeSet::new(),
        needs_rebuild: false,
        release,
    };
    let _ = std::fs::remove_dir_all(h.hot.join("split-off"));
    h.build()?;
    if let Ok(mut lane) = h.lane.lock() {
        lane.keep();
    }
    if build_only || std::env::var_os("HUSS_BUILD_ONLY").is_some() {
        return Ok(ExitCode::SUCCESS);
    }
    if release {
        say(format!("running {}", h.exe.display()));
        let status = Command::new(&h.exe)
            .args(&h.program_args)
            .current_dir(&ws)
            .status()
            .map_err(|e| HotError::new(format!("cannot start {}: {e}", h.exe.display())))?;
        return Ok(ExitCode::from(status.code().unwrap_or(1) as u8));
    }
    let mut running = spawn(&h.exe, &ws, &run_dir, &h.program_args)?;
    say(format!("running {}", h.exe.display()));
    h.native.prewarm();
    for (p, parts) in &h.splits {
        if let Some(root) = parts.iter().find(|c| c.facade).and_then(|f| f.main_file.clone()) {
            crate::split::prime(&h.hot, p, &h.hot.join("mirror").join(p).join("src").join(root));
        }
    }

    let (tx, rx) = mpsc::channel::<PathBuf>();
    let mut watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
        if let Ok(e) = e
            && !e.kind.is_access()
        {
            for p in e.paths {
                let _ = tx.send(p);
            }
        }
    })
    .map_err(|e| HotError::new(e.to_string()))?;
    for m in &h.members {
        use notify::Watcher;
        let _ = watcher.watch(&m.dir, notify::RecursiveMode::Recursive);
    }
    let watch_rules = load_watch_rules(&ws);
    let embedded_assets = scan_embedded_assets(&h.state);
    {
        use notify::Watcher;
        let mut extra_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for r in &watch_rules {
            let dir = if r.path.is_dir() { r.path.clone() } else { r.path.parent().map(Path::to_path_buf).unwrap_or_else(|| r.path.clone()) };
            if dir.exists() && !h.members.iter().any(|m| dir.starts_with(&m.dir)) {
                extra_dirs.insert(dir);
            }
        }
        for asset in embedded_assets.keys() {
            if let Some(dir) = asset.parent()
                && dir.exists()
                && !h.members.iter().any(|m| dir.starts_with(&m.dir))
                && !extra_dirs.iter().any(|d| dir.starts_with(d))
            {
                extra_dirs.insert(dir.to_path_buf());
            }
        }
        for dir in extra_dirs {
            let _ = watcher.watch(&dir, notify::RecursiveMode::Recursive);
        }
    }
    loop {
        let first = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(p) => Some(p),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(_) => break,
        };
        if first.is_none() {
            if let Ok(Some(status)) = running.child.try_wait() {
                say(format!("the program exited ({status}); waiting for a change"));
                let p = rx.recv().map_err(|e| HotError::new(e.to_string()))?;
                let _ = p;
                while rx.recv_timeout(Duration::from_millis(150)).is_ok() {}
                restart(&mut h, &mut running)?;
                continue;
            }
            continue;
        }
        let mut batch = BTreeSet::from([first.unwrap()]);
        while let Ok(p) = rx.recv_timeout(Duration::from_millis(150)) {
            batch.insert(p);
        }
        let mut sources: BTreeSet<PathBuf> = batch
            .iter()
            .filter(|p| {
                !p.components().any(|c| matches!(c.as_os_str().to_str(), Some("target" | ".git" | ".yawn")))
                    && p.is_file()
                    && p.extension().is_some_and(|x| x == "rs")
                    && h.member_of(p).is_some()
            })
            .cloned()
            .collect();
        let mut asset_restart = false;
        h.asset_owners.clear();
        h.changed_assets.clear();
        for p in &batch {
            if p.components().any(|c| matches!(c.as_os_str().to_str(), Some("target" | ".git" | ".yawn")))
                || !p.is_file()
                || p.extension().is_some_and(|x| x == "rs")
            {
                continue;
            }
            let norm = clean_path(p);
            for rule in &watch_rules {
                let under = norm == rule.path || norm.starts_with(&rule.path);
                let ext_ok = rule.ext.is_empty()
                    || norm
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| rule.ext.iter().any(|x| x == e));
                if under && ext_ok {
                    if rule.restart {
                        asset_restart = true;
                    } else if rule.owner.is_file() && h.member_of(&rule.owner).is_some() {
                        sources.insert(rule.owner.clone());
                        h.asset_owners.insert(rule.owner.clone());
                        h.changed_assets.insert(norm.clone());
                    }
                }
            }
            if let Some(owners) = embedded_assets.get(&norm) {
                for owner in owners {
                    if owner.is_file() && h.member_of(owner).is_some() {
                        sources.insert(owner.clone());
                        h.asset_owners.insert(owner.clone());
                        h.changed_assets.insert(norm.clone());
                    }
                }
            }
        }
        if asset_restart {
            say("a watched asset changed");
            restart(&mut h, &mut running)?;
            continue;
        }
        let manifests = batch.iter().any(|p| {
            p.file_name().is_some_and(|n| n == "Cargo.toml" || n == "build.rs" || n == "Cargo.lock")
                && !p.components().any(|c| c.as_os_str() == "target")
        });
        if sources.is_empty() && !manifests {
            continue;
        }
        if sources.is_empty() {
            let unchanged = batch.iter().all(|p| {
                if !p.file_name().is_some_and(|n| n == "Cargo.toml" || n == "build.rs") {
                    return !p.file_name().is_some_and(|n| n == "Cargo.lock");
                }
                match (h.manifests.get(p), std::fs::read_to_string(p)) {
                    (Some(old), Ok(text)) => *old == meaningful(p, &text),
                    _ => false,
                }
            });
            if unchanged {
                say("only comments or blank lines of a manifest changed");
                continue;
            }
        }
        if h.needs_rebuild {
            restart(&mut h, &mut running)?;
            continue;
        }
        if !manifests
            && let Some(packages) = h.swappable(&sources)
        {
            match h.swap(&packages, &sources) {
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(400));
                    if !running.reload_failed.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }
                    say("the program could not load the swap");
                }
                Err(Swap::Broken) => {
                    say("the program keeps running the last code that compiled");
                    continue;
                }
                Err(Swap::Restart(why)) => say(format!("swap failed: {why}")),
            }
        } else {
            say("a change a swap cannot carry");
        }
        restart(&mut h, &mut running)?;
    }
    stop(&mut running);
    Ok(ExitCode::SUCCESS)
}

fn exe_stamp(exe: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(exe).ok()?;
    Some((m.len(), m.modified().ok()?))
}

fn restart(h: &mut Hot, running: &mut Run) -> Result<(), HotError> {
    let alive = matches!(running.child.try_wait(), Ok(None));
    let before = exe_stamp(&h.exe);
    if !alive {
        stop(running);
    }
    say("rebuilding");
    h.needs_rebuild = true;
    match h.build() {
        Ok(()) => h.needs_rebuild = false,
        Err(e) => {
            say(format!("{e}; waiting for a change"));
            return Ok(());
        }
    }
    if alive && before.is_some() && exe_stamp(&h.exe) == before {
        say("the build left the program as it is; it keeps running");
        return Ok(());
    }
    stop(running);
    *running = spawn(&h.exe, &h.ws, &h.run_dir, &h.program_args)?;
    say(format!("running {}", h.exe.display()));
    Ok(())
}

/// Said once for a crate whose replaceable copy did not compile: the first error, as rustc told it
pub fn not_hot(held: &[String]) {
    let first = held.iter().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        (v["level"] == "error").then(|| v["message"].as_str().unwrap_or_default().to_string())
    });
    let pkg = std::env::var("CARGO_PKG_NAME").unwrap_or_default();
    if let Some(dir) = std::env::var_os(DIR_ENV)
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(Path::new(&dir).join("not-hot.log"))
    {
        let _ = writeln!(f, "== {pkg}");
        for l in held {
            let rendered = serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|v| v["rendered"].as_str().map(str::to_string));
            let _ = writeln!(f, "{}", rendered.unwrap_or_else(|| l.clone()));
        }
    }
    eprintln!(
        "huss: {pkg} is built as it is, without swaps: {}",
        first.unwrap_or_else(|| "the copy did not compile".into())
    );
}

/// Whether every generic function of these names is a private free function of a file that has no
/// modules below it: its instances can only be in the crate the file is in, which is built again
fn local_generics(text: &str, names: &[String]) -> bool {
    if names.is_empty() {
        return false;
    }
    let has_children = text.lines().any(|l| {
        let t = l.trim_start();
        let t = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
        t.starts_with("mod ") && t.trim_end().ends_with(';')
    });
    if has_children {
        return false;
    }
    names.iter().all(|n| {
        let plain = |l: &str| {
            ["fn ", "async fn "].iter().any(|p| {
                l.strip_prefix(p).is_some_and(|rest| {
                    rest.strip_prefix(n.as_str()).is_some_and(|r| r.starts_with(['(', '<']))
                })
            })
        };
        text.lines().any(plain)
            && !text.lines().any(|l| {
                let t = l.trim_start();
                (t.starts_with("pub ") || t.starts_with("pub(")) && (t.contains(&format!("fn {n}(")) || t.contains(&format!("fn {n}<")))
            })
    })
}

/// Whether `word` stands in `text` as a name of its own
fn mentions_word(text: &str, word: &str) -> bool {
    let (word, bang) = match word.strip_suffix('!') {
        Some(w) => (w, true),
        None => (word, false),
    };
    let bytes = text.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let at = from + i;
        let end = at + word.len();
        let before = at == 0 || !ident(bytes[at - 1]);
        let after = end >= bytes.len() || !ident(bytes[end]);
        if before && after && (!bang || bytes.get(end) == Some(&b'!')) {
            return true;
        }
        from = end;
    }
    false
}

/// Whether `text` defines `pub const <name>` (not `pub(crate)` / `pub(super)` / `pub(in ..)`)
fn is_public_const(text: &str, name: &str) -> bool {
    let bytes = text.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(i) = text[from..].find("pub") {
        let at = from + i;
        let before = at == 0 || !ident(bytes[at - 1]);
        let after_pub = at + 3;
        if before && bytes.get(after_pub).is_some_and(|b| b.is_ascii_whitespace()) {
            let mut j = after_pub;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if text[j..].starts_with("const") && bytes.get(j + 5).is_some_and(|b| b.is_ascii_whitespace()) {
                let mut k = j + 5;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if text[k..].starts_with(name) {
                    let end = k + name.len();
                    if end >= bytes.len() || !ident(bytes[end]) {
                        return true;
                    }
                }
            }
        }
        from = after_pub;
    }
    false
}

/// Whether a `macro_rules!` of `bare` can be reached from outside its package (`#[macro_export]`
/// or a `pub use` mentioning it)
fn is_exported_macro(pkg_texts: &[&str], edited_texts: &[&str], bare: &str) -> bool {
    if edited_texts.iter().any(|t| t.contains("macro_export")) {
        return true;
    }
    pkg_texts.iter().any(|t| {
        t.lines().any(|l| {
            let trimmed = l.trim_start();
            trimmed.starts_with("pub use ") && mentions_word(trimmed, bare)
        })
    })
}

/// Rejects a constant or macro change if code outside swapped function bodies names it
fn check_outside(text: &str, file: &Path, names: &BTreeSet<String>) -> Result<(), Swap> {
    let marks = huss_transform::outside(text);
    for n in names {
        let at = marks.get(n.trim_end_matches('!')).copied().unwrap_or(0);
        let own = usize::from(
            text.contains(&format!("const {n}"))
                || text.contains(&format!("static {n}"))
                || text.contains(&format!("enum {n}"))
                || text.contains(&format!("macro_rules! {}", n.trim_end_matches('!'))),
        );
        if at > own {
            return Err(Swap::Restart(format!(
                "a constant or macro changed and code that is not swapped names it: {n} in {} ({at} outside, {own} own)",
                file.display()
            )));
        }
    }
    Ok(())
}

/// `text` without its `use` / `pub use` declarations (which only re-export names without evaluating them)
fn without_use_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for line in text.lines() {
        let t = line.trim_start();
        if !inside && (t.starts_with("use ") || t.starts_with("pub use ") || t.starts_with("pub(crate) use ")) {
            inside = true;
        }
        if inside {
            if line.trim_end().ends_with(';') {
                inside = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Rule from `<workspace>/huss.toml` (`[[watch]]`) mapping non-`.rs` assets to an owner `.rs` file
#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchRule {
    path: PathBuf,
    ext: Vec<String>,
    owner: PathBuf,
    restart: bool,
}

fn clean_path(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn parse_toml_string(val: &str) -> Option<String> {
    let s = val.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(inner.to_string());
    }
    if let Some(inner) = s.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.to_string());
    }
    None
}

fn parse_toml_string_array(val: &str) -> Vec<String> {
    let s = val.trim();
    let Some(inner) = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return parse_toml_string(s).into_iter().collect();
    };
    inner
        .split(',')
        .filter_map(|item| parse_toml_string(item).map(|x| x.trim_start_matches('.').to_string()))
        .filter(|x| !x.is_empty())
        .collect()
}

fn parse_watch_rules(ws: &Path, text: &str) -> Vec<WatchRule> {
    let mut rules = Vec::new();
    let mut in_watch = false;
    let mut path: Option<String> = None;
    let mut ext: Vec<String> = Vec::new();
    let mut owner: Option<String> = None;
    let mut restart = false;

    let flush = |rules: &mut Vec<WatchRule>,
                 path: &mut Option<String>,
                 ext: &mut Vec<String>,
                 owner: &mut Option<String>,
                 restart: &mut bool| {
        if let Some(p) = path.take() {
            let o = owner.take();
            if *restart || o.is_some() {
                rules.push(WatchRule {
                    path: clean_path(&ws.join(p)),
                    ext: std::mem::take(ext),
                    owner: o.map(|x| clean_path(&ws.join(x))).unwrap_or_default(),
                    restart: *restart,
                });
            }
        }
        ext.clear();
        *owner = None;
        *restart = false;
    };

    for raw in text.lines() {
        let line = match raw.find('#') {
            Some(i) if !raw[..i].contains('"') => raw[..i].trim(),
            _ => raw.trim(),
        };
        if line.is_empty() {
            continue;
        }
        if line == "[[watch]]" {
            if in_watch {
                flush(&mut rules, &mut path, &mut ext, &mut owner, &mut restart);
            }
            in_watch = true;
            continue;
        }
        if line.starts_with('[') {
            if in_watch {
                flush(&mut rules, &mut path, &mut ext, &mut owner, &mut restart);
                in_watch = false;
            }
            continue;
        }
        if !in_watch {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        let v = v.trim();
        match k {
            "path" => path = parse_toml_string(v),
            "owner" => owner = parse_toml_string(v),
            "ext" => ext = parse_toml_string_array(v),
            "restart" => restart = v == "true",
            _ => {}
        }
    }
    if in_watch {
        flush(&mut rules, &mut path, &mut ext, &mut owner, &mut restart);
    }
    rules
}

fn load_watch_rules(ws: &Path) -> Vec<WatchRule> {
    let Ok(text) = std::fs::read_to_string(ws.join("huss.toml")) else {
        return Vec::new();
    };
    parse_watch_rules(ws, &text)
}

/// Scans workspace `.rs` sources for `include_str!("...")` and `include_bytes!("...")` so changes
/// to embedded files automatically mark their owner `.rs` file dirty without manual configuration
fn scan_embedded_assets(state: &BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, BTreeSet<PathBuf>> {
    let mut map: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for (rs_file, text) in state {
        let Some(base) = rs_file.parent() else { continue };
        for needle in ["include_str!", "include_bytes!"] {
            let mut from = 0;
            while let Some(i) = text[from..].find(needle) {
                let after = from + i + needle.len();
                let rest = text[after..].trim_start();
                if let Some(after_paren) = rest.strip_prefix('(') {
                    let inside = after_paren.trim_start();
                    if let Some(after_quote) = inside.strip_prefix('"')
                        && let Some(end_quote) = after_quote.find('"')
                    {
                        let rel = &after_quote[..end_quote];
                        if !rel.is_empty() && !rel.contains('\n') {
                            let resolved = clean_path(&base.join(rel));
                            map.entry(resolved).or_default().insert(rs_file.clone());
                        }
                    }
                }
                from = after;
            }
        }
    }
    map
}

/// Top-level `const` names in `text` whose initializer embeds a file via `include_str!` or
/// `include_bytes!` (so changing that asset rebuilds crates that inline the `const`, without
/// falsely triggering on unrelated constants like `pub const ALL: [...]`)
fn const_names_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_has_include = false;
    for line in text.lines() {
        let t = line.trim_start();
        if cur_name.is_none() {
            let rest = t
                .strip_prefix("pub const ")
                .or_else(|| t.strip_prefix("pub(crate) const "))
                .or_else(|| t.strip_prefix("pub(super) const "))
                .or_else(|| t.strip_prefix("const "));
            if let Some(rest) = rest {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() && name != "_" {
                    cur_name = Some(name);
                    cur_has_include = false;
                }
            }
        }
        if cur_name.is_some() {
            if t.contains("include_str!") || t.contains("include_bytes!") {
                cur_has_include = true;
            }
            if t.trim_end().ends_with(';') {
                if let Some(name) = cur_name.take()
                    && cur_has_include
                {
                    out.push(name);
                }
                cur_has_include = false;
            }
        }
    }
    out
}

/// If `member` has a compiled `build.rs` whose `cargo:rerun-if-changed=` covers any file in
/// `changed_assets`, re-runs it before swapping so validation errors (e.g. duplicate FTL IDs)
/// block the swap instead of slipping through silently.
fn check_build_script(
    hot: &Path,
    member: &Member,
    changed_assets: &BTreeSet<PathBuf>,
) -> Result<(), Swap> {
    let build_root = hot.join("target").join("debug").join("build");
    let mut bin: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut out_run: Option<(std::time::SystemTime, PathBuf, PathBuf)> = None;

    // New Cargo build-dir layout: build/<pkg>/<hash>/out/build_script_build and run/stdout
    for dir_name in [member.name.clone(), member.name.replace('-', "_")] {
        let pkg_dir = build_root.join(&dir_name);
        if let Ok(rd) = std::fs::read_dir(&pkg_dir) {
            for e in rd.flatten() {
                let p = e.path();
                let b = p.join("out").join("build_script_build");
                if b.is_file()
                    && let Ok(m) = std::fs::metadata(&b).and_then(|m| m.modified())
                    && bin.as_ref().is_none_or(|(t, _)| m > *t)
                {
                    bin = Some((m, b));
                }
                let s = p.join("run").join("stdout");
                if s.is_file()
                    && let Ok(m) = std::fs::metadata(&s).and_then(|m| m.modified())
                    && out_run.as_ref().is_none_or(|(t, _, _)| m > *t)
                {
                    out_run = Some((m, s, p.join("out")));
                }
            }
        }
    }
    // Classic Cargo layout: build/<pkg>-<hash>/build-script-build and output
    if let Ok(rd) = std::fs::read_dir(&build_root) {
        let prefix = format!("{}-", member.name);
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) {
                continue;
            }
            let p = e.path();
            let b = p.join("build-script-build");
            if b.is_file()
                && let Ok(m) = std::fs::metadata(&b).and_then(|m| m.modified())
                && bin.as_ref().is_none_or(|(t, _)| m > *t)
            {
                bin = Some((m, b));
            }
            let s = p.join("output");
            if s.is_file()
                && let Ok(m) = std::fs::metadata(&s).and_then(|m| m.modified())
                && out_run.as_ref().is_none_or(|(t, _, _)| m > *t)
            {
                out_run = Some((m, s, p.join("out")));
            }
        }
    }

    let (Some((_, script_bin)), Some((_, stdout_file, out_dir))) = (bin, out_run) else {
        return Ok(());
    };
    let Ok(stdout_text) = std::fs::read_to_string(&stdout_file) else {
        return Ok(());
    };
    let watched_by_script = stdout_text.lines().any(|line| {
        let rel = line
            .strip_prefix("cargo:rerun-if-changed=")
            .or_else(|| line.strip_prefix("cargo::rerun-if-changed="));
        let Some(rel) = rel else { return false };
        let target = clean_path(&member.dir.join(rel.trim()));
        changed_assets
            .iter()
            .any(|a| *a == target || a.starts_with(&target))
    });
    if !watched_by_script {
        return Ok(());
    }
    let output = Command::new(&script_bin)
        .current_dir(&member.dir)
        .env("CARGO_MANIFEST_DIR", &member.dir)
        .env("OUT_DIR", &out_dir)
        .env("PROFILE", "debug")
        .env("OPT_LEVEL", "0")
        .output();
    match output {
        Ok(out) if !out.status.success() => {
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() {
                eprint!("{err}");
            } else {
                say(format!("build.rs for {} failed ({})", member.name, out.status));
            }
            Err(Swap::Broken)
        }
        _ => Ok(()),
    }
}

fn is_split_mismatch_error(errors: &[String]) -> bool {
    errors.iter().any(|e| {
        e.contains("[E0460]")
            || e.contains("[E0463]")
            || e.contains("[E0464]")
            || e.contains("[E0465]")
            || e.contains("[E0514]")
            || e.contains("found possibly newer version of crate")
            || e.contains("can't find crate for")
    })
}

fn format_diag(d: &crate::cargo::Diagnostic) -> String {
    if let Some(rendered) = d.rendered.as_deref()
        && !rendered.is_empty()
    {
        return format!("\0{rendered}");
    }
    let at = d
        .location
        .as_ref()
        .map(|l| format!("  {}:{}", l.file, l.line))
        .unwrap_or_default();
    format!("{}{at}", d.message)
}

use crate::classify::meaningful;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_mismatch_error_ignores_normal_user_compile_errors() {
        assert!(!is_split_mismatch_error(&[
            "\0error[E0369]: binary operation `==` cannot be applied to type `RecapKind`".into(),
        ]));
        assert!(!is_split_mismatch_error(&[
            "\0error[E0308]: mismatched types".into(),
        ]));
        assert!(is_split_mismatch_error(&[
            "\0error[E0460]: found possibly newer version of crate `foo` which `bar` depends on".into(),
        ]));
        assert!(is_split_mismatch_error(&[
            "\0error[E0463]: can't find crate for `bytemate__foo`".into(),
        ]));
    }

    #[test]
    fn public_const_distinguishes_visibility() {
        assert!(!is_public_const("const AVATAR: f32 = 72.0;", "AVATAR"));
        assert!(!is_public_const("pub(crate) const AVATAR: f32 = 72.0;", "AVATAR"));
        assert!(!is_public_const("pub(super) const AVATAR: f32 = 72.0;", "AVATAR"));
        assert!(!is_public_const("pub(in crate::foo) const AVATAR: f32 = 72.0;", "AVATAR"));
        assert!(!is_public_const("pub const AVATAR_SIZE: f32 = 72.0;", "AVATAR"));
        assert!(is_public_const("pub const AVATAR: f32 = 72.0;", "AVATAR"));
        assert!(is_public_const("pub  const  AVATAR: f32 = 72.0;", "AVATAR"));
    }

    #[test]
    fn exported_macro_detection() {
        let priv_mac = "macro_rules! foo { () => { 1 }; }";
        assert!(!is_exported_macro(&[priv_mac], &[priv_mac], "foo"));

        let exp_mac = "#[macro_export]\nmacro_rules! foo { () => { 1 }; }";
        assert!(is_exported_macro(&[exp_mac], &[exp_mac], "foo"));

        let reexport = "pub use inner::foo;";
        assert!(is_exported_macro(&[priv_mac, reexport], &[priv_mac], "foo"));
    }

    #[test]
    fn without_use_lines_strips_reexports_only() {
        let facade = "pub use sub::AVATAR;\npub fn f() -> u32 { 1 }\n";
        let stripped = without_use_lines(facade);
        assert!(!mentions_word(&stripped, "AVATAR"));
        assert!(mentions_word(&stripped, "f"));

        let facade_using = "pub use sub::AVATAR;\npub fn f() -> f32 { AVATAR }\n";
        let stripped_using = without_use_lines(facade_using);
        assert!(mentions_word(&stripped_using, "AVATAR"));
    }

    #[test]
    fn added_or_removed_item_distinguishes_new_exports_from_value_edits() {
        let old = "// yawn:items 1111@c:SHARED 2222@f:existing\n";
        let edited_const = "// yawn:items 9999@c:SHARED 2222@f:existing\n";
        let added_fn = "// yawn:items 1111@c:SHARED 2222@f:existing 3333@f:render_hangman\n";
        let removed_fn = "// yawn:items 1111@c:SHARED\n";
        assert!(!has_added_or_removed_item(old, edited_const));
        assert!(has_added_or_removed_item(old, added_fn));
        assert!(has_added_or_removed_item(old, removed_fn));
    }
}
