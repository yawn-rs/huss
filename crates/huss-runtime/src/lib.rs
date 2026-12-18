//! The registry of function bodies that replace the ones compiled into a running program (dev
//! builds only).
//!
//! A function a dev build can replace calls [`entry_raw`] with its name first: when a module loaded
//! later [`register_raw`]ed a body under it, that body runs, otherwise the compiled one does. `yawn
//! dev` rebuilds the module of an edited function and not the program.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn bodies() -> &'static Mutex<HashMap<String, usize>> {
    static BODIES: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    BODIES.get_or_init(Default::default)
}

#[doc(hidden)]
#[inline(never)]
pub fn register_raw(name: &str, body: usize) {
    bodies().lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(), body);
}

#[doc(hidden)]
#[inline(never)]
pub fn entry_raw(name: &str) -> Option<usize> {
    bodies().lock().unwrap_or_else(|e| e.into_inner()).get(name).copied()
}

type SwapHook = std::sync::Arc<dyn Fn(&[&str]) + Send + Sync>;

fn swap_hooks() -> &'static Mutex<Vec<SwapHook>> {
    static HOOKS: OnceLock<Mutex<Vec<SwapHook>>> = OnceLock::new();
    HOOKS.get_or_init(Default::default)
}

/// Registers a callback invoked after each hot swap loads one or more new libraries.
/// The slice contains the crate/sub-crate keys loaded in that swap.
#[inline(never)]
pub fn on_swap(f: impl Fn(&[&str]) + Send + Sync + 'static) {
    swap_hooks().lock().unwrap_or_else(|e| e.into_inner()).push(std::sync::Arc::new(f));
}

/// C-ABI hook registration so binaries without a direct `huss-runtime` dependency can still
/// register a callback via `dlsym(RTLD_DEFAULT, "__huss_on_swap_register")`.
/// The callback receives a newline-separated UTF-8 list of swapped crate keys.
#[unsafe(no_mangle)]
pub extern "C" fn __huss_on_swap_register(cb: extern "C" fn(*const u8, usize)) {
    on_swap(move |crates| {
        let joined = crates.join("\n");
        cb(joined.as_ptr(), joined.len());
    });
}

#[cfg(unix)]
fn run_swap_hooks(keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let hooks: Vec<SwapHook> = swap_hooks().lock().unwrap_or_else(|e| e.into_inner()).clone();
    for hook in hooks {
        hook(&refs);
    }
    // Also invoke an optional `#[unsafe(no_mangle)] pub extern "C" fn __huss_on_swap(ptr, len)`
    // exported by the host binary so apps don't need `huss-runtime` in Cargo.toml.
    native::call_host_on_swap(&refs);
}

/// What a dev build compiles `thread_local!` to on the server: one value per thread, kept in a
/// named static, so a library loaded later shares it with the app (a real thread local can't be)
#[cfg(not(target_arch = "wasm32"))]
pub struct DevLocal<T: 'static> {
    init: fn() -> T,
    values: Mutex<Vec<(std::thread::ThreadId, &'static T)>>,
}

// SAFETY: a value is only reached from the thread it was made on
#[cfg(not(target_arch = "wasm32"))]
unsafe impl<T> Sync for DevLocal<T> {}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static EXITS: std::cell::RefCell<Exits> = const { std::cell::RefCell::new(Exits(Vec::new())) };
}

#[cfg(not(target_arch = "wasm32"))]
struct Exits(Vec<Box<dyn FnOnce()>>);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Exits {
    fn drop(&mut self) {
        for f in self.0.drain(..) {
            f();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
#[inline(never)]
pub fn on_thread_exit(f: Box<dyn FnOnce()>) {
    let _ = EXITS.try_with(|e| e.borrow_mut().0.push(f));
}

#[cfg(not(target_arch = "wasm32"))]
impl<T: 'static> DevLocal<T> {
    pub const fn new(init: fn() -> T) -> Self {
        Self { init, values: Mutex::new(Vec::new()) }
    }

    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        let id = std::thread::current().id();
        let found = self
            .values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, v)| *v);
        let value = match found {
            Some(v) => v,
            None => {
                let v: &'static T = Box::leak(Box::new((self.init)()));
                self.values.lock().unwrap_or_else(|e| e.into_inner()).push((id, v));
                let this: &'static Self = self;
                on_thread_exit(Box::new(move || {
                    let mut all = this.values.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(at) = all.iter().position(|(i, _)| *i == id) {
                        let (_, v) = all.swap_remove(at);
                        drop(all);
                        // SAFETY: the value was leaked from a `Box` by `with` and this thread was
                        // its only user
                        drop(unsafe { Box::from_raw(v as *const T as *mut T) });
                    }
                }));
                v
            }
        };
        f(value)
    }

    pub fn try_with<R>(
        &'static self,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, std::thread::AccessError> {
        Ok(self.with(f))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T: 'static> DevLocal<std::cell::RefCell<T>> {
    pub fn with_borrow<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        self.with(|c| f(&c.borrow()))
    }
    pub fn with_borrow_mut<R>(&'static self, f: impl FnOnce(&mut T) -> R) -> R {
        self.with(|c| f(&mut c.borrow_mut()))
    }
    pub fn set(&'static self, value: T) {
        self.with(|c| *c.borrow_mut() = value)
    }
    pub fn take(&'static self) -> T
    where
        T: Default,
    {
        self.with(|c| c.take())
    }
    pub fn replace(&'static self, value: T) -> T {
        self.with(|c| c.replace(value))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T: 'static> DevLocal<std::cell::Cell<T>> {
    pub fn get(&'static self) -> T
    where
        T: Copy,
    {
        self.with(|c| c.get())
    }
    pub fn set(&'static self, value: T) {
        self.with(|c| c.set(value))
    }
    pub fn take(&'static self) -> T
    where
        T: Default,
    {
        self.with(|c| c.take())
    }
    pub fn replace(&'static self, value: T) -> T {
        self.with(|c| c.replace(value))
    }
}

#[cfg(unix)]
mod native {
    use super::dev_var;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::SystemTime;

    unsafe extern "C" {
        fn dlopen(file: *const std::ffi::c_char, mode: std::ffi::c_int) -> *mut std::ffi::c_void;
        fn dlerror() -> *const std::ffi::c_char;
        fn dlsym(handle: *mut std::ffi::c_void, name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        fn dl_iterate_phdr(
            callback: extern "C" fn(*const PhdrInfo, usize, *mut std::ffi::c_void) -> std::ffi::c_int,
            data: *mut std::ffi::c_void,
        ) -> std::ffi::c_int;
    }

    #[repr(C)]
    struct PhdrInfo {
        addr: usize,
        name: *const std::ffi::c_char,
        phdr: *const Phdr,
        phnum: u16,
    }

    #[repr(C)]
    struct Phdr {
        kind: u32,
        flags: u32,
        offset: u64,
        vaddr: u64,
        paddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    }

    /// How many libraries have been loaded: a lookup made before the last one is stale
    pub static LOADED_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static HANDLES: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    type Cache = std::collections::HashMap<usize, (usize, Option<usize>)>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    type Symbols = std::collections::HashMap<u64, String>;
    static MODULES: Mutex<Option<std::collections::HashMap<usize, std::sync::Arc<Symbols>>>> =
        Mutex::new(None);

    struct Found {
        addr: usize,
        base: usize,
        path: String,
    }

    extern "C" fn visit(info: *const PhdrInfo, _: usize, data: *mut std::ffi::c_void) -> std::ffi::c_int {
        let found = unsafe { &mut *(data as *mut Option<Found>) };
        let info = unsafe { &*info };
        let want = found.as_ref().map(|f| f.addr).unwrap_or(0);
        for i in 0..info.phnum as usize {
            let ph = unsafe { &*info.phdr.add(i) };
            if ph.kind != 1 {
                continue;
            }
            let start = info.addr + ph.vaddr as usize;
            if want >= start && want < start + ph.memsz as usize {
                let path = if info.name.is_null() {
                    String::new()
                } else {
                    unsafe { std::ffi::CStr::from_ptr(info.name) }.to_string_lossy().into_owned()
                };
                *found = Some(Found { addr: want, base: info.addr, path });
                return 1;
            }
        }
        0
    }

    /// The `__yawn_` functions an ELF file defines, by address, from its symbol table alone
    fn read_symbols(path: &str) -> Option<Symbols> {
        use std::io::{Read, Seek, SeekFrom};
        let path = if path.is_empty() { "/proc/self/exe" } else { path };
        let mut f = std::fs::File::open(path).ok()?;
        let mut head = [0u8; 64];
        f.read_exact(&mut head).ok()?;
        if &head[..4] != b"\x7fELF" || head[4] != 2 {
            return None;
        }
        let u16_at = |b: &[u8], at: usize| Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize);
        let u32_at = |b: &[u8], at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize);
        let u64_at = |b: &[u8], at: usize| Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?) as usize);
        let (shoff, shentsize, shnum) = (u64_at(&head, 0x28)?, u16_at(&head, 0x3a)?, u16_at(&head, 0x3c)?);
        let mut table = vec![0u8; shentsize * shnum];
        f.seek(SeekFrom::Start(shoff as u64)).ok()?;
        f.read_exact(&mut table).ok()?;
        let mut out = Symbols::new();
        for i in 0..shnum {
            let h = i * shentsize;
            if u32_at(&table, h + 4)? != 2 {
                continue;
            }
            let (offset, size, link) = (u64_at(&table, h + 0x18)?, u64_at(&table, h + 0x20)?, u32_at(&table, h + 0x28)?);
            let sh = link * shentsize;
            let (str_offset, str_size) = (u64_at(&table, sh + 0x18)?, u64_at(&table, sh + 0x20)?);
            let mut symbols = vec![0u8; size];
            f.seek(SeekFrom::Start(offset as u64)).ok()?;
            f.read_exact(&mut symbols).ok()?;
            let mut strings = vec![0u8; str_size];
            f.seek(SeekFrom::Start(str_offset as u64)).ok()?;
            f.read_exact(&mut strings).ok()?;
            for k in 1..size / 24 {
                let at = k * 24;
                let (name, info, shndx) = (u32_at(&symbols, at)?, *symbols.get(at + 4)?, u16_at(&symbols, at + 6)?);
                if shndx == 0 || name == 0 || info & 0xf != 2 {
                    continue;
                }
                let rest = strings.get(name..)?;
                let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                let n = &rest[..end];
                if n.windows(8).any(|w| w == b"__yawn_b") {
                    out.insert(u64_at(&symbols, at + 8)? as u64, String::from_utf8_lossy(n).into_owned());
                }
            }
        }
        Some(out)
    }

    fn name_of(addr: usize) -> Option<String> {
        let mut found = Some(Found { addr, base: 0, path: String::new() });
        let hit = unsafe { dl_iterate_phdr(visit, &mut found as *mut _ as *mut std::ffi::c_void) };
        let Found { base, path, .. } = found.filter(|_| hit == 1)?;
        let symbols = {
            let mut modules = MODULES.lock().unwrap_or_else(|e| e.into_inner());
            let modules = modules.get_or_insert_with(Default::default);
            match modules.get(&base) {
                Some(s) => s.clone(),
                None => {
                    let s = std::sync::Arc::new(read_symbols(&path)?);
                    modules.insert(base, s.clone());
                    s
                }
            }
        };
        symbols.get(&((addr - base) as u64)).cloned()
    }

    /// The function the newest library has under the name of the one at `addr`
    pub fn forward(addr: usize) -> Option<usize> {
        use std::sync::atomic::Ordering;
        let now = LOADED_COUNT.load(Ordering::Acquire);
        if now == 0 {
            return None;
        }
        {
            let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, found)) = cache.as_ref().and_then(|c| c.get(&addr))
                && *at == now
            {
                return *found;
            }
        }
        let found = name_of(addr).and_then(|name| {
            let c = std::ffi::CString::new(name).ok()?;
            let handles = HANDLES.lock().unwrap_or_else(|e| e.into_inner());
            handles.iter().rev().find_map(|&h| {
                let p = unsafe { dlsym(h as *mut std::ffi::c_void, c.as_ptr()) };
                (!p.is_null()).then_some(p as usize)
            })
        });
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.get_or_insert_with(Default::default).insert(addr, (now, found));
        found
    }
    const RTLD_NOW: std::ffi::c_int = 2;
    #[cfg(target_os = "macos")]
    const RTLD_GLOBAL: std::ffi::c_int = 8;
    #[cfg(not(target_os = "macos"))]
    const RTLD_GLOBAL: std::ffi::c_int = 0x100;

    static LOADED: Mutex<(Option<SystemTime>, Vec<String>)> = Mutex::new((None, Vec::new()));

    /// The strings of a JSON array of strings (what `yawn dev` writes to `native.json`)
    fn strings(text: &str) -> Option<Vec<String>> {
        let mut out = Vec::new();
        let mut chars = text.trim().strip_prefix('[')?.chars();
        loop {
            match chars.find(|c| !c.is_whitespace() && *c != ',')? {
                ']' => return Some(out),
                '"' => {
                    let mut s = String::new();
                    loop {
                        match chars.next()? {
                            '"' => break,
                            '\\' => match chars.next()? {
                                'n' => s.push('\n'),
                                't' => s.push('\t'),
                                'u' => {
                                    let hex: String = chars.by_ref().take(4).collect();
                                    s.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                                }
                                c => s.push(c),
                            },
                            c => s.push(c),
                        }
                    }
                    out.push(s);
                }
                _ => return None,
            }
        }
    }

    fn crate_key(file: &str) -> String {
        let base = file.rsplit(['/', '\\']).next().unwrap_or(file);
        let stem = base.strip_suffix(".so").unwrap_or(base);
        match stem.rsplit_once('.') {
            Some((k, ver)) if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) => {
                k.to_string()
            }
            _ => stem.to_string(),
        }
    }

    pub fn call_host_on_swap(keys: &[&str]) {
        #[cfg(target_os = "macos")]
        const RTLD_DEFAULT: *mut std::ffi::c_void = (-2isize) as *mut std::ffi::c_void;
        #[cfg(not(target_os = "macos"))]
        const RTLD_DEFAULT: *mut std::ffi::c_void = std::ptr::null_mut();

        let sym = unsafe { dlsym(RTLD_DEFAULT, c"__huss_on_swap".as_ptr()) };
        if !sym.is_null() {
            let cb: extern "C" fn(*const u8, usize) = unsafe { std::mem::transmute(sym) };
            let joined = keys.join("\n");
            cb(joined.as_ptr(), joined.len());
        }
    }

    pub fn refresh() {
        if !dev_var("DEV").is_some_and(|v| v != "0") {
            return;
        }
        let Some(dir) = dev_var("DEV_DIR") else { return };
        let path = PathBuf::from(dir).join("native.json");
        let Some(stamp) = std::fs::metadata(&path).and_then(|m| m.modified()).ok() else { return };
        let mut newly_loaded: Vec<String> = Vec::new();
        {
            let mut state = LOADED.lock().unwrap_or_else(|e| e.into_inner());
            if state.0 == Some(stamp) {
                return;
            }
            state.0 = Some(stamp);
            let Some(list) = std::fs::read_to_string(&path).ok().and_then(|t| strings(&t)) else {
                return;
            };
            for file in list {
                if state.1.contains(&file) {
                    continue;
                }
                let Ok(c) = std::ffi::CString::new(file.clone()) else { continue };
                // the handle is never closed: bodies the library registered may still be running. The
                // symbols are global so that a library built later finds the functions with a new
                // signature in this one
                let handle = unsafe { dlopen(c.as_ptr(), RTLD_NOW | RTLD_GLOBAL) };
                if handle.is_null() {
                    let err = unsafe { dlerror() };
                    let why = if err.is_null() {
                        String::new()
                    } else {
                        unsafe { std::ffi::CStr::from_ptr(err) }.to_string_lossy().into_owned()
                    };
                    eprintln!("huss: could not load {file}: {why}");
                }
                if !handle.is_null() {
                    HANDLES.lock().unwrap_or_else(|e| e.into_inner()).push(handle as usize);
                    LOADED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Release);
                    newly_loaded.push(crate_key(&file));
                }
                state.1.push(file);
            }
        }
        if !newly_loaded.is_empty() {
            super::run_swap_hooks(&newly_loaded);
        }
    }
}

/// A setting of a dev run: `HUSS_<name>`, or `YAWN_<name>` when a Yawn app is the one running
pub fn dev_var(name: &str) -> Option<String> {
    std::env::var(format!("HUSS_{name}")).or_else(|_| std::env::var(format!("YAWN_{name}"))).ok()
}

/// The generic function the newest library has in place of the one at `addr`, found by the symbol of
/// the instance. `None` while no library was loaded or none has that instance: the caller runs the
/// body it has
pub fn forward(addr: usize) -> Option<usize> {
    #[cfg(unix)]
    return native::forward(addr);
    #[cfg(not(unix))]
    {
        let _ = addr;
        None
    }
}

/// A future that claims to be `Send`. The code a swap puts in place of an async generic function
/// runs behind one, and is exactly as `Send` as the body it replaces, which the wrapper still holds
pub struct AssertSend<F>(pub F);

// SAFETY: only used for the future of a body whose `Send`-ness the wrapper around it keeps
unsafe impl<F> Send for AssertSend<F> {}

impl<F: std::future::Future> std::future::Future for AssertSend<F> {
    type Output = F::Output;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<F::Output> {
        // SAFETY: the field is never moved out of the pinned wrapper
        unsafe { self.map_unchecked_mut(|s| &mut s.0) }.poll(cx)
    }
}

macro_rules! arities {
    ($($fwd:ident $hot:ident ($($a:ident),*));* $(;)?) => {$(
        /// The function the newest library has in place of `f`, when it has one
        pub fn $fwd<R, $($a),*>(f: fn($($a),*) -> R) -> Option<fn($($a),*) -> R> {
            forward(f as usize)
                // SAFETY: the symbol of an instance names one signature
                .map(|p| unsafe { std::mem::transmute::<usize, fn($($a),*) -> R>(p) })
        }

        /// `f`, or the function the newest library has in place of it
        pub fn $hot<R, $($a),*>(f: fn($($a),*) -> R) -> fn($($a),*) -> R {
            $fwd(f).unwrap_or(f)
        }
    )*};
}

arities! {
    fwd0 hot0 ();
    fwd1 hot1 (A);
    fwd2 hot2 (A, B);
    fwd3 hot3 (A, B, C);
    fwd4 hot4 (A, B, C, D);
    fwd5 hot5 (A, B, C, D, E);
    fwd6 hot6 (A, B, C, D, E, F);
    fwd7 hot7 (A, B, C, D, E, F, G);
    fwd8 hot8 (A, B, C, D, E, F, G, H);
    fwd9 hot9 (A, B, C, D, E, F, G, H, I);
    fwd10 hot10 (A, B, C, D, E, F, G, H, I, J);
    fwd11 hot11 (A, B, C, D, E, F, G, H, I, J, K);
    fwd12 hot12 (A, B, C, D, E, F, G, H, I, J, K, L);
    fwd13 hot13 (A, B, C, D, E, F, G, H, I, J, K, L, M);
    fwd14 hot14 (A, B, C, D, E, F, G, H, I, J, K, L, M, N);
    fwd15 hot15 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O);
    fwd16 hot16 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P);
    fwd17 hot17 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q);
    fwd18 hot18 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S);
    fwd19 hot19 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S, T);
    fwd20 hot20 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S, T, U);
    fwd21 hot21 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S, T, U, V);
    fwd22 hot22 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S, T, U, V, W);
    fwd23 hot23 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S, T, U, V, W, X);
    fwd24 hot24 (A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, S, T, U, V, W, X, Y);
}

/// Loads the libraries `yawn dev` or `yawn hot` built since the last call (`native.json` in
/// `YAWN_DEV_DIR`). A library registers the bodies it holds when it is loaded, so the program runs
/// the new code without restarting. Does nothing outside a dev run.
pub fn refresh_native() {
    #[cfg(unix)]
    native::refresh();
}

/// For a program that has no request to hook [`refresh_native`] on (a bot, a worker): checks for new
/// libraries on a thread of its own. Does nothing outside a dev run.
pub fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !dev_var("DEV").is_some_and(|v| v != "0") {
        return;
    }
    ONCE.call_once(|| {
        spawn();
    });
}

fn spawn() {
    let _ = std::thread::Builder::new().name("huss".into()).spawn(|| {
        loop {
            refresh_native();
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    });
}

// huss:source
/// The source of this crate, which `huss` compiles for the program it runs
pub const SOURCE: &str = include_str!("lib.rs");
