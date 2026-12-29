//! Compiles a crate as several: the crates `huss-split` cut it into, in the order of their
//! dependencies and side by side, and then the thin crate that names them, which is the one cargo
//! asked for.

use crate::hot::{Rewritten, START};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Below this many crates a split costs more than it saves
const MIN_CRATES: usize = 4;

pub fn enabled() -> bool {
    std::env::var("HUSS_SPLIT").map(|v| v != "0").unwrap_or(true)
}

fn threshold() -> usize {
    std::env::var("HUSS_SPLIT_LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(1000)
}

fn release_threshold() -> usize {
    if let Ok(v) = std::env::var("HUSS_SPLIT_LINES")
        && let Ok(n) = v.parse()
    {
        return n;
    }
    std::env::var("HUSS_RELEASE_SPLIT_LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(8000)
}

fn value<'a>(argv: &'a [String], flag: &str) -> Option<&'a String> {
    argv.iter().position(|a| a == flag).and_then(|i| argv.get(i + 1))
}

fn hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// The command line of one crate of the split, made from the one cargo gave for the whole
fn argv_for(base: &[String], root: &Path, name: &str, file: &Path, deps: &[(String, PathBuf)], release: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < base.len() {
        let a = base[i].as_str();
        let next = base.get(i + 1).map(String::as_str).unwrap_or("");
        match a {
            "--crate-name" | "--crate-type" | "--emit" | "--json" | "--out-dir" => {
                i += 2;
                continue;
            }
            "-Z" if next.starts_with("embed-metadata=") => {
                i += 2;
                continue;
            }
            "-C" if next.starts_with("metadata=")
                || next.starts_with("extra-filename=")
                || next.starts_with("incremental=")
                || next.starts_with("codegen-units=") =>
            {
                i += 2;
                continue;
            }
            _ => {}
        }
        if a.starts_with("--emit=")
            || a.starts_with("--json=")
            || a.starts_with("-Cmetadata=")
            || a.starts_with("-Cextra-filename=")
            || a.starts_with("-Cincremental=")
            || a.starts_with("-Ccodegen-units=")
        {
            i += 1;
            continue;
        }
        if a.ends_with(".rs") && Path::new(a) == root {
            out.push(file.to_string_lossy().into_owned());
        } else {
            out.push(base[i].clone());
        }
        i += 1;
    }
    out.extend(["--crate-name".into(), name.into(), "--crate-type".into(), "rlib".into()]);
    out.push("--emit=dep-info,metadata,link".into());
    out.push("--cap-lints=allow".into());
    // An optimized crate stays one unit: more would run local ThinLTO over them. Without optimization one unit only leaves
    // the large crates waiting for a single thread.
    let optimized = release
        || base.windows(2).any(|w| w[0] == "-C" && w[1].strip_prefix("opt-level=").is_some_and(|level| level != "0"))
        || base.iter().any(|a| a.strip_prefix("-Copt-level=").is_some_and(|level| level != "0"));
    out.extend(["-C".into(), if optimized { "codegen-units=1" } else { "codegen-units=16" }.into()]);
    let meta = value(base, "-C")
        .filter(|v| v.starts_with("metadata="))
        .cloned()
        .or_else(|| base.iter().find_map(|a| a.strip_prefix("-Cmetadata=").map(|v| format!("metadata={v}"))))
        .or_else(|| {
            base.windows(2).find(|w| w[0] == "-C" && w[1].starts_with("metadata=")).map(|w| w[1].clone())
        })
        .unwrap_or_default();
    out.extend(["-C".into(), format!("metadata={:x}", hash(&format!("{meta}{name}")))]);
    out.extend(["-C".into(), "extra-filename=-huss".into()]);
    if let Some(dir) = value(base, "--out-dir") {
        out.extend(["--out-dir".into(), dir.clone()]);
        out.extend(["-L".into(), format!("dependency={dir}")]);
        if let Some(incr) = base.windows(2).find(|w| w[0] == "-C" && w[1].starts_with("incremental=")) {
            out.extend(["-C".into(), format!("{}/{name}", incr[1])]);
        }
    }
    for (dep, path) in deps {
        out.extend(["--extern".into(), format!("{dep}={}", path.display())]);
    }
    out
}

/// What the compile of the groups left: the arguments for the crate that names them, or the lines of
/// what went wrong
pub enum Outcome {
    /// The crate is not worth splitting
    Whole,
    Split { argv: Vec<String>, groups: Vec<Vec<String>> },
    Failed(Vec<String>),
    Killed(i32),
    /// A file of the crate does not parse: nothing is compiled, the error is the answer
    Invalid(Vec<String>),
}

/// What the compile of one crate of the split reports
enum Step {
    /// Its metadata is written, with the hash of it: the crates that use it can start
    Metadata(String, u64),
    Done { name: String, ok: bool, signal: Option<i32>, lines: Vec<String> },
}

pub fn compile(argv: &[String], r: &Rewritten, rustc: &(dyn Fn(&[String]) -> Command + Sync)) -> Outcome {
    let outcome = compile_groups(argv, r, rustc);
    if !r.release
        && !matches!(outcome, Outcome::Split { .. })
        && let Some(root) = root_of(argv)
        && let Ok(mut text) = std::fs::read_to_string(&root)
        && !text.ends_with(START)
    {
        text.push_str(START);
        let _ = std::fs::write(&root, text);
    }
    outcome
}

fn compile_groups(argv: &[String], r: &Rewritten, rustc: &(dyn Fn(&[String]) -> Command + Sync)) -> Outcome {
    if !enabled() {
        return Outcome::Whole;
    }
    let Some(root) = root_of(argv) else {
        return Outcome::Whole;
    };
    let bin = argv.windows(2).any(|w| w[0] == "--crate-type" && w[1] == "bin");
    let (Some(out_dir), Some(pkg)) = (value(argv, "--out-dir").map(PathBuf::from), value(argv, "--crate-name").cloned()) else {
        return Outcome::Whole;
    };
    // the marker that loads the swapped code goes to the crate that names the others
    if !r.release
        && let Ok(text) = std::fs::read_to_string(&root)
        && let Some(stripped) = text.strip_suffix(START)
    {
        let _ = std::fs::write(&root, stripped);
    }
    let off = r.hot.join("split-off").join(&r.pkg);
    if off.exists() {
        return Outcome::Whole;
    }
    let module = match huss_split::load(&root) {
        Ok(m) => m,
        Err(_) => {
            let errors = syntax_errors(argv, &root, r, rustc);
            return if errors.is_empty() { Outcome::Whole } else { Outcome::Invalid(errors) };
        }
    };
    if huss_split::has_macro_use(&module) {
        return Outcome::Whole;
    }
    let thresh = if r.release { release_threshold() } else { threshold() };
    if r.release && module.lines < thresh {
        return Outcome::Whole;
    }
    let analysis = huss_split::analyze(&module, thresh);
    let plan = huss_split::plan(&analysis);
    let plan = if r.release { huss_split::coalesce(plan, &analysis, thresh) } else { plan };
    if plan.groups.len() < MIN_CRATES {
        return Outcome::Whole;
    }
    let split_dir = r.hot.join(if r.release { "split-release" } else { "split" }).join(&r.pkg);
    let crates = match huss_split::generate(&module, &analysis, &plan, &pkg, &split_dir, bin) {
        Ok(c) => c,
        Err(_) => return Outcome::Whole,
    };
    let rlib = |name: &str| out_dir.join(format!("lib{name}-huss.rlib"));
    let groups: Vec<&huss_split::Crate> = crates.iter().filter(|c| !c.is_root).collect();
    let facade = crates.iter().find(|c| c.is_root).expect("the crate that names the others");
    let mut jobs: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for c in &groups {
        // The metadata is all a crate needs of the others, and it is there long before their code
        let deps: Vec<(String, PathBuf)> = c.deps.iter().map(|d| (d.clone(), rlib(d).with_extension("rmeta"))).collect();
        let built = argv_for(argv, &root, &c.name, &c.root_file, &deps, r.release);
        if !r.release {
            let _ = std::fs::write(c.root_file.with_file_name("argv.txt"), built.join("\n"));
        }
        jobs.insert(c.name.clone(), (built, c.deps.clone()));
    }
    write_plan(r, &crates, &root, bin);
    let by_name: BTreeMap<&str, &huss_split::Crate> = groups.iter().map(|c| (c.name.as_str(), *c)).collect();
    // Critical-path priority: compile crates that unblock the most downstream work (and larger
    // crates) first, instead of alphabetical order which can starve cores behind `bot_core`.
    let priority: BTreeMap<String, (usize, u64)> = {
        let mut rev: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (name, (_, deps)) in &jobs {
            for d in deps {
                rev.entry(d.as_str()).or_default().push(name.as_str());
            }
        }
        jobs.keys()
            .map(|name| {
                let mut seen: BTreeSet<&str> = BTreeSet::new();
                let mut stack = vec![name.as_str()];
                while let Some(cur) = stack.pop() {
                    if let Some(nexts) = rev.get(cur) {
                        for &nx in nexts {
                            if seen.insert(nx) {
                                stack.push(nx);
                            }
                        }
                    }
                }
                let bytes: u64 = by_name
                    .get(name.as_str())
                    .map(|c| c.files.iter().filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len())).sum())
                    .unwrap_or(0);
                (name.clone(), (seen.len(), bytes))
            })
            .collect()
    };
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut readable: BTreeSet<String> = BTreeSet::new();
    let mut started: BTreeSet<String> = BTreeSet::new();
    let mut failed: Option<Vec<String>> = None;
    let mut killed: Option<i32> = None;
    let mut product: BTreeMap<String, u64> = BTreeMap::new();
    let workers = std::env::var("CARGO_BUILD_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4));
    let (tx, rx) = std::sync::mpsc::channel::<Step>();
    let mut running = 0usize;
    let sibling_names: BTreeSet<&str> = jobs.keys().map(String::as_str).collect();
    // by content: a library built again from the same sources has a new date and the same metadata
    let libraries: BTreeMap<&str, u64> = jobs
        .values()
        .flat_map(|(argv, _)| argv.windows(2))
        .filter(|w| w[0] == "--extern")
        .filter_map(|w| w[1].split_once('='))
        .filter(|(name, _)| !sibling_names.contains(name.trim_start_matches("noprelude:")))
        .map(|(_, path)| path)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|path| (path, product_hash(Path::new(path))))
        .collect();
    let text_hash = |paths: &[PathBuf], extra: &[u64], argv: &[String]| -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        argv.hash(&mut h);
        extra.hash(&mut h);
        for w in argv.windows(2) {
            if w[0] == "--extern"
                && let Some((_, path)) = w[1].split_once('=')
                && let Some(library) = libraries.get(path)
            {
                library.hash(&mut h);
            }
        }
        for p in paths {
            p.hash(&mut h);
            std::fs::read(p).unwrap_or_default().hash(&mut h);
        }
        h.finish()
    };
    std::thread::scope(|scope| {
        loop {
            if failed.is_none() {
                let mut ready: Vec<String> = jobs
                    .iter()
                    .filter(|(n, (_, deps))| {
                        !started.contains(*n) && deps.iter().all(|d| readable.contains(d))
                    })
                    .map(|(n, _)| n.clone())
                    .collect();
                ready.sort_by(|a, b| {
                    let pa = priority.get(a).copied().unwrap_or((0, 0));
                    let pb = priority.get(b).copied().unwrap_or((0, 0));
                    pb.cmp(&pa).then_with(|| a.cmp(b))
                });
                for name in ready {
                    if running >= workers {
                        break;
                    }
                    let (a, deps) = jobs[&name].clone();
                    let c = by_name[name.as_str()];
                    started.insert(name.clone());
                    let mut inputs: Vec<PathBuf> = c.files.clone();
                    if let Some(dir) = c.root_file.parent() {
                        let mut found = Vec::new();
                        crate::hot::collect_rs(dir, &mut found);
                        inputs.extend(found);
                    }
                    inputs.sort();
                    inputs.dedup();
                    let deps_out: Vec<u64> = deps.iter().map(|d| product.get(d).copied().unwrap_or(0)).collect();
                    let key = text_hash(&inputs, &deps_out, &a);
                    let out = rlib(&name);
                    let stamp = out.with_extension("fp");
                    let fresh = out.is_file()
                        && out.with_extension("rmeta").is_file()
                        && std::fs::read_to_string(&stamp).is_ok_and(|t| Some(t) == stamp_of(key, &out));
                    let tx = tx.clone();
                    running += 1;
                    scope.spawn(move || {
                        if fresh {
                            let _ = tx.send(Step::Metadata(name.clone(), product_hash(&out)));
                            let _ = tx.send(Step::Done { name, ok: true, signal: None, lines: Vec::new() });
                            return;
                        }
                        // a build cut short must not leave the old stamp beside the new metadata
                        let _ = std::fs::remove_file(&stamp);
                        let began = std::time::Instant::now();
                        let clock = std::time::SystemTime::now();
                        let mut cmd = rustc(&a);
                        // rustc says when the metadata is written, and the crates that wait for it start then
                        if a.iter().any(|f| f == "--error-format=json") {
                            cmd.arg("--json=artifacts");
                        }
                        cmd.stderr(Stdio::piped());
                        let Ok(mut child) = cmd.spawn() else {
                            let lines = vec!["huss: cannot run rustc".to_string()];
                            let _ = tx.send(Step::Done { name, ok: false, signal: None, lines });
                            return;
                        };
                        let mut lines: Vec<String> = Vec::new();
                        let mut told = false;
                        if let Some(err) = child.stderr.take() {
                            use std::io::BufRead;
                            for line in std::io::BufReader::new(err).split(b'\n').map_while(Result::ok) {
                                let line = String::from_utf8_lossy(&line).into_owned();
                                if !line.contains("\"artifact\"") {
                                    lines.push(line);
                                } else if !told && line.contains("\"emit\":\"metadata\"") {
                                    told = true;
                                    let _ = tx.send(Step::Metadata(name.clone(), product_hash(&out)));
                                }
                            }
                        }
                        let status = child.wait();
                        #[cfg(unix)]
                        let signal = {
                            use std::os::unix::process::ExitStatusExt;
                            status.as_ref().ok().and_then(|s| s.signal())
                        };
                        #[cfg(not(unix))]
                        let signal: Option<i32> = None;
                        let ok = status.is_ok_and(|s| s.success());
                        if let Some(file) = std::env::var_os("HUSS_TIMES") {
                            use std::io::Write;
                            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
                                let _ = writeln!(f, "{name} {:.2}", began.elapsed().as_secs_f32());
                            }
                        }
                        // a file saved while rustc ran may have been read before that
                        let settled = embedded(&out)
                            .iter()
                            .all(|p| std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t < clock));
                        if ok
                            && settled
                            && let Some(text) = stamp_of(key, &out)
                        {
                            let _ = std::fs::write(&stamp, text);
                        }
                        if ok && !told {
                            let _ = tx.send(Step::Metadata(name.clone(), product_hash(&out)));
                        }
                        let _ = tx.send(Step::Done { name, ok, signal, lines });
                    });
                }
            }
            if running == 0 {
                break;
            }
            let (name, ok, sig, lines) = match rx.recv() {
                Ok(Step::Metadata(name, hash)) => {
                    product.insert(name.clone(), hash);
                    readable.insert(name);
                    continue;
                }
                Ok(Step::Done { name, ok, signal, lines }) => (name, ok, signal, lines),
                Err(_) => break,
            };
            running -= 1;
            if let Some(s) = sig {
                killed = Some(s);
                failed.get_or_insert_with(Vec::new);
            } else if ok {
                done.insert(name);
            } else {
                failed.get_or_insert_with(Vec::new).extend(lines);
            }
        }
    });
    if let Some(s) = killed {
        return Outcome::Killed(s);
    }
    if failed.is_none() && done.len() < jobs.len() {
        return Outcome::Failed(vec!["huss: the crates of the split depend on each other in a circle".into()]);
    }
    if let Some(lines) = failed {
        return Outcome::Failed(lines);
    }
    let mut named = argv_with_root(argv, &root, &facade.root_file);
    named.extend(["-L".into(), format!("dependency={}", out_dir.display())]);
    for c in &groups {
        named.extend(["--extern".into(), format!("{}={}", c.name, rlib(&c.name).display())]);
    }
    if !r.release
        && let Ok(mut text) = std::fs::read_to_string(&facade.root_file)
    {
        text.push_str(START);
        let _ = std::fs::write(&facade.root_file, text);
    }
    Outcome::Split { argv: named, groups: groups.iter().map(|c| jobs[&c.name].0.clone()).collect() }
}

/// The errors rustc has for the whole crate when it stops after `stage`, one JSON object a line. No
/// code is generated and no types are checked, so it takes a fraction of the memory of a build
fn errors_until(stage: &str, argv: &[String], root: &Path, rustc: &(dyn Fn(&[String]) -> Command + Sync)) -> Vec<String> {
    let mut check = vec![argv[0].clone(), root.to_string_lossy().into_owned()];
    let mut i = 1;
    while i < argv.len() {
        let a = argv[i].as_str();
        let pair = matches!(a, "--crate-name" | "--crate-type" | "--cfg" | "--check-cfg" | "-L" | "--extern");
        if a.starts_with("--edition") || a.starts_with("--json") && a.contains('=') {
            check.push(a.to_string());
        } else if pair && i + 1 < argv.len() {
            check.push(a.to_string());
            check.push(argv[i + 1].clone());
            i += 1;
        }
        i += 1;
    }
    check.extend(["--error-format=json".into(), format!("-Zunpretty={stage}")]);
    let Ok(out) = rustc(&check).stdout(Stdio::null()).stderr(Stdio::piped()).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| serde_json::from_str::<serde_json::Value>(l).is_ok_and(|v| v["level"] == "error"))
        .map(str::to_string)
        .collect()
}

/// The errors of a failed split that are mistakes in the code and not of the cut, so that building
/// the crate whole would only find them again. `None` when the cut may be to blame
pub fn own_errors(argv: &[String], held: &[String], rustc: &(dyn Fn(&[String]) -> Command + Sync)) -> Option<Vec<String>> {
    let root = root_of(argv)?;
    let names: Vec<String> = errors_until("hir", argv, &root, rustc).into_iter().filter(|l| code_of(l).is_some()).collect();
    if !names.is_empty() {
        return Some(names);
    }
    let prefix = format!("{}__", value(argv, "--crate-name")?);
    held.iter().any(|l| is_missing_method(l, &prefix)).then(|| held.to_vec())
}

fn root_of(argv: &[String]) -> Option<PathBuf> {
    argv.iter().enumerate().skip(1).find_map(|(i, a)| {
        (a.ends_with(".rs") && !a.starts_with('-') && !matches!(argv[i - 1].as_str(), "--extern" | "-L"))
            .then(|| PathBuf::from(a))
    })
}

fn code_of(line: &str) -> Option<String> {
    let v = serde_json::from_str::<serde_json::Value>(line).ok()?;
    (v["level"] == "error").then(|| v["code"]["code"].as_str().map(str::to_string)).flatten()
}

/// A method that does not exist. One of a trait of the crate itself that is out of scope is left
/// out: the cut may have lost its import
fn is_missing_method(line: &str, prefix: &str) -> bool {
    if code_of(line).as_deref() != Some("E0599") {
        return false;
    }
    let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    let mut help = String::new();
    for c in v["children"].as_array().into_iter().flatten() {
        help.push_str(c["message"].as_str().unwrap_or_default());
        for s in c["spans"].as_array().into_iter().flatten() {
            help.push_str(s["suggested_replacement"].as_str().unwrap_or_default());
        }
        help.push('\n');
    }
    !(help.contains("in scope") && (help.contains("crate::") || help.contains(prefix)))
}

/// What rustc says about the files of a crate that the splitter could not read, when it is a
/// mistake in the syntax: the splitter reads less than rustc does, so anything else is left to the
/// build of the whole crate
fn syntax_errors(argv: &[String], root: &Path, r: &Rewritten, rustc: &(dyn Fn(&[String]) -> Command + Sync)) -> Vec<String> {
    let mut found = Vec::new();
    for line in errors_until("ast-tree,expanded", argv, root, rustc) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let message = v["message"].as_str().unwrap_or_default();
        let resolution = ["cannot find", "unresolved", "failed to resolve", "can't find crate", "could not find", "aborting due", "error: aborting"];
        if resolution.iter().any(|p| message.starts_with(p)) || message.starts_with("aborting") {
            continue;
        }
        let span = v["spans"].as_array().and_then(|s| s.iter().find(|s| s["is_primary"] == true));
        let place = span
            .map(|s| {
                let name = Path::new(s["file_name"].as_str().unwrap_or("?"));
                let shown = name.strip_prefix(&r.copy).map(|rest| r.src_dir.join(rest)).unwrap_or_else(|_| name.to_path_buf());
                format!("{}:{}:{}", shown.display(), s["line_start"], s["column_start"])
            })
            .unwrap_or_default();
        found.push(format!("{place}: {message}"));
    }
    found
}

fn argv_with_root(argv: &[String], root: &Path, file: &Path) -> Vec<String> {
    argv.iter()
        .map(|a| if a.ends_with(".rs") && Path::new(a) == root { file.to_string_lossy().into_owned() } else { a.clone() })
        .collect()
}

/// What the engine needs to know about the split: the crates, their files and what they use
fn write_plan(r: &Rewritten, crates: &[huss_split::Crate], root: &Path, bin: bool) {
    let list: Vec<serde_json::Value> = crates
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name,
                "root": c.root_file,
                "deps": c.deps,
                "facade": c.is_root,
                "files": c.files,
                "main_file": if c.is_root { root.file_name().map(|n| n.to_string_lossy().into_owned()) } else { None },
                "bin": bin,
            })
        })
        .collect();
    let dir = r.hot.join("split");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(format!("{}.json", r.pkg)), serde_json::Value::Array(list).to_string());
}

/// The dependency file of the crate that names the others lists the files of the whole, so cargo
/// notices when one of them changes
pub fn depinfo(argv: &[String], groups: &[Vec<String>], copy: &Path, src_dir: &Path) {
    let (Some(out), Some(name)) = (value(argv, "--out-dir"), value(argv, "--crate-name")) else { return };
    let mut files = Vec::new();
    crate::hot::collect_rs(copy, &mut files);
    for g in groups {
        if let Some(part) = value(g, "--crate-name") {
            files.extend(embedded(&Path::new(out).join(format!("lib{part}-huss.rlib"))));
        }
    }
    let files: BTreeSet<PathBuf> =
        files.iter().map(|f| src_dir.join(f.strip_prefix(copy).unwrap_or(f))).collect();
    let Ok(rd) = std::fs::read_dir(out) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        // a program has no hash in its name
        if (n.starts_with(&format!("{name}-")) && n.ends_with(".d") || n == format!("{name}.d"))
            && let Ok(text) = std::fs::read_to_string(e.path())
        {
            let list: Vec<String> = files.iter().map(|f| f.to_string_lossy().replace(' ', "\\ ")).collect();
            let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
            // cargo reads the first list of the file and no other
            if let Some(first) = lines.iter_mut().find(|l| !l.starts_with('#') && l.contains(": ")) {
                *first = format!("{first} {}", list.join(" "));
                let _ = std::fs::write(e.path(), lines.join("\n") + "\n");
            }
        }
    }
}

/// A crate of a split package, as the engine knows it
#[derive(Clone, Debug)]
pub struct Part {
    pub name: String,
    pub deps: Vec<String>,
    pub facade: bool,
    pub files: Vec<PathBuf>,
    /// For the crate that names the others: the name of the root file of the package
    pub main_file: Option<PathBuf>,
}

pub fn load_plans(hot: &Path) -> BTreeMap<String, Vec<Part>> {
    let mut out = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(hot.join("split")) else { return out };
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(pkg) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else { continue };
        // a package that was built whole after all: its plan is left from the cut that did not compile
        if hot.join("split-off").join(&pkg).exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(v) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else { continue };
        let parts = v
            .iter()
            .map(|c| Part {
                name: c["name"].as_str().unwrap_or_default().to_string(),
                deps: c["deps"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(str::to_string)).collect(),
                facade: c["facade"].as_bool().unwrap_or(false),
                files: c["files"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(PathBuf::from)).collect(),
                main_file: c["main_file"].as_str().map(PathBuf::from),
            })
            .collect();
        out.insert(pkg, parts);
    }
    out
}

struct Cut {
    analysis: huss_split::Analysis,
    plan: huss_split::Plan,
    digests: std::collections::BTreeMap<PathBuf, u64>,
}

thread_local! {
    static CUTS: std::cell::RefCell<std::collections::HashMap<String, Cut>> = Default::default();
}

/// Reads the package as it is now, so that an edit that moves nothing is told apart from one that
/// does
pub fn prime(hot: &Path, pkg: &str, root: &Path) {
    let Ok(module) = huss_split::load(root) else { return };
    let analysis = huss_split::analyze(&module, threshold());
    let plan = huss_split::plan(&analysis);
    let digests = huss_split::digests(&module, threshold(), None);
    let _ = huss_split::generate(
        &module,
        &analysis,
        &plan,
        &pkg.replace('-', "_"),
        &hot.join("split").join(pkg),
        is_bin(hot, pkg),
    );
    CUTS.with(|c| c.borrow_mut().insert(pkg.to_string(), Cut { analysis, plan, digests }));
}

/// The digests of the last cut with those of the files that were edited, or are new, taken again
fn merged_digests(pkg: &str, module: &huss_split::Module, edited: &BTreeSet<PathBuf>) -> BTreeMap<PathBuf, u64> {
    let old = CUTS.with(|c| c.borrow().get(pkg).map(|cut| cut.digests.clone()));
    let Some(mut all) = old else { return huss_split::digests(module, threshold(), None) };
    let mut files = BTreeSet::new();
    module.walk(&mut |m| {
        if edited.contains(&m.file) || !all.contains_key(&m.file) {
            files.insert(m.file.clone());
        }
    });
    all.extend(huss_split::digests(module, threshold(), Some(&files)));
    all
}

/// Cuts the package again after an edit and says whether it came out as before
pub fn regenerate(
    hot: &Path,
    pkg: &str,
    root: &Path,
    before: &[Part],
    edited: &BTreeSet<PathBuf>,
) -> Result<Vec<Part>, String> {
    let prof = std::env::var_os("YAWN_PROFILE").is_some();
    let t = std::time::Instant::now();
    let module = huss_split::load(root)?;
    if prof {
        huss_split::profile::push(format!("SIDE-PROF regenerate load {:?}", t.elapsed()));
    }
    if huss_split::has_macro_use(&module) {
        return Err("the crate takes macros by `#[macro_use]`".into());
    }
    let t = std::time::Instant::now();
    let now_digests = huss_split::digests(&module, threshold(), Some(edited));
    let unmoved = CUTS.with(|c| {
        c.borrow().get(pkg).is_some_and(|cut| {
            !edited.is_empty() && edited.iter().all(|f| now_digests.get(f).is_some() && now_digests.get(f) == cut.digests.get(f))
        })
    });
    if prof {
        huss_split::profile::push(format!("SIDE-PROF regenerate digests {:?} (unmoved: {unmoved})", t.elapsed()));
    }
    let bin = is_bin(hot, pkg);
    let crate_name = pkg.replace('-', "_");
    let out = hot.join("split").join(pkg);
    if unmoved {
        huss_split::refresh(&module, &out)?;
        if prof {
            huss_split::profile::push(format!("SIDE-PROF regenerate refresh {:?}", t.elapsed()));
        }
        return Ok(before.to_vec());
    }
    let t = std::time::Instant::now();
    let crates = if unmoved {
        CUTS.with(|c| {
            let c = c.borrow();
            let cut = c.get(pkg).expect("checked above");
            huss_split::generate(&module, &cut.analysis, &cut.plan, &crate_name, &out, bin)
        })?
    } else {
        let analysis = huss_split::analyze(&module, threshold());
        if prof {
            huss_split::profile::push(format!("SIDE-PROF regenerate analyze {:?}", t.elapsed()));
        }
        let plan = huss_split::plan(&analysis);
        if prof {
            huss_split::profile::push(format!("SIDE-PROF regenerate plan {:?}", t.elapsed()));
        }
        let same = CUTS.with(|c| {
            c.borrow().get(pkg).is_some_and(|cut| {
                format!("{:?}", cut.plan) == format!("{:?}", plan) && format!("{:?}", cut.analysis) == format!("{:?}", analysis)
            })
        });
        if same {
            huss_split::refresh(&module, &out)?;
            let digests = merged_digests(pkg, &module, edited);
            CUTS.with(|c| {
                if let Some(cut) = c.borrow_mut().get_mut(pkg) {
                    cut.digests = digests;
                }
            });
            if prof {
                huss_split::profile::push(format!("SIDE-PROF regenerate same cut {:?}", t.elapsed()));
            }
            return Ok(before.to_vec());
        }
        let crates = huss_split::generate(&module, &analysis, &plan, &crate_name, &out, bin)?;
        if prof {
            huss_split::profile::push(format!("SIDE-PROF regenerate generated {:?}", t.elapsed()));
        }
        let digests = merged_digests(pkg, &module, edited);
        if prof {
            huss_split::profile::push(format!("SIDE-PROF regenerate digested {:?}", t.elapsed()));
        }
        CUTS.with(|c| c.borrow_mut().insert(pkg.to_string(), Cut { analysis, plan, digests }));
        crates
    };
    if prof {
        huss_split::profile::push(format!("SIDE-PROF regenerate generate {:?}", t.elapsed()));
    }
    let now: Vec<Part> = crates
        .iter()
        .map(|c| Part {
            name: c.name.clone(),
            deps: c.deps.clone(),
            facade: c.is_root,
            files: c.files.clone(),
            main_file: before.iter().find(|b| b.facade && c.is_root).and_then(|b| b.main_file.clone()),
        })
        .collect();
    Ok(now)
}

fn is_bin(hot: &Path, pkg: &str) -> bool {
    std::fs::read_to_string(hot.join("split").join(format!("{pkg}.json")))
        .map(|t| t.contains("\"bin\":true"))
        .unwrap_or(false)
}

/// Cuts the package again: what turned the cutting off was an error of the code, not of the cut
pub fn turn_on(r: &Rewritten) {
    let _ = std::fs::remove_file(r.hot.join("split-off").join(&r.pkg));
}

/// Marks the package as one that is not cut; `false` when it already was
fn may_be_split_error(why: &[String]) -> bool {
    const CODES: &[&str] = &[
        "E0116", "E0117", "E0364", "E0365", "E0412", "E0425", "E0432", "E0433", "E0446",
        "E0599", "E0603", "E0616", "E0624",
    ];
    why.iter().any(|l| {
        CODES.iter().any(|c| l.contains(c))
            || l.contains("is private")
            || l.contains("depend on each other in a circle")
    })
}

pub fn turn_off(r: &Rewritten, why: &[String]) -> bool {
    let off = r.hot.join("split-off").join(&r.pkg);
    if off.exists() {
        return false;
    }
    let had_plan = r.hot.join("split").join(format!("{}.json", r.pkg)).is_file();
    if had_plan && !may_be_split_error(why) {
        return false;
    }
    if why.iter().any(|l| l.contains("can't find crate") || l.contains("E0463")) {
        return false;
    }
    if let Some(dir) = off.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&off, why.join("\n")).is_ok()
}

/// The library a crate of the build left, which others are compiled against: its metadata when it
/// has some
pub fn set_products(hot: &Path, pkg: &str) {
    let build = hot.join("target").join("debug").join("build");
    let dir = [pkg.replace('_', "-"), pkg.to_string()].into_iter().map(|n| build.join(n)).find(|d| d.is_dir()).unwrap_or(build);
    if let Ok(mut f) = FACADE_OUT.lock() {
        *f = Some(dir);
    }
    if let Ok(mut f) = NATIVE_TMP.lock() {
        *f = Some(hot.join("native-tmp"));
    }
}

static FACADE_OUT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
static NATIVE_TMP: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub fn product(lane: &mut crate::replay::Lane, name: &str) -> Option<PathBuf> {
    if let Some(rec) = lane.recorded(name) {
        let arg = |key: &str| rec.argv.windows(2).find(|w| w[0] == key).map(|w| w[1].clone());
        if let (Some(out_dir), Some(crate_name)) = (arg("--out-dir"), arg("--crate-name")) {
            let extra = rec
                .argv
                .windows(2)
                .find(|w| w[0] == "-C" && w[1].starts_with("extra-filename="))
                .map(|w| w[1]["extra-filename=".len()..].to_string())
                .unwrap_or_default();
            let base = format!("lib{crate_name}{extra}");
            let rmeta = PathBuf::from(&out_dir).join(format!("{base}.rmeta"));
            let rlib = PathBuf::from(&out_dir).join(format!("{base}.rlib"));
            if rmeta.is_file() {
                return Some(rmeta);
            }
            if rlib.is_file() {
                return Some(rlib);
            }
        }
    }
    if let Some(root) = FACADE_OUT.lock().ok().and_then(|g| g.clone()) {
        let mut dirs = vec![root.clone()];
        if let Ok(rd) = std::fs::read_dir(&root) {
            dirs.extend(rd.flatten().map(|e| e.path().join("out")));
        }
        for dir in dirs {
            let rmeta = dir.join(format!("lib{name}-huss.rmeta"));
            let rlib = dir.join(format!("lib{name}-huss.rlib"));
            if rmeta.is_file() {
                return Some(rmeta);
            }
            if rlib.is_file() {
                return Some(rlib);
            }
        }
    }
    // A sub-crate created by an earlier swap (e.g. a new file) was never built by cargo, so its
    // only artifact lives in `native-tmp/<name>/`
    if let Some(tmp) = NATIVE_TMP.lock().ok().and_then(|g| g.clone()) {
        let dir = tmp.join(name);
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            if let Some(rmeta) = files.iter().find(|p| p.extension().is_some_and(|x| x == "rmeta")) {
                return Some(rmeta.clone());
            }
            if let Some(rlib) = files.iter().find(|p| p.extension().is_some_and(|x| x == "rlib")) {
                return Some(rlib.clone());
            }
        }
    }
    None
}

/// The command to compile a crate of the split that did not exist when the build ran: that of
/// another crate of it, with the name and the file changed and every library the others use
pub fn template(
    lane: &mut crate::replay::Lane,
    parts: &[Part],
    name: &str,
    split_dir: &Path,
) -> Option<crate::replay::Recorded> {
    let mut base: Option<crate::replay::Recorded> = None;
    let mut externs: BTreeMap<String, String> = BTreeMap::new();
    let names: BTreeSet<&str> = parts.iter().map(|p| p.name.as_str()).collect();
    for p in parts.iter().filter(|p| !p.facade) {
        let Some(rec) = lane.recorded(&p.name) else { continue };
        for w in rec.argv.windows(2) {
            if w[0] == "--extern"
                && let Some((n, _)) = w[1].split_once('=')
                && !names.contains(n.trim_start_matches("noprelude:"))
            {
                let better = externs.get(n).is_none_or(|have| !have.ends_with(".rmeta") && w[1].ends_with(".rmeta"));
                if better {
                    externs.insert(n.to_string(), w[1].clone());
                }
            }
        }
        if base.is_none() {
            base = Some(rec);
        }
    }
    let from_facade = base.is_none();
    if from_facade {
        let facade = parts.iter().find(|p| p.facade)?;
        base = lane.recorded(&facade.name).or_else(|| lane.recorded_bin(&facade.name));
        for w in base.as_ref()?.argv.windows(2) {
            if w[0] == "--extern"
                && let Some((n, _)) = w[1].split_once('=')
                && !names.contains(n.trim_start_matches("noprelude:"))
            {
                let better = externs.get(n).is_none_or(|have| !have.ends_with(".rmeta") && w[1].ends_with(".rmeta"));
                if better {
                    externs.insert(n.to_string(), w[1].clone());
                }
            }
        }
    }
    let mut order: Vec<String> = vec![name.to_string()];
    let mut at = 0;
    while at < order.len() {
        if let Some(part) = parts.iter().find(|p| p.name == order[at]) {
            for d in &part.deps {
                if !order.contains(d) {
                    order.push(d.clone());
                }
            }
        }
        at += 1;
    }
    let mut chosen: BTreeMap<String, String> = BTreeMap::new();
    for g in &order {
        let Ok(text) = std::fs::read_to_string(split_dir.join(g).join("argv.txt")) else { continue };
        let lines: Vec<&str> = text.lines().collect();
        for w in lines.windows(2) {
            if w[0] == "--extern"
                && let Some((n, _)) = w[1].split_once('=')
                && !names.contains(n.trim_start_matches("noprelude:"))
            {
                chosen.entry(n.to_string()).or_insert_with(|| w[1].to_string());
            }
        }
    }
    for (n, v) in chosen {
        externs.insert(n, v);
    }
    let mut rec = base?;
    if let Ok(text) = std::fs::read_to_string(split_dir.join(name).join("argv.txt")) {
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        if lines.iter().any(|a| a == "--crate-name") {
            rec.argv = lines;
            return Some(rec);
        }
    }
    if from_facade
        && let Some(pkg) = split_dir.file_name()
        && let Some(hot) = split_dir.parent().and_then(Path::parent)
    {
        let build = hot.join("target").join("debug").join("build");
        let dir = [pkg.to_string_lossy().replace('_', "-"), pkg.to_string_lossy().into_owned()]
            .into_iter()
            .map(|n| build.join(n))
            .find(|d| d.is_dir())
            .unwrap_or(build);
        if let Ok(mut f) = FACADE_OUT.lock() {
            *f = Some(dir);
        }
    }
    let old_name = rec.argv.windows(2).find(|w| w[0] == "--crate-name").map(|w| w[1].clone())?;
    let mut argv = Vec::new();
    let mut i = 0;
    while i < rec.argv.len() {
        let a = rec.argv[i].as_str();
        let next = rec.argv.get(i + 1).map(String::as_str).unwrap_or("");
        match a {
            "--extern" => {
                i += 2;
                continue;
            }
            "--crate-name" => {
                argv.extend([a.to_string(), name.to_string()]);
                i += 2;
                continue;
            }
            "--crate-type" if from_facade => {
                argv.extend([a.to_string(), "rlib".to_string()]);
                i += 2;
                continue;
            }
            "-C" if next.starts_with("metadata=") || next.starts_with("extra-filename=") => {
                i += 2;
                continue;
            }
            _ => {}
        }
        if a.ends_with(".rs") && a.contains(&format!("/{old_name}/")) {
            argv.push(split_dir.join(name).join("lib.rs").to_string_lossy().into_owned());
        } else if a.ends_with(".rs") {
            argv.push(split_dir.join(name).join("lib.rs").to_string_lossy().into_owned());
        } else {
            argv.push(a.to_string());
        }
        i += 1;
    }
    for e in externs.values() {
        argv.extend(["--extern".into(), e.clone()]);
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(name, &mut h);
    argv.extend(["-C".into(), format!("metadata={:016x}", std::hash::Hasher::finish(&h))]);
    rec.argv = argv;
    Some(rec)
}

/// A hash of what others are compiled against: the metadata when the crate left some apart, the
/// library otherwise
/// The files a crate of the split has inside it besides its code, `include_str!` and the like, from the dependency file
/// rustc wrote beside `rlib`
fn embedded(rlib: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(depfile(rlib)).unwrap_or_default();
    // rustc gives every file a line of its own with nothing after the colon
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_suffix(':'))
        .map(|l| PathBuf::from(l.replace("\\ ", " ")))
        .filter(|p| p.extension().is_none_or(|x| x != "rs"))
        .collect()
}

/// `libname-huss.rlib` has its dependency file in `name-huss.d`
fn depfile(rlib: &Path) -> PathBuf {
    let stem = rlib.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    rlib.with_file_name(format!("{}.d", stem.strip_prefix("lib").unwrap_or(&stem)))
}

/// What has to stay the same for a compiled crate to be used again: `key` for its code and arguments, and what rustc read
/// besides them, the embedded files and the environment variables. `None` without the dependency file
fn stamp_of(key: u64, rlib: &Path) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let text = std::fs::read_to_string(depfile(rlib)).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for name in text.lines().filter_map(|l| l.strip_prefix("# env-dep:")) {
        let name = name.split_once('=').map_or(name, |(n, _)| n);
        (name, std::env::var_os(name)).hash(&mut h);
    }
    let mut dirs = BTreeSet::new();
    for p in embedded(rlib) {
        p.hash(&mut h);
        std::fs::read(&p).ok().hash(&mut h);
        dirs.extend(p.ancestors().skip(1).take(2).map(Path::to_path_buf));
    }
    // a macro that embeds a directory, one level of folders deep, has to run again when a file is added to it
    for dir in dirs {
        let mut names: Vec<_> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
        names.retain(|n| !n.to_string_lossy().ends_with(".rs"));
        names.sort();
        names.hash(&mut h);
    }
    Some(format!("{key} {}", h.finish()))
}

fn product_hash(rlib: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let meta = rlib.with_extension("rmeta");
    let bytes = std::fs::read(if meta.is_file() { &meta } else { rlib }).unwrap_or_default();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::is_missing_method;

    fn error(code: &str, help: &str) -> String {
        serde_json::json!({ "level": "error", "message": "m", "code": { "code": code }, "children": [{ "message": help, "spans": [] }] }).to_string()
    }

    #[test]
    fn a_missing_method_is_a_mistake_unless_the_cut_lost_a_trait() {
        assert!(is_missing_method(&error("E0599", ""), "app__"));
        assert!(is_missing_method(&error("E0599", "trait `StreamExt` is implemented but not in scope: use futures::StreamExt;"), "app__"));
        assert!(!is_missing_method(&error("E0599", "trait `Local` is implemented but not in scope: use crate::a::Local;"), "app__"));
        assert!(!is_missing_method(&error("E0599", "trait `Local` is implemented but not in scope: use app__a::Local;"), "app__"));
        assert!(!is_missing_method(&error("E0432", ""), "app__"));
    }
}
