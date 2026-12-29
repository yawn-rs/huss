use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

/// The object files of a static library
pub fn ar_objects(data: &[u8]) -> Vec<(String, &[u8])> {
    let mut out = Vec::new();
    if !data.starts_with(b"!<arch>\n") {
        return out;
    }
    let mut i = 8;
    let mut names: &[u8] = &[];
    while i + 60 <= data.len() {
        let header = &data[i..i + 60];
        let name = String::from_utf8_lossy(&header[..16]).trim_end().to_string();
        let size: usize = String::from_utf8_lossy(&header[48..58]).trim().parse().unwrap_or(0);
        let start = i + 60;
        let Some(body) = data.get(start..start + size) else { break };
        if name == "//" {
            names = body;
        } else if name != "/" && !name.starts_with("/SYM64/") {
            let real = match name
                .strip_prefix('/')
                .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
            {
                Some(offset) => {
                    let at: usize = offset.parse().unwrap_or(0);
                    let rest = names.get(at..).unwrap_or_default();
                    let end =
                        rest.iter().position(|&b| b == b'/' || b == b'\n').unwrap_or(rest.len());
                    String::from_utf8_lossy(&rest[..end]).into_owned()
                }
                None => name.trim_end_matches('/').to_string(),
            };
            if real.ends_with(".o") {
                out.push((real, body));
            }
        }
        i = start + size + (size & 1);
    }
    out
}

pub fn ar_each_object(path: &Path, mut f: impl FnMut(&str, &[u8])) -> std::io::Result<()> {
    use std::io::Read;
    let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != b"!<arch>\n" {
        return Ok(());
    }
    let mut names: Vec<u8> = Vec::new();
    let mut body: Vec<u8> = Vec::new();
    loop {
        let mut header = [0u8; 60];
        match file.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let name = String::from_utf8_lossy(&header[..16]).trim_end().to_string();
        let size: usize = String::from_utf8_lossy(&header[48..58]).trim().parse().unwrap_or(0);
        let wanted = name == "//" || (name != "/" && !name.starts_with("/SYM64/"));
        if !wanted {
            file.seek_relative((size + (size & 1)) as i64)?;
            continue;
        }
        body.clear();
        body.resize(size, 0);
        file.read_exact(&mut body)?;
        if size & 1 == 1 {
            file.seek_relative(1)?;
        }
        if name == "//" {
            names = body.clone();
            continue;
        }
        let real = match name
            .strip_prefix('/')
            .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        {
            Some(offset) => {
                let at: usize = offset.parse().unwrap_or(0);
                let rest = names.get(at..).unwrap_or_default();
                let end = rest.iter().position(|&b| b == b'/' || b == b'\n').unwrap_or(rest.len());
                String::from_utf8_lossy(&rest[..end]).into_owned()
            }
            None => name.trim_end_matches('/').to_string(),
        };
        if real.ends_with(".o") {
            f(&real, &body);
        }
    }
    Ok(())
}

/// What an object file defines and refers to
#[derive(Default)]
pub struct Scan {
    pub defined: BTreeSet<String>,
    pub undefined: BTreeSet<String>,
    /// Defined mutable statics: a second copy of one would be a second variable
    pub writable: BTreeSet<String>,
    /// Mutable statics that have no name to share by
    pub unshareable: bool,
    pub reasons: Vec<String>,
    /// Names of local/TLS writable statics that cannot be shared with the host
    pub unshareable_names: BTreeSet<String>,
    /// Undefined symbols referenced via a relocation incompatible with an `STT_GNU_IFUNC`
    /// variable stub (anything other than `GOTPCREL`/`GOTPCRELX`/`REX_GOTPCRELX` or
    /// `R_X86_64_64` with zero addend).
    pub unsafe_ifunc_refs: BTreeSet<String>,
}

pub fn is_registration(name: &str) -> bool {
    name.ends_with("___INVENTORY")
}

pub fn writable_segment(name: &str) -> bool {
    name.starts_with(".bss")
        || name.starts_with(".tbss")
        || name.starts_with(".tdata")
        || (name.starts_with(".data") && !name.starts_with(".data.rel.ro"))
}

pub struct Elf<'a> {
    pub d: &'a [u8],
}

impl<'a> Elf<'a> {
    fn u16(&self, at: usize) -> Option<usize> {
        Some(u16::from_le_bytes(self.d.get(at..at + 2)?.try_into().ok()?) as usize)
    }
    fn u32(&self, at: usize) -> Option<usize> {
        Some(u32::from_le_bytes(self.d.get(at..at + 4)?.try_into().ok()?) as usize)
    }
    fn u64(&self, at: usize) -> Option<usize> {
        Some(u64::from_le_bytes(self.d.get(at..at + 8)?.try_into().ok()?) as usize)
    }
    fn cstr(&self, at: usize) -> String {
        let rest = self.d.get(at..).unwrap_or_default();
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        String::from_utf8_lossy(&rest[..end]).into_owned()
    }
}

/// Where the section headers are: (offset, size of one, how many, index of the one with the names).
/// Past 65279 sections the header has no room for the last two, and the first section holds them
fn section_table(e: &Elf) -> Option<(usize, usize, usize, usize)> {
    let (shoff, shentsize) = (e.u64(0x28)?, e.u16(0x3a)?);
    let (mut shnum, mut shstrndx) = (e.u16(0x3c)?, e.u16(0x3e)?);
    if shnum == 0 && shoff != 0 {
        shnum = e.u64(shoff + 0x20)?;
    }
    if shstrndx == 0xffff {
        shstrndx = e.u32(shoff + 0x28)?;
    }
    Some((shoff, shentsize, shnum, shstrndx))
}

/// Walks the symbols of a 64 bit ELF object; with `rewrite` the mutable statics become undefined
pub fn elf_symbols(d: &mut [u8], rewrite: bool, known: Option<&BTreeSet<String>>) -> Option<Scan> {
    elf_symbols_inner(d, rewrite, known, false)
}

fn elf_symbols_inner(
    d: &mut [u8],
    rewrite: bool,
    known: Option<&BTreeSet<String>>,
    keep_global_tls: bool,
) -> Option<Scan> {
    if d.get(..4)? != b"\x7fELF" || d.get(4) != Some(&2) {
        return None;
    }
    let (shoff, shentsize, shnum, shstrndx) = {
        section_table(&Elf { d })?
    };
    let header = |i: usize| shoff + i * shentsize;
    let mut sections = Vec::new();
    {
        let e = Elf { d };
        let strtab = e.u64(header(shstrndx) + 0x18)?;
        for i in 0..shnum {
            let h = header(i);
            sections.push((
                e.cstr(strtab + e.u32(h)?),
                e.u32(h + 4)?,
                e.u64(h + 0x18)?,
                e.u64(h + 0x20)?,
                e.u32(h + 0x28)?,
            ));
        }
    }
    let mut scan = Scan::default();
    let mut patches = Vec::new();
    let mut exports = Vec::new();
    let mut hides = Vec::new();
    let mut has_new_tl = false;
    let mut huss_tl_globals: Vec<(usize, String)> = Vec::new();
    for (table, (_, _, offset, size, link)) in sections.iter().enumerate().filter(|(_, s)| s.1 == 2) {
        let e = Elf { d };
        let strtab = sections.get(*link)?.2;
        // the section indexes that don't fit in a symbol
        let wide = sections.iter().find(|s| s.1 == 18 && s.4 == table).map(|s| s.2);
        for i in 1..size / 24 {
            let at = offset + i * 24;
            let name = e.u32(at)?;
            let info = *d.get(at + 4)?;
            let shndx = match e.u16(at + 6)? {
                0xffff => e.u32(wide? + i * 4)?,
                // absolute and common symbols are in no section
                0xff00.. => usize::MAX,
                n => n,
            };
            let (bind, kind) = (info >> 4, info & 0xf);
            if matches!(kind, 3 | 4) || name == 0 {
                continue;
            }
            let n = e.cstr(strtab + name);
            if bind == 0 {
                if kind == 6 && shndx != 0 && !n.contains("__HUSS_TL_INNER") {
                    scan.unshareable = true;
                    scan.reasons.push(format!("tls {n}"));
                    scan.unshareable_names.insert(n.clone());
                }
                if shndx != 0
                    && sections.get(shndx).is_some_and(|s| writable_segment(&s.0))
                    && kind == 1
                    && !is_registration(&n)
                {
                    scan.unshareable = true;
                    scan.reasons.push(format!("local {} in {}", n, sections[shndx].0));
                    scan.unshareable_names.insert(n.clone());
                }
                continue;
            }
            if shndx == 0 {
                if !n.contains("__HUSS_TL_INNER") {
                    scan.undefined.insert(n);
                }
            } else {
                if n.contains("__HUSS_TL_INNER") && kind == 2 {
                    hides.push(at);
                } else if n.contains("__yawn_b") && kind == 2 {
                    exports.push(at);
                }
                if sections.get(shndx).is_some_and(|s| writable_segment(&s.0)) {
                    if kind == 6
                        || sections[shndx].0.starts_with(".tbss")
                        || sections[shndx].0.starts_with(".tdata")
                    {
                        // A `GLOBAL`/`WEAK` `STV_DEFAULT` TLS symbol can be unshared to `SHN_UNDEF`
                        // so `-fPIC` `TLSGD` references bind directly to the host's `.dynsym` TLS
                        // variable (exported via `elf_writable_vars`). If the host does not export
                        // it, `stubs()` / post-link validation falls back to a full build.
                        let vis = *d.get(at + 5)? & 3;
                        if vis == 0 {
                            scan.writable.insert(n.clone());
                            if !keep_global_tls {
                                if n.contains("__HUSS_TL_INNER") {
                                    huss_tl_globals.push((at, n));
                                    continue;
                                }
                                scan.undefined.insert(n);
                                patches.push(at);
                                continue;
                            }
                            scan.defined.insert(n);
                            continue;
                        }
                        if n.contains("__HUSS_TL_INNER") {
                            scan.defined.insert(n);
                            continue;
                        }
                        scan.unshareable = true;
                        scan.reasons.push(format!("tls {n}"));
                        scan.unshareable_names.insert(n.clone());
                    } else if kind == 1 && !n.starts_with("DW.ref.") {
                        let new_here =
                            n.starts_with("__yawn_s_") && known.is_some_and(|k| !k.contains(&n));
                        // a tracing callsite or inventory registry is a static of the crate that
                        // its other objects refer to by a hidden symbol, which the program does
                        // not export: a copy in the library is as good as the program's
                        let callsite = n.ends_with("__CALLSITE") || n.ends_with("___CALLSITE");
                        let inventory_reg = n.contains("9inventory") && n.ends_with("8REGISTRY");
                        // the list `#[derive(Reflect)]` makes once per type: hidden, so it can't
                        // be bound to from outside, and a second copy holds the same values
                        let derived_types = n.ends_with("13DERIVED_TYPES");
                        scan.writable.insert(n.clone());
                        if !new_here && !callsite && !inventory_reg && !derived_types && !keep_global_tls {
                            patches.push(at);
                        }
                    }
                } else if kind == 1
                    && n.starts_with("__yawn_s_")
                    && sections.get(shndx).is_some_and(|s| s.0.starts_with(".data.rel.ro"))
                {
                    let new_here = known.is_some_and(|k| !k.contains(&n));
                    scan.writable.insert(n.clone());
                    if new_here {
                        has_new_tl = true;
                    } else if !keep_global_tls {
                        patches.push(at);
                    }
                }
                scan.defined.insert(n);
            }
        }
    }
    for (at, n) in huss_tl_globals {
        if has_new_tl {
            scan.defined.insert(n);
        } else {
            patches.push(at);
        }
    }
    if rewrite {
        // the code of a generic function is found by the symbol of its instance, which a library
        // keeps hidden unless told otherwise
        for at in exports {
            d[at + 5] &= !3;
        }
        for at in hides {
            d[at + 5] = (d[at + 5] & !3) | 2;
        }
        for at in patches {
            d[at + 6..at + 8].copy_from_slice(&0u16.to_le_bytes());
            d[at + 8..at + 24].fill(0);
        }
    }
    // Check relocations referencing undefined symbols so `stubs()` only uses `STT_GNU_IFUNC`
    // for variables accessed through GOT slots or zero-addend 64-bit pointers.
    {
        let e = Elf { d };
        for (_, kind, offset, size, link) in sections.iter().filter(|s| s.1 == 4 || s.1 == 9) {
            let Some(&(_, sym_kind, sym_off, sym_sz, sym_link)) = sections.get(*link) else {
                continue;
            };
            if sym_kind != 2 {
                continue;
            }
            let Some(&(_, _, strtab, _, _)) = sections.get(sym_link) else { continue };
            let sym_count = sym_sz / 24;
            let entsize = if *kind == 4 { 24 } else { 16 };
            for i in 0..size / entsize {
                let at = offset + i * entsize;
                let Some(r_info) = e.u64(at + 8) else { continue };
                let sym_idx = r_info >> 32;
                let r_type = (r_info & 0xffff_ffff) as u32;
                if sym_idx == 0 || sym_idx >= sym_count {
                    continue;
                }
                let safe = if *kind == 4 {
                    let r_addend = d
                        .get(at + 16..at + 24)
                        .and_then(|b| b.try_into().ok())
                        .map(i64::from_le_bytes)
                        .unwrap_or(1);
                    matches!(r_type, 9 | 41 | 42) || (r_type == 1 && r_addend == 0)
                } else {
                    false
                };
                if safe {
                    continue;
                }
                let sat = sym_off + sym_idx * 24;
                if e.u16(sat + 6) == Some(0)
                    && let Some(name) = e.u32(sat)
                    && name != 0
                {
                    scan.unsafe_ifunc_refs.insert(e.cstr(strtab + name));
                }
            }
        }
    }
    Some(scan)
}

/// Prepares a pulled dependency object for `--gc-sections` in a shared link:
/// - Any defined non-local function that already exists in `host_funcs` is rewritten to
///   `SHN_UNDEF` (`STB_GLOBAL` + `STV_DEFAULT`), so the library calls the host's copy (directly
///   or via `stubs.o`) instead of keeping a duplicate that could drag in private local statics.
/// - All other defined non-local symbols are marked `STB_WEAK` + `STV_HIDDEN`, so `--gc-sections`
///   discards unused sections while strong definitions in route objects or `stubs.o` win cleanly.
/// Only call this on dependency objects without their own private state (after `elf_unshare` has
/// already unshared any shared statics).
pub fn elf_hide_defined(d: &mut [u8], host_funcs: &BTreeSet<String>) {
    if d.get(..4) != Some(b"\x7fELF") || d.get(4) != Some(&2) {
        return;
    }
    let Some((shoff, shentsize, shnum, shstrndx)) = section_table(&Elf { d }) else {
        return;
    };
    let mut symtabs = Vec::new();
    let mut undef_patches = Vec::new();
    let mut hide_patches = Vec::new();
    let mut init_secs: Vec<usize> = Vec::new();
    let mut init_relas: Vec<usize> = Vec::new();
    {
        let e = Elf { d };
        let shstr_off = e.u64(shoff + shstrndx * shentsize + 0x18);
        for i in 0..shnum {
            let h = shoff + i * shentsize;
            let sh_type = e.u32(h + 4).unwrap_or(0);
            if matches!(sh_type, 14 | 15 | 16)
                || shstr_off.is_some_and(|so| {
                    e.u32(h).is_some_and(|no| {
                        let name = e.cstr(so + no);
                        name.starts_with(".init_array")
                            || name.starts_with(".fini_array")
                            || name.starts_with(".preinit_array")
                            || name.starts_with(".ctors")
                            || name.starts_with(".dtors")
                    })
                })
            {
                init_secs.push(i);
            }
            if sh_type == 2
                && let (Some(off), Some(sz), Some(link)) =
                    (e.u64(h + 0x18), e.u64(h + 0x20), e.u32(h + 0x28))
                && let Some(strtab) = e.u64(shoff + link * shentsize + 0x18)
            {
                symtabs.push((off, sz, strtab));
            }
        }
        if !init_secs.is_empty() {
            for i in 0..shnum {
                let h = shoff + i * shentsize;
                if e.u32(h + 4) == Some(4)
                    && let Some(info) = e.u32(h + 0x2c)
                    && init_secs.contains(&info)
                {
                    init_relas.push(i);
                }
            }
        }
        for (off, sz, strtab) in symtabs {
            for i in 1..sz / 24 {
                let at = off + i * 24;
                let Some(&info) = d.get(at + 4) else { continue };
                let (bind, kind) = (info >> 4, info & 0xf);
                if bind == 0 {
                    continue;
                }
                let Some(shndx) = e.u16(at + 6) else { continue };
                if shndx == 0 || (0xff00..0xffff).contains(&shndx) {
                    continue;
                }
                if matches!(kind, 1 | 2 | 6)
                    && !host_funcs.is_empty()
                    && let Some(name) = e.u32(at)
                    && name != 0
                    && host_funcs.contains(&e.cstr(strtab + name))
                {
                    undef_patches.push(at);
                } else {
                    hide_patches.push(at);
                }
            }
        }
    }
    for at in undef_patches {
        if let Some(info_byte) = d.get_mut(at + 4) {
            *info_byte = (1 << 4) | (*info_byte & 0xf);
        }
        if let Some(other) = d.get_mut(at + 5) {
            *other &= !3;
        }
        if let Some(slice) = d.get_mut(at + 6..at + 24) {
            slice.fill(0);
        }
    }
    for at in hide_patches {
        // STB_WEAK so strong definitions in route objects or stubs.o win cleanly,
        // STV_HIDDEN so --gc-sections discards all unused functions in this CGU.
        if let Some(info_byte) = d.get_mut(at + 4) {
            *info_byte = (2 << 4) | (*info_byte & 0xf);
        }
        if let Some(other) = d.get_mut(at + 5) {
            *other = (*other & !3) | 2;
        }
    }
    for i in init_secs {
        let h = shoff + i * shentsize;
        if let Some(s) = d.get_mut(h + 4..h + 8) {
            s.copy_from_slice(&1u32.to_le_bytes()); // SHT_PROGBITS
        }
        if let Some(s) = d.get_mut(h + 8..h + 16) {
            s.fill(0); // sh_flags = 0 (non-alloc)
        }
        if let Some(s) = d.get_mut(h + 0x20..h + 0x28) {
            s.fill(0); // sh_size = 0
        }
    }
    for i in init_relas {
        let h = shoff + i * shentsize;
        if let Some(s) = d.get_mut(h + 0x20..h + 0x28) {
            s.fill(0); // sh_size = 0
        }
    }
}

/// Undefined dynamic symbols (`SHN_UNDEF` in `.dynsym`) of a linked ELF shared object.
pub fn elf_dynsym_undef(path: &Path) -> Option<BTreeSet<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 64];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"\x7fELF" || head[4] != 2 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| {
        Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
    };
    let u32_at = |b: &[u8], at: usize| {
        Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let u64_at = |b: &[u8], at: usize| {
        Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?) as usize)
    };
    let (shoff, shentsize, shnum) =
        (u64_at(&head, 0x28)?, u16_at(&head, 0x3a)?, u16_at(&head, 0x3c)?);
    let mut table = vec![0u8; shentsize * shnum];
    f.seek(SeekFrom::Start(shoff as u64)).ok()?;
    f.read_exact(&mut table).ok()?;
    let section = |i: usize| {
        let h = i * shentsize;
        Some((
            u32_at(&table, h + 4)?,
            u64_at(&table, h + 0x18)?,
            u64_at(&table, h + 0x20)?,
            u32_at(&table, h + 0x28)?,
        ))
    };
    let mut out = BTreeSet::new();
    for i in 0..shnum {
        let (kind, offset, size, link) = section(i)?;
        if kind != 11 {
            continue;
        }
        // Only undefined symbols actually referenced by a dynamic relocation (`.rela.dyn`,
        // `.rela.plt`, etc.) are resolved by `dlopen`. `mold --gc-sections` can leave
        // unreferenced `SHN_UNDEF` entries in `.dynsym` after discarding the sections that
        // referenced them (e.g. unshared `thread_local!` `__HUSS_TL_INNER` helpers).
        let mut referenced = std::collections::HashSet::new();
        for r in 0..shnum {
            let (rkind, roff, rsize, rlink) = section(r)?;
            if rlink != i || !matches!(rkind, 4 | 9) {
                continue;
            }
            let entsize = if rkind == 4 { 24 } else { 16 };
            let mut rels = vec![0u8; rsize];
            f.seek(SeekFrom::Start(roff as u64)).ok()?;
            f.read_exact(&mut rels).ok()?;
            for k in 0..rsize / entsize {
                let sym_idx = u64_at(&rels, k * entsize + 8)? >> 32;
                if sym_idx != 0 {
                    referenced.insert(sym_idx);
                }
            }
        }
        let (_, str_offset, str_size, _) = section(link)?;
        let mut symbols = vec![0u8; size];
        f.seek(SeekFrom::Start(offset as u64)).ok()?;
        f.read_exact(&mut symbols).ok()?;
        let mut strings = vec![0u8; str_size];
        f.seek(SeekFrom::Start(str_offset as u64)).ok()?;
        f.read_exact(&mut strings).ok()?;
        for k in 1..size / 24 {
            if !referenced.contains(&k) {
                continue;
            }
            let at = k * 24;
            let (name, shndx) = (u32_at(&symbols, at)?, u16_at(&symbols, at + 6)?);
            if shndx != 0 || name == 0 || symbols.get(at + 4).is_some_and(|i| i >> 4 == 2) {
                continue;
            }
            let rest = strings.get(name..)?;
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            if let Ok(s) = std::str::from_utf8(&rest[..end])
                && !s.is_empty()
            {
                out.insert(s.to_string());
            }
        }
    }
    Some(out)
}

/// Returns every defined writable (`.data*`, `.bss*`) and TLS (`.tdata*`, `.tbss*`) symbol in a
/// 64-bit ELF executable so `--dynamic-list` exports all mutable/TLS variables without bloating
/// `.dynsym` with functions and `.rodata` constants. Returns `None` on non-ELF binaries (e.g. macOS).
pub fn elf_writable_vars(path: &Path) -> Option<BTreeSet<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 64];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"\x7fELF" || head[4] != 2 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| {
        Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
    };
    let u32_at = |b: &[u8], at: usize| {
        Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let u64_at = |b: &[u8], at: usize| {
        Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?) as usize)
    };
    let (shoff, shentsize, shnum, shstrndx) =
        (u64_at(&head, 0x28)?, u16_at(&head, 0x3a)?, u16_at(&head, 0x3c)?, u16_at(&head, 0x3e)?);
    let mut table = vec![0u8; shentsize * shnum];
    f.seek(SeekFrom::Start(shoff as u64)).ok()?;
    f.read_exact(&mut table).ok()?;
    let sec = |i: usize| {
        let h = i * shentsize;
        Some((
            u32_at(&table, h)?,
            u32_at(&table, h + 4)?,
            u64_at(&table, h + 0x18)?,
            u64_at(&table, h + 0x20)?,
            u32_at(&table, h + 0x28)?,
        ))
    };
    let (_, _, shstr_off, shstr_size, _) = sec(shstrndx)?;
    let mut shstr = vec![0u8; shstr_size];
    f.seek(SeekFrom::Start(shstr_off as u64)).ok()?;
    f.read_exact(&mut shstr).ok()?;
    fn cstr(buf: &[u8], at: usize) -> &str {
        let rest = buf.get(at..).unwrap_or_default();
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        std::str::from_utf8(&rest[..end]).unwrap_or_default()
    }
    let mut writable = vec![false; shnum];
    for (i, w) in writable.iter_mut().enumerate() {
        let (name_off, ..) = sec(i)?;
        let n = cstr(&shstr, name_off);
        *w = n.starts_with(".bss")
            || n.starts_with(".tbss")
            || n.starts_with(".tdata")
            || n.starts_with(".data");
    }
    let mut out = BTreeSet::new();
    for i in 0..shnum {
        let (_, kind, offset, size, link) = sec(i)?;
        if kind != 2 {
            continue;
        }
        let (_, _, str_off, str_size, _) = sec(link)?;
        let mut syms = vec![0u8; size];
        f.seek(SeekFrom::Start(offset as u64)).ok()?;
        f.read_exact(&mut syms).ok()?;
        let mut strs = vec![0u8; str_size];
        f.seek(SeekFrom::Start(str_off as u64)).ok()?;
        f.read_exact(&mut strs).ok()?;
        for k in 1..size / 24 {
            let at = k * 24;
            let name_off = u32_at(&syms, at)?;
            let info = *syms.get(at + 4)?;
            let vis = *syms.get(at + 5)? & 3;
            let shndx = u16_at(&syms, at + 6)?;
            let sym_type = info & 0xf;
            if name_off == 0
                || vis == 2
                || shndx == 0
                || shndx >= shnum
                || !writable[shndx]
                || !matches!(sym_type, 1 | 6)
            {
                continue;
            }
            let n = cstr(&strs, name_off);
            if !n.is_empty() && !n.starts_with('.') {
                out.insert(n.to_string());
            }
        }
    }
    Some(out)
}

/// The defined symbols of an ELF file that start with `prefix`, read from its symbol table alone
/// (the file itself can be hundreds of megabytes)
pub fn elf_names(path: &Path, prefix: &str) -> Option<BTreeSet<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 64];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"\x7fELF" || head[4] != 2 {
        return None;
    }
    let u16_at = |b: &[u8], at: usize| {
        Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
    };
    let u32_at = |b: &[u8], at: usize| {
        Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let u64_at = |b: &[u8], at: usize| {
        Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?) as usize)
    };
    let (shoff, shentsize, shnum) =
        (u64_at(&head, 0x28)?, u16_at(&head, 0x3a)?, u16_at(&head, 0x3c)?);
    let mut table = vec![0u8; shentsize * shnum];
    f.seek(SeekFrom::Start(shoff as u64)).ok()?;
    f.read_exact(&mut table).ok()?;
    let section = |i: usize| {
        let h = i * shentsize;
        Some((
            u32_at(&table, h + 4)?,
            u64_at(&table, h + 0x18)?,
            u64_at(&table, h + 0x20)?,
            u32_at(&table, h + 0x28)?,
        ))
    };
    let mut out = BTreeSet::new();
    let mut found = false;
    for i in 0..shnum {
        let (kind, offset, size, link) = section(i)?;
        if kind != 2 {
            continue;
        }
        found = true;
        let (_, str_offset, str_size, _) = section(link)?;
        let mut strings = vec![0u8; str_size];
        f.seek(SeekFrom::Start(str_offset as u64)).ok()?;
        f.read_exact(&mut strings).ok()?;
        const CHUNK: usize = 24 * 43690;
        let mut chunk = vec![0u8; CHUNK.min(size)];
        let mut done = 0usize;
        while done < size {
            let take = CHUNK.min(size - done) / 24 * 24;
            if take == 0 {
                break;
            }
            chunk.resize(take, 0);
            f.seek(SeekFrom::Start((offset + done) as u64)).ok()?;
            f.read_exact(&mut chunk).ok()?;
            for k in 0..take / 24 {
                if done == 0 && k == 0 {
                    continue;
                }
                let at = k * 24;
                let (name, shndx) = (u32_at(&chunk, at)?, u16_at(&chunk, at + 6)?);
                if shndx == 0 || name == 0 {
                    continue;
                }
                let rest = strings.get(name..)?;
                let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                if rest[..end].starts_with(prefix.as_bytes()) {
                    out.insert(String::from_utf8_lossy(&rest[..end]).into_owned());
                }
            }
            done += take;
        }
    }
    found.then_some(out)
}

/// What a program defines under a name
#[derive(Debug, Clone)]
pub struct HostSymbol {
    pub value: u64,
    pub size: u64,
    pub func: bool,
    /// Lives in a writable or thread local section: a copy of it would be another variable
    pub variable: bool,
    /// Thread-local symbol (`STT_TLS`), which cannot be resolved via an IFUNC address stub
    pub tls: bool,
    /// The bytes of a constant
    pub bytes: Vec<u8>,
}

/// The parts of an ELF file that are read without reading the file
struct Sections {
    f: std::fs::File,
    table: Vec<u8>,
    entry: usize,
    count: usize,
}

impl Sections {
    fn open(path: &Path) -> Option<Sections> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(path).ok()?;
        let mut head = [0u8; 64];
        f.read_exact(&mut head).ok()?;
        if &head[..4] != b"\x7fELF" || head[4] != 2 {
            return None;
        }
        let entry = u16::from_le_bytes(head[0x3a..0x3c].try_into().ok()?) as usize;
        let count = u16::from_le_bytes(head[0x3c..0x3e].try_into().ok()?) as usize;
        let shoff = u64::from_le_bytes(head[0x28..0x30].try_into().ok()?);
        let mut table = vec![0u8; entry * count];
        f.seek(SeekFrom::Start(shoff)).ok()?;
        f.read_exact(&mut table).ok()?;
        Some(Sections { f, table, entry, count })
    }

    /// (type, flags, address, offset, size, link)
    fn section(&self, i: usize) -> Option<(u32, u64, u64, u64, u64, usize)> {
        if i >= self.count {
            return None;
        }
        let h = &self.table[i * self.entry..(i + 1) * self.entry];
        let u32_at = |at: usize| Some(u32::from_le_bytes(h.get(at..at + 4)?.try_into().ok()?));
        let u64_at = |at: usize| Some(u64::from_le_bytes(h.get(at..at + 8)?.try_into().ok()?));
        Some((u32_at(4)?, u64_at(8)?, u64_at(0x10)?, u64_at(0x18)?, u64_at(0x20)?, u32_at(0x28)? as usize))
    }

    fn read(&mut self, offset: u64, size: u64) -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut v = vec![0u8; size as usize];
        self.f.seek(SeekFrom::Start(offset)).ok()?;
        self.f.read_exact(&mut v).ok()?;
        Some(v)
    }

    /// The symbols of the sections of this type: (name, value, size, info, section index)
    fn symbols(&mut self, kind: u32) -> Option<Vec<(String, u64, u64, u8, usize)>> {
        let mut out = Vec::new();
        for i in 0..self.count {
            let (t, _, _, offset, size, link) = self.section(i)?;
            if t != kind {
                continue;
            }
            let (_, _, _, str_offset, str_size, _) = self.section(link)?;
            let symbols = self.read(offset, size)?;
            let strings = self.read(str_offset, str_size)?;
            for k in 1..symbols.len() / 24 {
                let s = &symbols[k * 24..k * 24 + 24];
                let name = u32::from_le_bytes(s[0..4].try_into().ok()?) as usize;
                let shndx = u16::from_le_bytes(s[6..8].try_into().ok()?) as usize;
                if shndx == 0 || name == 0 {
                    continue;
                }
                let rest = strings.get(name..)?;
                let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                out.push((
                    String::from_utf8_lossy(&rest[..end]).into_owned(),
                    u64::from_le_bytes(s[8..16].try_into().ok()?),
                    u64::from_le_bytes(s[16..24].try_into().ok()?),
                    s[4],
                    shndx,
                ));
            }
        }
        Some(out)
    }
}

/// The names a program exports to the libraries it loads, and one function of them to find the
/// program's own addresses by: (its name, its address in the file)
pub fn elf_exports(path: &Path) -> Option<(BTreeSet<String>, Option<(String, u64)>)> {
    let mut sections = Sections::open(path)?;
    let symbols = sections.symbols(11)?;
    let is_global_func = |(_, value, _, info, _): &&(String, u64, u64, u8, usize)| {
        info & 0xf == 2 && info >> 4 == 1 && *value != 0
    };
    // Prefer a CRT/runtime symbol that only lives in the host executable and can never be defined
    // inside a swapped `.so` (otherwise PC-relative `lea anchor(%rip)` in `stubs.o` resolves to
    // the `.so`'s own copy instead of the host executable's address, causing SIGSEGV).
    let anchor = ["_start", "__huss_on_swap_register", "rust_eh_personality", "main"]
        .into_iter()
        .find_map(|preferred| {
            symbols
                .iter()
                .find(|s| is_global_func(s) && s.0 == preferred)
                .map(|(n, v, ..)| (n.clone(), *v))
        })
        .or_else(|| {
            symbols
                .iter()
                .find(|s| is_global_func(s))
                .map(|(n, v, ..)| (n.clone(), *v))
        });
    Some((symbols.into_iter().map(|s| s.0).collect(), anchor))
}

/// The symbol table of the program kept in memory by the hash of the names, so that the symbols
/// a library asks for are found without reading the names of all of them again
pub struct SymIndex {
    sections: Sections,
    symtab: Vec<u8>,
    by_hash: Vec<(u64, u32)>,
    str_offset: u64,
}

fn name_hash(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &c in b {
        h ^= c as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl SymIndex {
    pub fn build(path: &Path) -> Option<SymIndex> {
        use std::io::{Read, Seek, SeekFrom};
        let mut sections = Sections::open(path)?;
        let mut found = None;
        for i in 0..sections.count {
            let (t, _, _, offset, size, link) = sections.section(i)?;
            if t == 2 {
                found = Some((offset, size, link));
                break;
            }
        }
        let (offset, size, link) = found?;
        let (_, _, _, str_offset, str_size, _) = sections.section(link)?;
        let symtab = sections.read(offset, size)?;
        let mut order: Vec<(u32, u32)> = Vec::with_capacity(symtab.len() / 24);
        for k in 1..symtab.len() / 24 {
            let s = &symtab[k * 24..k * 24 + 24];
            let name = u32::from_le_bytes(s[0..4].try_into().ok()?);
            let shndx = u16::from_le_bytes(s[6..8].try_into().ok()?);
            if shndx != 0 && name != 0 {
                order.push((name, k as u32));
            }
        }
        order.sort_unstable();
        let mut by_hash = Vec::with_capacity(order.len());
        let chunk: u64 = 16 << 20;
        let mut base: u64 = 0;
        let mut buf: Vec<u8> = Vec::new();
        let mut at = 0;
        while at < order.len() {
            if buf.is_empty() || (order[at].0 as u64) >= base + buf.len() as u64 {
                base = order[at].0 as u64;
                let want = chunk.min(str_size.saturating_sub(base));
                buf.resize(want as usize, 0);
                sections.f.seek(SeekFrom::Start(str_offset + base)).ok()?;
                sections.f.read_exact(&mut buf).ok()?;
            }
            let rel = (order[at].0 as u64 - base) as usize;
            match buf[rel..].iter().position(|&b| b == 0) {
                Some(end) => {
                    by_hash.push((name_hash(&buf[rel..rel + end]), order[at].1));
                    at += 1;
                }
                None => {
                    base = order[at].0 as u64;
                    let want = chunk.min(str_size.saturating_sub(base));
                    buf.resize(want as usize, 0);
                    sections.f.seek(SeekFrom::Start(str_offset + base)).ok()?;
                    sections.f.read_exact(&mut buf).ok()?;
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    by_hash.push((name_hash(&buf[..end]), order[at].1));
                    at += 1;
                    buf.clear();
                }
            }
        }
        by_hash.sort_unstable();
        Some(SymIndex { sections, symtab, by_hash, str_offset })
    }

    fn name_of(&mut self, name_off: u32) -> Option<String> {
        use std::io::{Read, Seek, SeekFrom};
        let mut out = Vec::new();
        let mut at = self.str_offset + name_off as u64;
        loop {
            let mut part = [0u8; 256];
            self.sections.f.seek(SeekFrom::Start(at)).ok()?;
            let n = self.sections.f.read(&mut part).ok()?;
            if n == 0 {
                break;
            }
            match part[..n].iter().position(|&b| b == 0) {
                Some(end) => {
                    out.extend_from_slice(&part[..end]);
                    break;
                }
                None => out.extend_from_slice(&part[..n]),
            }
            at += n as u64;
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    }

    pub fn lookup(&mut self, wanted: &BTreeSet<String>) -> Option<std::collections::BTreeMap<String, HostSymbol>> {
        let mut hits: Vec<(u32, String)> = Vec::new();
        for name in wanted {
            let h = name_hash(name.as_bytes());
            let first = self.by_hash.partition_point(|&(x, _)| x < h);
            let mut i = first;
            while i < self.by_hash.len() && self.by_hash[i].0 == h {
                let idx = self.by_hash[i].1;
                let off = u32::from_le_bytes(self.symtab[idx as usize * 24..idx as usize * 24 + 4].try_into().ok()?);
                if self.name_of(off)? == *name {
                    hits.push((idx, name.clone()));
                }
                i += 1;
            }
        }
        hits.sort();
        let mut out = std::collections::BTreeMap::new();
        for (idx, name) in hits {
            let s = &self.symtab[idx as usize * 24..idx as usize * 24 + 24];
            let info = s[4];
            let shndx = u16::from_le_bytes(s[6..8].try_into().ok()?) as usize;
            let value = u64::from_le_bytes(s[8..16].try_into().ok()?);
            let size = u64::from_le_bytes(s[16..24].try_into().ok()?);
            if (info >> 4 == 0 && out.contains_key(&name)) || shndx >= 0xff00 {
                continue;
            }
            let (kind, flags, addr, offset, _, _) = self.sections.section(shndx)?;
            let sym_kind = info & 0xf;
            let func = sym_kind == 2 || (sym_kind == 0 && flags & 4 != 0);
            let tls = sym_kind == 6;
            let variable = tls || flags & 1 != 0 || kind == 8;
            let bytes = if func || variable || size == 0 || size > 1 << 20 {
                Vec::new()
            } else {
                self.sections.read(offset + value.saturating_sub(addr), size).unwrap_or_default()
            };
            out.insert(name, HostSymbol { value, size, func, variable, tls, bytes });
        }
        Some(out)
    }
}

/// What the program defines under the wanted names, from its symbol table
pub fn elf_lookup(
    path: &Path,
    wanted: &BTreeSet<String>,
) -> Option<std::collections::BTreeMap<String, HostSymbol>> {
    let mut sections = Sections::open(path)?;
    let symbols = sections.symbols(2)?;
    let mut out = std::collections::BTreeMap::new();
    for (name, value, size, info, shndx) in symbols {
        if !wanted.contains(&name) || (info >> 4 == 0 && out.contains_key(&name)) || shndx >= 0xff00 {
            continue;
        }
        let (kind, flags, addr, offset, _, _) = sections.section(shndx)?;
        let sym_kind = info & 0xf;
        let func = sym_kind == 2 || (sym_kind == 0 && flags & 4 != 0);
        let tls = sym_kind == 6;
        let variable = tls || flags & 1 != 0 || kind == 8;
        let bytes = if func || variable || size == 0 || size > 1 << 20 {
            Vec::new()
        } else {
            sections.read(offset + value.saturating_sub(addr), size).unwrap_or_default()
        };
        out.insert(name, HostSymbol { value, size, func, variable, tls, bytes });
    }
    Some(out)
}

/// Like [`elf_unshare`], but allows objects that contain unshareable local/TLS statics as long as
/// the caller verifies after `--gc-sections` that none of `scan.unshareable_names` survived into
/// the linked `.so` (e.g. `mio`'s `NEXT_ID` sitting in an unrelated section of the same CGU).
pub fn elf_unshare_for_gc(
    d: &[u8],
    known: Option<&BTreeSet<String>>,
) -> Result<(Vec<u8>, Scan), String> {
    let mut copy = d.to_vec();
    let scan = elf_symbols_inner(&mut copy, true, known, true).ok_or("unreadable object")?;
    Ok((copy, scan))
}

pub fn elf_scan(d: &[u8]) -> Option<Scan> {
    let mut copy = d.to_vec();
    elf_symbols(&mut copy, false, None)
}

/// The object itself, or `Err` when it defines a mutable static: a library linked from it would
/// have a second copy of the variable, and code of the app can't be made to share it
pub fn elf_unshare(d: &[u8], known: Option<&BTreeSet<String>>) -> Result<(Vec<u8>, Scan), String> {
    let mut copy = d.to_vec();
    let scan = elf_symbols(&mut copy, true, known).ok_or("unreadable object")?;
    if scan.unshareable {
        let name = scan.reasons.first().cloned().unwrap_or_default();
        return Err(format!("the crate has a private mutable static {name}"));
    }
    Ok((copy, scan))
}

/// A faster linker than the default one for the `.so` of a swap, when the machine has it
pub fn fast_linker() -> Option<&'static str> {
    static FOUND: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        ["mold", "lld"].into_iter().find(|name| {
            let bin = if *name == "lld" { "ld.lld" } else { "mold" };
            Command::new(bin).arg("--version").output().is_ok_and(|o| o.status.success())
        })
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn unshared_thread_local_helpers_are_gc_d_in_shared_link() {
        let dir = std::env::temp_dir().join(format!("huss_elf_tl_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src = dir.join("lib.rs");
        std::fs::write(
            &src,
            r#"
#[unsafe(export_name = "__yawn_s_test_EXISTING_0")]
pub static EXISTING: ::std::thread::LocalKey<::std::cell::Cell<bool>> = {
    ::std::thread_local! {
        static __HUSS_TL_INNER: ::std::cell::Cell<bool> = const { ::std::cell::Cell::new(false) };
    }
    __HUSS_TL_INNER
};

#[unsafe(export_name = "__yawn_s_test_EXISTING_DROP_0")]
pub static EXISTING_DROP: ::std::thread::LocalKey<::std::cell::RefCell<Vec<u64>>> = {
    ::std::thread_local! {
        static __HUSS_TL_INNER: ::std::cell::RefCell<Vec<u64>> = const { ::std::cell::RefCell::new(Vec::new()) };
    }
    __HUSS_TL_INNER
};

#[unsafe(export_name = "__yawn_s_test_ADDED_0")]
pub static ADDED: ::std::thread::LocalKey<::std::cell::Cell<bool>> = {
    ::std::thread_local! {
        static __HUSS_TL_INNER: ::std::cell::Cell<bool> = const { ::std::cell::Cell::new(false) };
    }
    __HUSS_TL_INNER
};

#[unsafe(no_mangle)]
pub extern "C" fn use_both() -> bool {
    EXISTING.with(|c| c.get())
        || EXISTING_DROP.with(|v| !v.borrow().is_empty())
        || ADDED.with(|c| c.get())
}
"#,
        )
        .unwrap();

        let rlib = dir.join("libtl_ov.rlib");
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--crate-type=lib",
                "--crate-name=tl_ov",
                "-C",
                "metadata=ov",
                "-C",
                "relocation-model=pic",
                "-C",
                "opt-level=0",
                "-o",
            ])
            .arg(&rlib)
            .arg(&src)
            .status()
            .unwrap();
        assert!(status.success(), "rustc failed");

        let data = std::fs::read(&rlib).unwrap();
        let known: BTreeSet<String> = [
            "__yawn_s_test_EXISTING_0".to_string(),
            "__yawn_s_test_EXISTING_DROP_0".to_string(),
        ]
        .into_iter()
        .collect();
        let mut objs = Vec::new();
        for (i, (_, body)) in ar_objects(&data).into_iter().enumerate() {
            let (unshared, _scan) = elf_unshare(body, Some(&known)).unwrap();
            let obj_path = dir.join(format!("{i}.o"));
            std::fs::write(&obj_path, unshared).unwrap();
            objs.push(obj_path);
        }

        let so = dir.join("out.so");
        let link = Command::new("cc")
            .args(["-shared", "-Wl,-Bsymbolic", "-Wl,--gc-sections", "-o"])
            .arg(&so)
            .args(&objs)
            .output()
            .unwrap();
        assert!(link.status.success(), "link failed: {}", String::from_utf8_lossy(&link.stderr));

        let undef = elf_dynsym_undef(&so).unwrap();
        assert!(
            undef.contains("__yawn_s_test_EXISTING_0"),
            "existing LocalKey should remain undefined to bind to host: {undef:?}"
        );
        assert!(
            !undef.iter().any(|s| s.contains("__HUSS_TL_INNER")),
            "unshared thread_local! helper should be GC'd so no __HUSS_TL_INNER TLS symbol leaks: {undef:?}"
        );
        let defined = elf_names(&so, "__yawn_s_").unwrap();
        assert!(
            defined.contains("__yawn_s_test_ADDED_0"),
            "new LocalKey should stay defined in the shared library: {defined:?}"
        );

        // Also verify with `mold` when installed: mold --gc-sections leaves unreferenced
        // SHN_UNDEF entries in `.dynsym`, which `elf_dynsym_undef` must ignore.
        if Command::new("mold").arg("--version").output().is_ok_and(|o| o.status.success()) {
            let so_mold = dir.join("out_mold.so");
            let link = Command::new("mold")
                .args(["-shared", "-Bsymbolic", "--gc-sections", "-o"])
                .arg(&so_mold)
                .args(&objs)
                .output()
                .unwrap();
            assert!(
                link.status.success(),
                "mold link failed: {}",
                String::from_utf8_lossy(&link.stderr)
            );
            let undef = elf_dynsym_undef(&so_mold).unwrap();
            assert!(
                undef.contains("__yawn_s_test_EXISTING_0"),
                "mold: existing LocalKey should remain undefined to bind to host: {undef:?}"
            );
            assert!(
                !undef.iter().any(|s| s.contains("__HUSS_TL_INNER")),
                "mold: unreferenced __HUSS_TL_INNER in .dynsym must not be reported: {undef:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
