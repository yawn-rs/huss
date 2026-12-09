use crate::cargo::{KillGroup, Parsed};
use crate::elf::{
    HostSymbol, ar_objects, elf_exports, elf_lookup, elf_names, elf_unshare, fast_linker,
};
use crate::replay::{self, Recorded};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One native build at a time: they share the incremental directories
pub static NATIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug)]
pub enum SideError {
    /// This edit can't be a side module (it needs the app rebuilt)
    Fallback(String),
    /// The build failed; the diagnostics went to the caller
    Failed,
}

/// The shared libraries built for a running program, and what is needed to link them
#[derive(Default)]
pub struct Native {
    version: u64,
    list: Vec<(String, PathBuf)>,
    app_exe: Option<PathBuf>,
    app_statics: Option<((std::time::SystemTime, u64), Option<BTreeSet<String>>)>,
    host: Option<HostInfo>,
}

/// What is known of the running program's symbols, until it is rebuilt
struct HostInfo {
    index: std::sync::Arc<std::sync::Mutex<Option<Option<crate::elf::SymIndex>>>>,
    stamp: (std::time::SystemTime, u64),
    exports: BTreeSet<String>,
    anchor: Option<(String, u64)>,
    looked: std::collections::BTreeMap<String, Option<HostSymbol>>,
}

impl Native {
    pub fn new() -> Self {
        Native::default()
    }

    /// Reads what the executable offers now, so that the first swap does not
    pub fn prewarm(&mut self) {
        let none = BTreeSet::new();
        self.app_statics();
        let _ = self.stubs(Path::new("."), &none, &none);
        if let Some(host) = &self.host {
            while host.index.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    /// The executable the libraries of a swap resolve against
    pub fn set_app_exe(&mut self, exe: &Path) {
        self.app_exe = Some(exe.to_path_buf());
        self.app_statics = None;
        self.host = None;
    }

    /// The program was rebuilt: the libraries loaded into the old one are gone with it
    pub fn reset(&mut self, dev_dir: &Path) {
        let _ = std::fs::remove_dir_all(dev_dir.join("native"));
        let _ = std::fs::create_dir_all(dev_dir);
        let _ = std::fs::write(dev_dir.join("native.json"), "[]");
        self.list.clear();
    }

    /// The program keeps some symbols to itself (hidden ones, which are the C code of a library and
    /// what a crate refers to across its own objects): a library that refers to them is given
    /// stubs that find them in the program: a jump for a function, a copy for a constant
    fn stubs(
        &mut self,
        dir: &Path,
        defined: &BTreeSet<String>,
        undefined: &BTreeSet<String>,
    ) -> Result<Option<PathBuf>, String> {
        let Some(exe) = self.app_exe.clone() else { return Ok(None) };
        let Ok(meta) = std::fs::metadata(&exe) else { return Ok(None) };
        let stamp = (meta.modified().map_err(|e| e.to_string())?, meta.len());
        if self.host.as_ref().is_none_or(|h| h.stamp != stamp) {
            let Some((exports, anchor)) = elf_exports(&exe) else { return Ok(None) };
            let index = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (slot, path) = (index.clone(), exe.clone());
            std::thread::spawn(move || {
                let built = crate::elf::SymIndex::build(&path);
                if let Ok(mut g) = slot.lock() {
                    *g = Some(built);
                }
            });
            self.host = Some(HostInfo { index, stamp, exports, anchor, looked: Default::default() });
        }
        let host = self.host.as_mut().expect("set above");
        let missing: BTreeSet<String> = undefined
            .iter()
            .filter(|n| !defined.contains(*n) && !host.exports.contains(*n) && !host.looked.contains_key(*n))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let found = loop {
                let mut guard = host.index.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(Some(index)) => break index.lookup(&missing).unwrap_or_default(),
                    Some(None) => break elf_lookup(&exe, &missing).unwrap_or_default(),
                    None => {
                        drop(guard);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            };
            for n in missing {
                let symbol = found.get(&n).cloned();
                host.looked.insert(n, symbol);
            }
        }
        let needed: Vec<(&String, &HostSymbol)> = undefined
            .iter()
            .filter(|n| !defined.contains(*n))
            .filter_map(|n| host.looked.get(n).and_then(|s| s.as_ref()).map(|s| (n, s)))
            .collect();
        if needed.is_empty() {
            return Ok(None);
        }
        let mut asm = String::new();
        for (name, symbol) in needed {
            if symbol.variable {
                return Err(format!("the library needs {name}, a variable the program keeps to itself"));
            }
            if symbol.func {
                let Some((anchor, at)) = &host.anchor else {
                    return Err(format!("the library needs {name}, and the program exports nothing to find it by"));
                };
                let delta = symbol.value as i64 - *at as i64;
                asm.push_str(&format!(
                    ".text\n.globl {name}\n.hidden {name}\n.type {name},@function\n{name}:\n    movq {anchor}@GOTPCREL(%rip), %r11\n    movabsq ${delta}, %r10\n    leaq (%r11,%r10), %r11\n    jmp *%r11\n.size {name}, .-{name}\n"
                ));
            } else {
                if symbol.bytes.is_empty() {
                    return Err(format!("the library needs {name}, whose contents are not known"));
                }
                let bytes: Vec<String> = symbol.bytes.iter().map(|b| b.to_string()).collect();
                asm.push_str(&format!(
                    ".section .rodata.huss,\"a\",@progbits\n.balign 16\n.globl {name}\n.hidden {name}\n.type {name},@object\n.size {name}, {}\n{name}:\n    .byte {}\n",
                    symbol.bytes.len(),
                    bytes.join(",")
                ));
            }
        }
        let source = dir.join("stubs.s");
        let object = dir.join("stubs.o");
        std::fs::write(&source, asm).map_err(|e| e.to_string())?;
        let out = Command::new("cc")
            .arg("-c")
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(Some(object))
    }

    /// The mirrored statics the running server defines, so a static that is new since its build stays
    /// in the route library that introduces it. `None` when the server cannot be read
    fn app_statics(&mut self) -> Option<BTreeSet<String>> {
        let exe = self.app_exe.clone()?;
        let meta = std::fs::metadata(&exe).ok()?;
        let stamp = (meta.modified().ok()?, meta.len());
        if let Some((seen, set)) = &self.app_statics
            && *seen == stamp
        {
            return set.clone();
        }
        let set = elf_names(&exe, "__yawn_s_");
        self.app_statics = Some((stamp, set.clone()));
        set
    }

    /// The library of one or more libraries: the objects of those flagged `false` go in whole, those
    /// of the others only as far as something needs them
    pub fn link_parts(
        &mut self,
        key: &str,
        parts: &[(PathBuf, bool)],
        dev_dir: &Path,
    ) -> Result<(), SideError> {
        let fallback = |why: &str| SideError::Fallback(why.to_string());
        let work = dev_dir.join("native");
        let tmp = work.join(format!("{key}.objects"));
        let t_all = std::time::Instant::now();
        let known = self.app_statics();
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_split::profile::push(format!("SIDE-PROF {key} app_statics {:?}", t_all.elapsed()));
        }
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| fallback(&e.to_string()))?;
        let mut objects = Vec::new();
        let mut lazy = Vec::new();
        let mut defined: BTreeSet<String> = BTreeSet::new();
        let mut undefined: BTreeSet<String> = BTreeSet::new();
        for (n, (rlib, lazily)) in parts.iter().enumerate() {
            let members: Vec<(String, Vec<u8>)> = if rlib.is_dir() {
                let mut found = Vec::new();
                for e in std::fs::read_dir(rlib).map_err(|e| fallback(&e.to_string()))?.flatten() {
                    let path = e.path();
                    if path.extension().is_some_and(|x| x == "o") {
                        let data = std::fs::read(&path).map_err(|e| fallback(&e.to_string()))?;
                        found.push((e.file_name().to_string_lossy().into_owned(), data));
                    }
                }
                found
            } else {
                let data = std::fs::read(rlib).map_err(|e| fallback(&e.to_string()))?;
                ar_objects(&data).into_iter().map(|(n, b)| (n.to_string(), b.to_vec())).collect()
            };
            for (i, (name, body)) in members.iter().enumerate() {
                let path = tmp.join(format!("{n}-{i}-{}", name.replace('/', "_")));
                let (body, scan) = elf_unshare(body, known.as_ref()).map_err(|e| fallback(&e))?;
                defined.extend(scan.defined);
                undefined.extend(scan.undefined);
                std::fs::write(&path, body).map_err(|e| fallback(&e.to_string()))?;
                if *lazily { lazy.push(path) } else { objects.push(path) }
            }
        }
        if objects.is_empty() {
            return Err(fallback("the route library has no object code"));
        }
        let t_stubs = std::time::Instant::now();
        if let Some(stubs) = self.stubs(&tmp, &defined, &undefined).map_err(|e| fallback(&e))? {
            objects.push(stubs);
        }
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_split::profile::push(format!("SIDE-PROF {key} before-link {:?} (stubs {:?})", t_all.elapsed(), t_stubs.elapsed()));
        }
        self.version += 1;
        let out = work.join(format!("{}.{}.so", key, self.version));
        let t = std::time::Instant::now();
        let link = |fast: Option<&str>| {
            let mut cc = Command::new("cc");
            if cfg!(target_os = "macos") {
                cc.args(["-dynamiclib", "-undefined", "dynamic_lookup", "-o"]);
            } else {
                cc.args(["-shared", "-Wl,-Bsymbolic"]);
                if let Some(ld) = fast {
                    cc.arg(format!("-fuse-ld={ld}"));
                }
                cc.arg("-o");
            }
            cc.arg(&out).args(&objects);
            match fast {
                Some(_) if !lazy.is_empty() => {
                    cc.arg("-Wl,--start-lib").args(&lazy).arg("-Wl,--end-lib");
                }
                _ => {
                    cc.args(&lazy);
                }
            }
            cc.output()
        };
        let fast = if cfg!(target_os = "macos") { None } else { fast_linker() };
        let mut linked = link(fast).map_err(|e| fallback(&e.to_string()))?;
        if fast.is_some() && !linked.status.success() {
            linked = link(None).map_err(|e| fallback(&e.to_string()))?;
        }
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_split::profile::push(format!("SIDE-PROF {} so-link {:?} ({})", key, t.elapsed(), fast.unwrap_or("cc")));
        }
        if std::env::var_os("HUSS_KEEP_OBJECTS").is_none() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        if !linked.status.success() {
            return Err(fallback(&String::from_utf8_lossy(&linked.stderr)));
        }
        self.list.retain(|(d, old)| {
            if d == key {
                let _ = std::fs::remove_file(old);
            }
            d != key
        });
        self.list.push((key.to_string(), out));
        let list: Vec<String> =
            self.list.iter().map(|(_, p)| p.to_string_lossy().into_owned()).collect();
        std::fs::write(
            dev_dir.join("native.json"),
            serde_json::to_string(&list).unwrap_or_default(),
        )
        .map_err(|e| fallback(&e.to_string()))
    }
}

/// [`native_rustc`](Self::native_rustc) with the outputs named: a crate that others are built
/// against also needs its metadata
pub fn rustc_emit(
    dev_dir: &Path,
    tmp: &str,
    dir: &str,
    rec: &Recorded,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
    emit: &str,
) -> Result<PathBuf, SideError> {
    let fallback = |why: &str| SideError::Fallback(why.to_string());
    if !cfg!(unix) {
        return Err(fallback("route libraries need a unix server"));
    }
    let work = dev_dir.join(tmp).join(dir);
    let incr = dev_dir.join("native-incr").join(dir);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| fallback(&e.to_string()))?;
    let argv = native_argv(rec, &work, &incr, emit);
    if let Some(f) = std::env::var_os("HUSS_DUMP_ARGV") {
        let _ = std::fs::write(format!("{}.{dir}", f.to_string_lossy()), argv.join("\n"));
    }
    let t = std::time::Instant::now();
    let ok = replay::run_recorded(&argv, &rec.env, &rec.cwd, kill, on)
        .map_err(|e| fallback(&e.to_string()))?;
    if std::env::var_os("YAWN_PROFILE").is_some() {
        huss_split::profile::push(format!("SIDE-PROF {} native-rustc {:?}", dir, t.elapsed()));
    }
    if !ok {
        return Err(SideError::Failed);
    }
    let has = |ext: &str| {
        std::fs::read_dir(&work).ok().and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == ext))
        })
    };
    // a program was asked for its objects only: the directory holds them
    has("rlib").or_else(|| has("o").map(|_| work.clone())).ok_or_else(|| fallback("rustc produced no library"))
}

pub fn native_argv(rec: &Recorded, out: &Path, incr: &Path, emit: &str) -> Vec<String> {
    let mut argv = Vec::new();
    let mut i = 0;
    while i < rec.argv.len() {
        let a = rec.argv[i].as_str();
        let next = rec.argv.get(i + 1).map(String::as_str).unwrap_or("");
        if a == "--emit" || a == "--out-dir" || (a == "-C" && next.starts_with("incremental=")) {
            i += 2;
            continue;
        }
        if a.starts_with("--emit=") || a.starts_with("-Cincremental=") {
            i += 1;
            continue;
        }
        if a == "-C" && next.starts_with("opt-level=") {
            argv.extend(["-C".into(), "opt-level=0".into()]);
            i += 2;
            continue;
        }
        argv.push(rec.argv[i].clone());
        i += 1;
    }
    argv.extend([emit.into(), "--out-dir".into(), out.to_string_lossy().into_owned()]);
    argv.extend(["-C".into(), format!("incremental={}", incr.display())]);
    if emit == "--emit=metadata" {
        argv.extend(["-Z".into(), "always-encode-mir=yes".into()]);
    }
    if nightly() {
        argv.extend(["-Z".into(), "share-generics=n".into()]);
    }
    argv
}

/// Whether the compiler takes `-Z` flags: a nightly one, or a stable one told to
pub fn nightly() -> bool {
    static NIGHTLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NIGHTLY.get_or_init(|| {
        if std::env::var_os("RUSTC_BOOTSTRAP").is_some() {
            return true;
        }
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        std::process::Command::new(rustc)
            .arg("-vV")
            .output()
            .map(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                text.contains("-nightly") || text.contains("-dev")
            })
            .unwrap_or(false)
    })
}
