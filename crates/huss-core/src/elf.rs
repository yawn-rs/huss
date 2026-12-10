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

/// Walks the symbols of a 64 bit ELF object; with `rewrite` the mutable statics become undefined
pub fn elf_symbols(d: &mut [u8], rewrite: bool, known: Option<&BTreeSet<String>>) -> Option<Scan> {
    if d.get(..4)? != b"\x7fELF" || d.get(4) != Some(&2) {
        return None;
    }
    let (shoff, shentsize, shnum, shstrndx) = {
        let e = Elf { d };
        (e.u64(0x28)?, e.u16(0x3a)?, e.u16(0x3c)?, e.u16(0x3e)?)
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
    for (_, kind, offset, size, link) in sections.iter().filter(|s| s.1 == 2) {
        let _ = kind;
        let e = Elf { d };
        let strtab = sections.get(*link)?.2;
        for i in 1..size / 24 {
            let at = offset + i * 24;
            let name = e.u32(at)?;
            let info = *d.get(at + 4)?;
            let shndx = e.u16(at + 6)?;
            let (bind, kind) = (info >> 4, info & 0xf);
            if matches!(kind, 3 | 4) || name == 0 {
                continue;
            }
            let n = e.cstr(strtab + name);
            if bind == 0 {
                if kind == 6 && shndx != 0 {
                    scan.unshareable = true;
                    scan.reasons.push(format!("tls {n}"));
                }
                if shndx != 0
                    && shndx < 0xff00
                    && sections.get(shndx).is_some_and(|s| writable_segment(&s.0))
                    && kind == 1
                    && !is_registration(&n)
                {
                    scan.unshareable = true;
                    scan.reasons.push(format!("local {} in {}", n, sections[shndx].0));
                }
                continue;
            }
            if shndx == 0 {
                scan.undefined.insert(n);
            } else {
                if n.contains("__yawn_b") && kind == 2 {
                    exports.push(at);
                }
                scan.defined.insert(n.clone());
                if shndx < 0xff00 && sections.get(shndx).is_some_and(|s| writable_segment(&s.0)) {
                    if kind == 6
                        || sections[shndx].0.starts_with(".tbss")
                        || sections[shndx].0.starts_with(".tdata")
                    {
                        scan.unshareable = true;
                        scan.reasons.push(format!("tls {n}"));
                    } else if kind == 1 && !n.starts_with("DW.ref.") {
                        let new_here =
                            n.starts_with("__yawn_s_") && known.is_some_and(|k| !k.contains(&n));
                        // a tracing callsite or inventory registry is a static of the crate that
                        // its other objects refer to by a hidden symbol, which the program does
                        // not export: a copy in the library is as good as the program's
                        let callsite = n.ends_with("__CALLSITE") || n.ends_with("___CALLSITE");
                        let inventory_reg = n.contains("9inventory") && n.ends_with("8REGISTRY");
                        scan.writable.insert(n);
                        if !new_here && !callsite && !inventory_reg {
                            patches.push(at);
                        }
                    }
                }
            }
        }
    }
    if rewrite {
        // the code of a generic function is found by the symbol of its instance, which a library
        // keeps hidden unless told otherwise
        for at in exports {
            d[at + 5] &= !3;
        }
        for at in patches {
            d[at + 6..at + 8].copy_from_slice(&0u16.to_le_bytes());
            d[at + 8..at + 24].fill(0);
        }
    }
    Some(scan)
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
        let mut symbols = vec![0u8; size];
        f.seek(SeekFrom::Start(offset as u64)).ok()?;
        f.read_exact(&mut symbols).ok()?;
        let mut strings = vec![0u8; str_size];
        f.seek(SeekFrom::Start(str_offset as u64)).ok()?;
        f.read_exact(&mut strings).ok()?;
        for k in 1..size / 24 {
            let at = k * 24;
            let (name, shndx) = (u32_at(&symbols, at)?, u16_at(&symbols, at + 6)?);
            if shndx == 0 || name == 0 {
                continue;
            }
            let rest = strings.get(name..)?;
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            if rest[..end].starts_with(prefix.as_bytes()) {
                out.insert(String::from_utf8_lossy(&rest[..end]).into_owned());
            }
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
    let anchor = symbols
        .iter()
        .find(|(_, value, _, info, _)| info & 0xf == 2 && info >> 4 == 1 && *value != 0)
        .map(|(n, v, ..)| (n.clone(), *v));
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
            let variable = sym_kind == 6 || flags & 1 != 0 || kind == 8;
            let bytes = if func || variable || size == 0 || size > 1 << 20 {
                Vec::new()
            } else {
                self.sections.read(offset + value.saturating_sub(addr), size).unwrap_or_default()
            };
            out.insert(name, HostSymbol { value, size, func, variable, bytes });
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
        let variable = sym_kind == 6 || flags & 1 != 0 || kind == 8;
        let bytes = if func || variable || size == 0 || size > 1 << 20 {
            Vec::new()
        } else {
            sections.read(offset + value.saturating_sub(addr), size).unwrap_or_default()
        };
        out.insert(name, HostSymbol { value, size, func, variable, bytes });
    }
    Some(out)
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
