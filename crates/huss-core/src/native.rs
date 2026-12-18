use crate::cargo::{KillGroup, Parsed};
use crate::elf::{
    HostSymbol, ar_objects, elf_dynsym_undef, elf_exports, elf_hide_defined, elf_lookup, elf_names,
    elf_unshare, elf_unshare_for_gc, fast_linker,
};
use crate::replay::{self, Recorded};
use std::collections::{BTreeSet, HashMap};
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
    rlibs: Option<Vec<PathBuf>>,
    host_sys_imports: Option<BTreeSet<String>>,
    dep_index: Option<std::sync::Arc<std::sync::Mutex<Option<DepIndex>>>>,
    dep_cache: HashMap<(PathBuf, usize), CachedDep>,
    key_deps: HashMap<String, Vec<(PathBuf, usize)>>,
    key_extra_undef: HashMap<String, BTreeSet<String>>,
    /// Dynamic symbols exported by previously linked `.so` libraries (loaded with RTLD_GLOBAL)
    loaded_exports: HashMap<String, BTreeSet<String>>,
}

struct CachedDep {
    bytes: Vec<u8>,
    unshareable_names: BTreeSet<String>,
    unsafe_ifunc_refs: BTreeSet<String>,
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
        let _ = self.stubs(Path::new("."), &none, &none, &none);
        if let Some(host) = &self.host {
            while host
                .index
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    /// The executable the libraries of a swap resolve against
    pub fn set_app_exe(&mut self, exe: &Path) {
        self.app_exe = Some(exe.to_path_buf());
        self.app_statics = None;
        self.host = None;
        self.rlibs = None;
        self.host_sys_imports = None;
        self.dep_cache.clear();
        self.key_deps.clear();
        self.key_extra_undef.clear();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        self.dep_index = Some(slot.clone());
        let path = exe.to_path_buf();
        std::thread::spawn(move || {
            let built = build_dep_index(&path);
            if let Ok(mut g) = slot.lock() {
                *g = Some(built);
            }
        });
    }

    /// The program was rebuilt: the libraries loaded into the old one are gone with it
    pub fn reset(&mut self, dev_dir: &Path) {
        if std::env::var_os("HUSS_KEEP_OBJECTS").is_some() {
            let kept = dev_dir.join("native.kept");
            let _ = std::fs::remove_dir_all(&kept);
            let _ = std::fs::rename(dev_dir.join("native"), &kept);
        } else {
            let _ = std::fs::remove_dir_all(dev_dir.join("native"));
        }
        let _ = std::fs::create_dir_all(dev_dir);
        let _ = std::fs::write(dev_dir.join("native.json"), "[]");
        self.list.clear();
        self.loaded_exports.clear();
    }

    /// The program keeps some symbols to itself (hidden ones, which are the C code of a library and
    /// what a crate refers to across its own objects): a library that refers to them is given
    /// stubs that find them in the program: a jump for a function, a copy for a constant
    fn stubs(
        &mut self,
        dir: &Path,
        defined: &BTreeSet<String>,
        undefined: &BTreeSet<String>,
        unsafe_ifunc_refs: &BTreeSet<String>,
    ) -> Result<Option<PathBuf>, String> {
        let Some(exe) = self.app_exe.clone() else {
            return Ok(None);
        };
        let Ok(meta) = std::fs::metadata(&exe) else {
            return Ok(None);
        };
        let stamp = (meta.modified().map_err(|e| e.to_string())?, meta.len());
        if self.host.as_ref().is_none_or(|h| h.stamp != stamp) {
            let Some((exports, anchor)) = elf_exports(&exe) else {
                return Ok(None);
            };
            let index = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (slot, path) = (index.clone(), exe.clone());
            std::thread::spawn(move || {
                let built = crate::elf::SymIndex::build(&path);
                if let Ok(mut g) = slot.lock() {
                    *g = Some(built);
                }
            });
            self.host = Some(HostInfo {
                index,
                stamp,
                exports,
                anchor,
                looked: Default::default(),
            });
        }
        let host = self.host.as_mut().expect("set above");
        let missing: BTreeSet<String> = undefined
            .iter()
            .filter(|n| {
                !defined.contains(*n) && !host.exports.contains(*n) && !host.looked.contains_key(*n)
            })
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
                if cfg!(all(
                    target_os = "linux",
                    target_arch = "x86_64",
                    target_env = "gnu"
                )) && !symbol.tls
                    && !unsafe_ifunc_refs.contains(name)
                    && let Some((anchor, at)) = &host.anchor
                {
                    let delta = symbol.value as i64 - *at as i64;
                    asm.push_str(&format!(
                        ".text\n.globl {name}\n.hidden {name}\n.type {name},@gnu_indirect_function\n{name}:\n    movq {anchor}@GOTPCREL(%rip), %rax\n    movabsq ${delta}, %rcx\n    addq %rcx, %rax\n    ret\n.size {name}, .-{name}\n"
                    ));
                    continue;
                }
                return Err(format!(
                    "the library needs {name}, a variable the program keeps to itself"
                ));
            }
            if symbol.func {
                let Some((anchor, at)) = &host.anchor else {
                    return Err(format!(
                        "the library needs {name}, and the program exports nothing to find it by"
                    ));
                };
                let delta = symbol.value as i64 - *at as i64;
                asm.push_str(&format!(
                    ".text\n.globl {name}\n.hidden {name}\n.type {name},@function\n{name}:\n    movq {anchor}@GOTPCREL(%rip), %r11\n    movabsq ${delta}, %r10\n    leaq (%r11,%r10), %r11\n    jmp *%r11\n.size {name}, .-{name}\n"
                ));
            } else if symbol.size == 0 {
                asm.push_str(&format!(
                    ".section .rodata.huss,\"a\",@progbits\n.balign 16\n.globl {name}\n.hidden {name}\n.type {name},@object\n.size {name}, 0\n{name}:\n"
                ));
            } else {
                if symbol.bytes.is_empty() {
                    return Err(format!(
                        "the library needs {name}, whose contents are not known"
                    ));
                }
                let bytes: Vec<String> = symbol.bytes.iter().map(|b| b.to_string()).collect();
                asm.push_str(&format!(
                    ".section .rodata.huss,\"a\",@progbits\n.balign 16\n.globl {name}\n.hidden {name}\n.type {name},@object\n.size {name}, {}\n{name}:\n    .byte {}\n",
                    symbol.bytes.len(),
                    bytes.join(",")
                ));
            }
        }
        asm.push_str(".section .note.GNU-stack,\"\",@progbits\n");
        let source = dir.join("stubs.s");
        let object = dir.join("stubs.o");
        std::fs::write(&source, asm).map_err(|e| e.to_string())?;
        let assembled = if !cfg!(target_os = "macos") {
            Command::new("as")
                .arg(&source)
                .arg("-o")
                .arg(&object)
                .output()
                .ok()
                .filter(|o| o.status.success())
        } else {
            None
        };
        if assembled.is_none() {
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
        }
        Ok(Some(object))
    }

    fn unresolved_dep(
        &self,
        key: &str,
        defined: &BTreeSet<String>,
        undefined: &BTreeSet<String>,
        host_sys_imports: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let Some(host) = &self.host else {
            return BTreeSet::new();
        };
        undefined
            .iter()
            .filter(|n| {
                !defined.contains(*n)
                    && !host.exports.contains(*n)
                    && !host_sys_imports.contains(*n)
                    && !matches!(host.looked.get(*n), Some(Some(_)))
                    && !self
                        .loaded_exports
                        .iter()
                        .any(|(k, exps)| k != key && exps.contains(*n))
            })
            .cloned()
            .collect()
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
        let mut unsafe_ifunc_refs: BTreeSet<String> = BTreeSet::new();
        let app_stamp = self
            .app_exe
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        let unshared_root = dev_dir.join("native-unshared");
        for (n, (rlib, lazily)) in parts.iter().enumerate() {
            if rlib.is_dir() {
                let mut files: Vec<(PathBuf, String, (std::time::SystemTime, u64))> = Vec::new();
                for e in std::fs::read_dir(rlib)
                    .map_err(|e| fallback(&e.to_string()))?
                    .flatten()
                {
                    let path = e.path();
                    if path.extension().is_some_and(|x| x == "o")
                        && let Ok(m) = e.metadata()
                        && let Ok(mt) = m.modified()
                    {
                        files.push((
                            path,
                            e.file_name().to_string_lossy().into_owned(),
                            (mt, m.len()),
                        ));
                    }
                }
                let dir_tag = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    rlib.hash(&mut h);
                    format!("{:016x}", h.finish())
                };
                let cache_dir = unshared_root.join(&dir_tag);
                let mut to_process: Vec<(PathBuf, PathBuf, (std::time::SystemTime, u64))> =
                    Vec::new();
                {
                    let guard = unshared_obj_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    for (src, name, stamp) in files {
                        let dst = cache_dir.join(name.replace('/', "_"));
                        if let Some((st, app_st, scan)) = guard.get(&src)
                            && *st == stamp
                            && *app_st == app_stamp
                            && dst.is_file()
                        {
                            defined.extend(scan.defined.iter().cloned());
                            undefined.extend(scan.undefined.iter().cloned());
                            unsafe_ifunc_refs.extend(scan.unsafe_ifunc_refs.iter().cloned());
                            if *lazily {
                                lazy.push(dst)
                            } else {
                                objects.push(dst)
                            }
                        } else {
                            to_process.push((src, dst, stamp));
                        }
                    }
                }
                if !to_process.is_empty() {
                    std::fs::create_dir_all(&cache_dir).map_err(|e| fallback(&e.to_string()))?;
                    let workers = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(1)
                        .min(to_process.len());
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let results: std::sync::Mutex<
                        Vec<(
                            PathBuf,
                            PathBuf,
                            (std::time::SystemTime, u64),
                            crate::elf::Scan,
                        )>,
                    > = std::sync::Mutex::new(Vec::with_capacity(to_process.len()));
                    let first_err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
                    let known_ref = known.as_ref();
                    std::thread::scope(|scope| {
                        for _ in 0..workers {
                            scope.spawn(|| {
                                let mut local = Vec::new();
                                loop {
                                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    let Some((src, dst, stamp)) = to_process.get(i) else {
                                        break;
                                    };
                                    let data = match std::fs::read(src) {
                                        Ok(d) => d,
                                        Err(e) => {
                                            let mut g =
                                                first_err.lock().unwrap_or_else(|x| x.into_inner());
                                            if g.is_none() {
                                                *g = Some(e.to_string());
                                            }
                                            return;
                                        }
                                    };
                                    let (body, scan) = match elf_unshare(&data, known_ref) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            let mut g =
                                                first_err.lock().unwrap_or_else(|x| x.into_inner());
                                            if g.is_none() {
                                                *g = Some(e);
                                            }
                                            return;
                                        }
                                    };
                                    if let Err(e) = std::fs::write(dst, body) {
                                        let mut g =
                                            first_err.lock().unwrap_or_else(|x| x.into_inner());
                                        if g.is_none() {
                                            *g = Some(e.to_string());
                                        }
                                        return;
                                    }
                                    local.push((src.clone(), dst.clone(), *stamp, scan));
                                }
                                results
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .extend(local);
                            });
                        }
                    });
                    if let Some(e) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                        return Err(fallback(&e));
                    }
                    let mut guard = unshared_obj_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    for (src, dst, stamp, scan) in
                        results.into_inner().unwrap_or_else(|e| e.into_inner())
                    {
                        defined.extend(scan.defined.iter().cloned());
                        undefined.extend(scan.undefined.iter().cloned());
                        unsafe_ifunc_refs.extend(scan.unsafe_ifunc_refs.iter().cloned());
                        if *lazily {
                            lazy.push(dst.clone())
                        } else {
                            objects.push(dst.clone())
                        }
                        guard.insert(src, (stamp, app_stamp, scan));
                    }
                }
                continue;
            }
            let data = std::fs::read(rlib).map_err(|e| fallback(&e.to_string()))?;
            let members: Vec<(String, &[u8])> = ar_objects(&data)
                .into_iter()
                .map(|(name, b)| (name.to_string(), b))
                .collect();
            if members.is_empty() {
                continue;
            }
            let workers = std::thread::available_parallelism()
                .map(|w| w.get())
                .unwrap_or(1)
                .min(members.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let results: std::sync::Mutex<Vec<(usize, PathBuf, crate::elf::Scan)>> =
                std::sync::Mutex::new(Vec::with_capacity(members.len()));
            let first_err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
            let known_ref = known.as_ref();
            let tmp_ref = &tmp;
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some((name, body)) = members.get(i) else {
                                break;
                            };
                            let path = tmp_ref.join(format!("{n}-{i}-{}", name.replace('/', "_")));
                            let (unshared, scan) = match elf_unshare(body, known_ref) {
                                Ok(v) => v,
                                Err(e) => {
                                    let mut g = first_err.lock().unwrap_or_else(|x| x.into_inner());
                                    if g.is_none() {
                                        *g = Some(e);
                                    }
                                    return;
                                }
                            };
                            if let Err(e) = std::fs::write(&path, unshared) {
                                let mut g = first_err.lock().unwrap_or_else(|x| x.into_inner());
                                if g.is_none() {
                                    *g = Some(e.to_string());
                                }
                                return;
                            }
                            local.push((i, path, scan));
                        }
                        results
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend(local);
                    });
                }
            });
            if let Some(e) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                return Err(fallback(&e));
            }
            let mut done = results.into_inner().unwrap_or_else(|e| e.into_inner());
            done.sort_by_key(|(i, _, _)| *i);
            for (_, path, scan) in done {
                defined.extend(scan.defined);
                undefined.extend(scan.undefined);
                unsafe_ifunc_refs.extend(scan.unsafe_ifunc_refs);
                if *lazily {
                    lazy.push(path)
                } else {
                    objects.push(path)
                }
            }
        }
        if objects.is_empty() {
            return Err(fallback("the route library has no object code"));
        }
        let mut pulled_objs: BTreeSet<(PathBuf, usize)> = BTreeSet::new();
        let mut unresolvable: BTreeSet<String> = BTreeSet::new();
        let mut forbidden_locals: BTreeSet<String> = BTreeSet::new();
        let mut extra_idx = 0usize;
        if let Some(prev) = self.key_deps.get(key) {
            for dep_key in prev {
                if let Some(cached) = self.dep_cache.get(dep_key) {
                    extra_idx += 1;
                    let obj = tmp.join(format!("dep-{}-{:x}.o", extra_idx, dep_key.1));
                    if std::fs::write(&obj, &cached.bytes).is_ok() {
                        objects.push(obj);
                        pulled_objs.insert(dep_key.clone());
                        forbidden_locals.extend(cached.unshareable_names.iter().cloned());
                        unsafe_ifunc_refs.extend(cached.unsafe_ifunc_refs.iter().cloned());
                    }
                }
            }
        }
        if let Some(prev_undef) = self.key_extra_undef.get(key) {
            undefined.extend(prev_undef.iter().cloned());
        }
        let t_stubs = std::time::Instant::now();
        let mut stubs_obj = self
            .stubs(&tmp, &defined, &undefined, &unsafe_ifunc_refs)
            .map_err(|e| fallback(&e))?;
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_split::profile::push(format!(
                "SIDE-PROF {key} before-link {:?} (stubs {:?})",
                t_all.elapsed(),
                t_stubs.elapsed()
            ));
        }
        self.version += 1;
        let out = work.join(format!("{}.{}.so", key, self.version));
        let t = std::time::Instant::now();
        let fast = if cfg!(target_os = "macos") {
            None
        } else {
            fast_linker()
        };
        let run_link = |objs: &[PathBuf], laz: &[PathBuf], stubs: Option<&PathBuf>| {
            let link = |ld: Option<&str>| {
                if ld == Some("mold") && !cfg!(target_os = "macos") {
                    let mut m = Command::new("mold");
                    m.args(["-shared", "-Bsymbolic", "--gc-sections"]);
                    if std::env::var_os("HUSS_EMIT_RELOCS").is_some() {
                        m.arg("--emit-relocs");
                    }
                    m.arg("-o").arg(&out).args(objs);
                    if let Some(s) = stubs {
                        m.arg(s);
                    }
                    if !laz.is_empty() {
                        m.arg("--start-lib").args(laz).arg("--end-lib");
                    }
                    return m.output();
                }
                let mut cc = Command::new("cc");
                if cfg!(target_os = "macos") {
                    cc.args(["-dynamiclib", "-undefined", "dynamic_lookup", "-o"]);
                } else {
                    cc.args(["-shared", "-Wl,-Bsymbolic", "-Wl,--gc-sections"]);
                    if std::env::var_os("HUSS_EMIT_RELOCS").is_some() {
                        cc.arg("-Wl,--emit-relocs");
                    }
                    if let Some(ld) = ld {
                        cc.arg(format!("-fuse-ld={ld}"));
                    }
                    cc.arg("-o");
                }
                cc.arg(&out).args(objs);
                if let Some(s) = stubs {
                    cc.arg(s);
                }
                match ld {
                    Some(_) if !laz.is_empty() => {
                        cc.arg("-Wl,--start-lib").args(laz).arg("-Wl,--end-lib");
                    }
                    _ => {
                        cc.args(laz);
                    }
                }
                cc.output()
            };
            let mut linked = link(fast).map_err(|e| fallback(&e.to_string()))?;
            if fast.is_some() && !linked.status.success() {
                linked = link(None).map_err(|e| fallback(&e.to_string()))?;
            }
            if !linked.status.success() {
                return Err(fallback(&String::from_utf8_lossy(&linked.stderr)));
            }
            Ok(())
        };
        // Pre-pull any dead-stripped dependency symbols already visible before the first link
        // so we skip an entire mold pass on cold saves.
        let rlibs_and_sys = if !cfg!(target_os = "macos")
            && let Some(exe) = self.app_exe.clone()
        {
            let rlibs = self.rlibs.get_or_insert_with(|| native_rlibs(&exe)).clone();
            let host_sys_imports = self
                .host_sys_imports
                .get_or_insert_with(|| {
                    let mut imports = elf_dynsym_undef(&exe).unwrap_or_default();
                    // Provided by the ELF dynamic loader (`ld-linux`); a PIE executable uses
                    // initial-exec TLS and may not reference it in its own `.dynsym`, whereas
                    // `-fPIC` shared libraries using general-dynamic TLS always do.
                    imports.insert("__tls_get_addr".to_string());
                    imports.insert("___tls_get_addr".to_string());
                    imports
                })
                .clone();
            let pre_missing = self.unresolved_dep(key, &defined, &undefined, &host_sys_imports);
            if !pre_missing.is_empty() {
                let dep_idx_guard = self.dep_index.as_ref().and_then(|s| s.lock().ok());
                let dep_idx_ref = dep_idx_guard.as_ref().and_then(|g| g.as_ref());
                let extra = pull_native_dep_objects(
                    &pre_missing,
                    &rlibs,
                    dep_idx_ref,
                    self.host.as_mut(),
                    &exe,
                    &tmp,
                    known.as_ref(),
                    &mut pulled_objs,
                    &mut unresolvable,
                    &mut self.dep_cache,
                    &mut extra_idx,
                );
                drop(dep_idx_guard);
                if !extra.is_empty() {
                    let entry = self.key_deps.entry(key.to_string()).or_default();
                    for (dep_key, path, locals, bad_ifunc) in extra {
                        entry.push(dep_key);
                        objects.push(path);
                        forbidden_locals.extend(locals);
                        unsafe_ifunc_refs.extend(bad_ifunc);
                    }
                }
            }
            Some((exe, rlibs, host_sys_imports))
        } else {
            None
        };
        if let Err(e) = run_link(&objects, &lazy, stubs_obj.as_ref()) {
            if std::env::var_os("HUSS_KEEP_OBJECTS").is_none() {
                let _ = std::fs::remove_dir_all(&tmp);
            }
            return Err(e);
        }
        // If the linked .so still has undefined symbols (dead-stripped from the host binary),
        // pull their defining .o from dependency .rlib/.a with STB_WEAK+STV_HIDDEN so --gc-sections
        // keeps ONLY the actually referenced function(s) and discards the rest of the CGU.
        if let Some((exe, rlibs, host_sys_imports)) = rlibs_and_sys {
            loop {
                let Some(so_undef) = elf_dynsym_undef(&out) else {
                    break;
                };
                let need_host_check: BTreeSet<String> = so_undef
                    .iter()
                    .filter(|n| {
                        !undefined.contains(*n)
                            && !defined.contains(*n)
                            && !host_sys_imports.contains(*n)
                    })
                    .cloned()
                    .collect();
                let mut need_relink = false;
                if !need_host_check.is_empty() {
                    let check_copy = need_host_check.clone();
                    undefined.extend(need_host_check);
                    let next_stubs = self
                        .stubs(&tmp, &defined, &undefined, &unsafe_ifunc_refs)
                        .map_err(|e| fallback(&e))?;
                    let resolved_any = check_copy.iter().any(|n| {
                        self.host
                            .as_ref()
                            .is_some_and(|h| matches!(h.looked.get(n), Some(Some(_))))
                    });
                    if resolved_any {
                        let entry = self.key_extra_undef.entry(key.to_string()).or_default();
                        for n in &check_copy {
                            if self
                                .host
                                .as_ref()
                                .is_some_and(|h| matches!(h.looked.get(n), Some(Some(_))))
                            {
                                entry.insert(n.clone());
                            }
                        }
                        stubs_obj = next_stubs;
                        need_relink = true;
                    }
                }
                let missing_from_host: BTreeSet<String> = self
                    .unresolved_dep(key, &defined, &so_undef, &host_sys_imports)
                    .into_iter()
                    .filter(|n| !unresolvable.contains(n))
                    .collect();
                if !missing_from_host.is_empty() {
                    let dep_idx_guard = self.dep_index.as_ref().and_then(|s| s.lock().ok());
                    let dep_idx_ref = dep_idx_guard.as_ref().and_then(|g| g.as_ref());
                    let extra = pull_native_dep_objects(
                        &missing_from_host,
                        &rlibs,
                        dep_idx_ref,
                        self.host.as_mut(),
                        &exe,
                        &tmp,
                        known.as_ref(),
                        &mut pulled_objs,
                        &mut unresolvable,
                        &mut self.dep_cache,
                        &mut extra_idx,
                    );
                    drop(dep_idx_guard);
                    if !extra.is_empty() {
                        let entry = self.key_deps.entry(key.to_string()).or_default();
                        for (dep_key, path, locals, bad_ifunc) in extra {
                            entry.push(dep_key);
                            objects.push(path);
                            forbidden_locals.extend(locals);
                            unsafe_ifunc_refs.extend(bad_ifunc);
                        }
                        need_relink = true;
                    }
                }
                if !need_relink {
                    break;
                }
                if let Err(e) = run_link(&objects, &lazy, stubs_obj.as_ref()) {
                    if std::env::var_os("HUSS_KEEP_OBJECTS").is_none() {
                        let _ = std::fs::remove_dir_all(&tmp);
                    }
                    return Err(e);
                }
            }
            if !forbidden_locals.is_empty() {
                let leaked = match elf_names(&out, "") {
                    Some(defined_in_so) => forbidden_locals
                        .iter()
                        .find(|n| defined_in_so.contains(*n))
                        .map(|n| format!("pulled dependency object kept unshareable static `{n}`")),
                    None => Some(
                        "the library has no symbol table to check pulled statics against"
                            .to_string(),
                    ),
                };
                if let Some(why) = leaked {
                    let _ = std::fs::remove_file(&out);
                    if std::env::var_os("HUSS_KEEP_OBJECTS").is_none() {
                        let _ = std::fs::remove_dir_all(&tmp);
                    }
                    return Err(fallback(&why));
                }
            }
            if let Some(so_undef) = elf_dynsym_undef(&out) {
                let leftover = self.unresolved_dep(key, &defined, &so_undef, &host_sys_imports);
                if let Some(sym) = leftover.first() {
                    let _ = std::fs::remove_file(&out);
                    if std::env::var_os("HUSS_KEEP_OBJECTS").is_none() {
                        let _ = std::fs::remove_dir_all(&tmp);
                    }
                    return Err(fallback(&format!(
                        "the library still needs unresolved symbol `{sym}`"
                    )));
                }
            }
        }
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_split::profile::push(format!(
                "SIDE-PROF {} so-link {:?} ({})",
                key,
                t.elapsed(),
                fast.unwrap_or("cc")
            ));
        }
        if std::env::var_os("HUSS_KEEP_OBJECTS").is_none() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        self.list.retain(|(d, old)| {
            if d == key {
                let _ = std::fs::remove_file(old);
            }
            d != key
        });
        if let Some((exps, _)) = elf_exports(&out) {
            self.loaded_exports.insert(key.to_string(), exps);
        }
        self.list.push((key.to_string(), out));
        let list: Vec<String> = self
            .list
            .iter()
            .map(|(_, p)| p.to_string_lossy().into_owned())
            .collect();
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
            rd.flatten()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|x| x == ext))
        })
    };
    // a program was asked for its objects only: the directory holds them
    has("rlib")
        .or_else(|| has("o").map(|_| work.clone()))
        .ok_or_else(|| fallback("rustc produced no library"))
}

type UnsharedObjCache = std::sync::Mutex<
    std::collections::HashMap<
        PathBuf,
        (
            (std::time::SystemTime, u64),
            Option<(std::time::SystemTime, u64)>,
            crate::elf::Scan,
        ),
    >,
>;

fn unshared_obj_cache() -> &'static UnsharedObjCache {
    static CACHE: std::sync::OnceLock<UnsharedObjCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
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
    argv.extend([
        emit.into(),
        "--out-dir".into(),
        out.to_string_lossy().into_owned(),
    ]);
    argv.extend(["-C".into(), format!("incremental={}", incr.display())]);
    if emit == "--emit=metadata" {
        argv.extend(["-Z".into(), "always-encode-mir=yes".into()]);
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

/// Reads the GNU `ar` `"/"` symbol table of an archive (`.rlib` / `.a`) and invokes `visit(sym, offset)`
/// for each entry without reading the rest of the file. Returns the open `File` so callers can seek
/// directly to matched members.
fn read_ar_symtab(path: &Path, mut visit: impl FnMut(&str, usize)) -> Option<std::fs::File> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 68];
    if f.read_exact(&mut head).is_err() || &head[..8] != b"!<arch>\n" {
        return None;
    }
    let name = String::from_utf8_lossy(&head[8..24]);
    if !name.trim_end().starts_with('/') {
        return None;
    }
    let size: usize = String::from_utf8_lossy(&head[56..66])
        .trim()
        .parse()
        .unwrap_or(0);
    if size < 4 {
        return None;
    }
    let mut body = vec![0u8; size];
    f.read_exact(&mut body).ok()?;
    let count = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let names_start = 4 + count.saturating_mul(4);
    let strings = body.get(names_start..)?;
    for (i, sym) in strings.split(|&b| b == 0).take(count).enumerate() {
        if let Ok(s) = std::str::from_utf8(sym)
            && !s.is_empty()
        {
            let at = 4 + i * 4;
            if let Some(bytes) = body.get(at..at + 4) {
                let off = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
                visit(s, off);
            }
        }
    }
    Some(f)
}

fn read_ar_member_from(f: &mut std::fs::File, off: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    f.seek(SeekFrom::Start(off as u64)).ok()?;
    let mut mh = [0u8; 60];
    f.read_exact(&mut mh).ok()?;
    let msize: usize = String::from_utf8_lossy(&mh[48..58]).trim().parse().ok()?;
    let mut mbody = vec![0u8; msize];
    f.read_exact(&mut mbody).ok()?;
    Some(mbody)
}

/// Reads ONLY the GNU `ar` `"/"` symbol table from an `.rlib`/`.a` file and seeks directly to the
/// exact `.o` member(s) that define any symbol in `needed`.
fn ar_members_for_symbols(path: &Path, needed: &BTreeSet<String>) -> Vec<(usize, Vec<u8>)> {
    let mut offsets = BTreeSet::new();
    let Some(mut f) = read_ar_symtab(path, |s, off| {
        if needed.contains(s) {
            offsets.insert(off);
        }
    }) else {
        return Vec::new();
    };
    offsets
        .into_iter()
        .filter_map(|off| read_ar_member_from(&mut f, off).map(|body| (off, body)))
        .collect()
}

fn sysroot_libdir() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let out = Command::new("rustc")
            .args(["--print", "target-libdir"])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    })
    .as_ref()
}

fn native_rlibs(exe: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(profile_dir) = exe.parent() else {
        return out;
    };
    let is_archive = |p: &Path| p.extension().is_some_and(|x| x == "rlib" || x == "a");
    let deps = profile_dir.join("deps");
    if let Ok(rd) = std::fs::read_dir(&deps) {
        for e in rd.flatten() {
            let p = e.path();
            if is_archive(&p) {
                out.push(p);
            }
        }
    }
    let build = profile_dir.join("build");
    if let Ok(crates) = std::fs::read_dir(&build) {
        for krate in crates.flatten() {
            let Ok(hashes) = std::fs::read_dir(krate.path()) else {
                continue;
            };
            for hash in hashes.flatten() {
                let out_dir = hash.path().join("out");
                let Ok(files) = std::fs::read_dir(&out_dir) else {
                    continue;
                };
                for f in files.flatten() {
                    let p = f.path();
                    if is_archive(&p) {
                        out.push(p);
                    }
                }
            }
        }
    }
    if let Some(sysroot) = sysroot_libdir()
        && let Ok(rd) = std::fs::read_dir(sysroot)
    {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "rlib") {
                out.push(p);
            }
        }
    }
    out
}

/// Extracts the trailing crate name from a Rust v0 mangled symbol (e.g. `...Cs9Z3ErFZnRlg_7reqwest` -> `"reqwest"`).
fn v0_crate_hint(sym: &str) -> Option<&str> {
    if !sym.starts_with("_R") {
        return None;
    }
    let idx = sym.rfind("Cs")?;
    let rest = &sym[idx + 2..];
    let underscore = rest.find('_')?;
    let after = &rest[underscore + 1..];
    let digits_end = after.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 {
        return None;
    }
    let len: usize = after[..digits_end].parse().ok()?;
    let name = after.get(digits_end..digits_end + len)?;
    (!name.is_empty()).then_some(name)
}

fn rlib_matches_hints(path: &Path, hints: &BTreeSet<String>) -> bool {
    let Some(stem) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(rest) = stem.strip_prefix("lib") else {
        return false;
    };
    let crate_part = rest.split('-').next().unwrap_or(rest);
    hints.contains(crate_part) || rest.split('_').next().is_some_and(|p| hints.contains(p))
}

/// Pulls `.o` members from dependency `.rlib`s for Rust symbols that were dead-stripped
/// from the host executable (`--gc-sections`) so `dlopen` does not fail with `undefined symbol`.
/// Every defined symbol in a pulled `.o` is marked `STB_WEAK` + `STV_HIDDEN` so `-Wl,--gc-sections`
/// keeps ONLY the actually referenced function(s) and discards the rest of the CGU.
/// Indexes the GNU `ar` `"/"` symbol tables of all native `.rlib` and `.a` archives for `exe`
/// in a background thread at startup so even a cold first swap resolves dead-stripped dependency
/// symbols in O(1) without scanning hundreds of archive files.
fn build_dep_index(exe: &Path) -> DepIndex {
    let mut paths = Vec::new();
    let mut entries: Vec<(u64, u32, u32)> = Vec::new();
    for path in native_rlibs(exe) {
        let at = paths.len() as u32;
        let mut used = false;
        let _ = read_ar_symtab(&path, |s, off| {
            if let Ok(off) = u32::try_from(off) {
                entries.push((DepIndex::hash(s), at, off));
                used = true;
            }
        });
        if used {
            paths.push(path);
        }
    }
    entries.sort_by_key(|e| e.0);
    entries.dedup_by_key(|e| e.0);
    entries.shrink_to_fit();
    DepIndex { paths, entries }
}

struct DepIndex {
    paths: Vec<PathBuf>,
    entries: Vec<(u64, u32, u32)>,
}

impl DepIndex {
    fn hash(name: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        name.hash(&mut h);
        h.finish()
    }

    fn get(&self, name: &str) -> Option<(PathBuf, usize)> {
        let key = Self::hash(name);
        let i = self.entries.binary_search_by_key(&key, |e| e.0).ok()?;
        let (_, path, off) = self.entries[i];
        Some((self.paths.get(path as usize)?.clone(), off as usize))
    }
}

fn read_ar_member(path: &Path, off: usize) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    read_ar_member_from(&mut f, off)
}

fn host_defined_funcs(
    host: Option<&mut HostInfo>,
    exe: &Path,
    candidates: &BTreeSet<String>,
) -> BTreeSet<String> {
    let Some(host) = host else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    let mut to_lookup = BTreeSet::new();
    for name in candidates {
        if host.exports.contains(name) {
            out.insert(name.clone());
        } else if let Some(entry) = host.looked.get(name) {
            if entry
                .as_ref()
                .is_some_and(|s| s.func || s.tls || s.variable)
            {
                out.insert(name.clone());
            }
        } else {
            to_lookup.insert(name.clone());
        }
    }
    if !to_lookup.is_empty() {
        let found = loop {
            let mut guard = host.index.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(Some(index)) => break index.lookup(&to_lookup).unwrap_or_default(),
                Some(None) => break elf_lookup(exe, &to_lookup).unwrap_or_default(),
                None => {
                    drop(guard);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        };
        for name in to_lookup {
            let sym = found.get(&name).cloned();
            if sym.as_ref().is_some_and(|s| s.func || s.tls || s.variable) {
                out.insert(name.clone());
            }
            host.looked.insert(name, sym);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn pull_native_dep_objects(
    needed: &BTreeSet<String>,
    rlibs: &[PathBuf],
    dep_index: Option<&DepIndex>,
    mut host: Option<&mut HostInfo>,
    exe: &Path,
    tmp: &Path,
    known: Option<&BTreeSet<String>>,
    pulled_objs: &mut BTreeSet<(PathBuf, usize)>,
    unresolvable: &mut BTreeSet<String>,
    dep_cache: &mut HashMap<(PathBuf, usize), CachedDep>,
    idx: &mut usize,
) -> Vec<(
    (PathBuf, usize),
    PathBuf,
    BTreeSet<String>,
    BTreeSet<String>,
)> {
    let mut remaining = needed.clone();
    let mut added = Vec::new();
    if let Some(index) = dep_index {
        let mut targets: Vec<(PathBuf, usize)> = Vec::new();
        let mut seen_t: BTreeSet<(PathBuf, usize)> = BTreeSet::new();
        for sym in needed {
            if let Some(loc) = index.get(sym)
                && !pulled_objs.contains(&loc)
                && seen_t.insert(loc.clone())
            {
                targets.push(loc);
            }
        }
        let mut prepared: Vec<(
            (PathBuf, usize),
            Vec<u8>,
            BTreeSet<String>,
            BTreeSet<String>,
            BTreeSet<String>,
        )> = if targets.len() > 1 {
            std::thread::scope(|s| {
                let jobs: Vec<_> = targets
                    .iter()
                    .map(|dep_key| {
                        s.spawn(move || {
                            let body = read_ar_member(&dep_key.0, dep_key.1)?;
                            let (unshared, scan) = elf_unshare_for_gc(&body, known).ok()?;
                            Some((
                                dep_key.clone(),
                                unshared,
                                scan.defined,
                                scan.unshareable_names,
                                scan.unsafe_ifunc_refs,
                            ))
                        })
                    })
                    .collect();
                jobs.into_iter()
                    .filter_map(|j| j.join().ok().flatten())
                    .collect()
            })
        } else {
            targets
                .into_iter()
                .filter_map(|dep_key| {
                    let body = read_ar_member(&dep_key.0, dep_key.1)?;
                    let (unshared, scan) = elf_unshare_for_gc(&body, known).ok()?;
                    Some((
                        dep_key,
                        unshared,
                        scan.defined,
                        scan.unshareable_names,
                        scan.unsafe_ifunc_refs,
                    ))
                })
                .collect()
        };
        let all_def: BTreeSet<String> = prepared
            .iter()
            .flat_map(|(_, _, def, _, _)| def.iter().cloned())
            .collect();
        let host_funcs = host_defined_funcs(host.as_deref_mut(), exe, &all_def);
        for (dep_key, unshared, def, locals, bad_ifunc) in &mut prepared {
            elf_hide_defined(unshared, &host_funcs);
            pulled_objs.insert(dep_key.clone());
            for d in def.iter() {
                if !host_funcs.contains(d) {
                    remaining.remove(d);
                }
            }
            *idx += 1;
            let obj = tmp.join(format!("dep-{}-{:x}.o", *idx, dep_key.1));
            if std::fs::write(&obj, &*unshared).is_ok() {
                dep_cache.insert(
                    dep_key.clone(),
                    CachedDep {
                        bytes: std::mem::take(unshared),
                        unshareable_names: locals.clone(),
                        unsafe_ifunc_refs: bad_ifunc.clone(),
                    },
                );
                added.push((dep_key.clone(), obj, locals.clone(), bad_ifunc.clone()));
            }
        }
        unresolvable.extend(remaining);
        return added;
    }
    let hints: BTreeSet<String> = needed
        .iter()
        .filter_map(|s| {
            v0_crate_hint(s)
                .or_else(|| s.split('_').next().filter(|p| p.len() >= 2))
                .map(str::to_string)
        })
        .collect();
    let (mut hinted, mut others): (Vec<&PathBuf>, Vec<&PathBuf>) =
        rlibs.iter().partition(|p| rlib_matches_hints(p, &hints));
    hinted.append(&mut others);
    for rlib in hinted {
        if remaining.is_empty() {
            break;
        }
        let members = ar_members_for_symbols(rlib, &remaining);
        if members.is_empty() {
            continue;
        }
        for (off, body) in members {
            let dep_key = (rlib.clone(), off);
            if !pulled_objs.insert(dep_key.clone()) {
                continue;
            }
            let Ok((mut unshared, scan)) = elf_unshare_for_gc(&body, known) else {
                continue;
            };
            let host_funcs = host_defined_funcs(host.as_deref_mut(), exe, &scan.defined);
            elf_hide_defined(&mut unshared, &host_funcs);
            for d in &scan.defined {
                if !host_funcs.contains(d) {
                    remaining.remove(d);
                }
            }
            *idx += 1;
            let obj = tmp.join(format!("dep-{}-{off:x}.o", *idx));
            if std::fs::write(&obj, &unshared).is_ok() {
                dep_cache.insert(
                    dep_key.clone(),
                    CachedDep {
                        bytes: unshared,
                        unshareable_names: scan.unshareable_names.clone(),
                        unsafe_ifunc_refs: scan.unsafe_ifunc_refs.clone(),
                    },
                );
                added.push((dep_key, obj, scan.unshareable_names, scan.unsafe_ifunc_refs));
            }
        }
    }
    unresolvable.extend(remaining);
    added
}
