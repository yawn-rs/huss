use crate::analyze::{Analysis, ModPath, Plan, Resolved};
use crate::{Decl, Module};
use proc_macro2::{TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// A crate of the split
#[derive(Debug, Clone)]
pub struct Crate {
    pub name: String,
    /// The file to compile
    pub root_file: PathBuf,
    /// Names of the crates it uses
    pub deps: Vec<String>,
    /// Whether it is the crate the others were cut out of
    pub is_root: bool,
    /// The modules it holds
    pub units: Vec<String>,
    /// The files of the crate as it was before the split
    pub files: Vec<PathBuf>,
}

fn is_test_cfg(attrs: &[syn::Attribute]) -> bool {
    use quote::ToTokens;
    attrs.iter().any(|a| a.path().is_ident("cfg") && a.to_token_stream().to_string().contains("test"))
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

struct Lines {
    starts: Vec<usize>,
}

impl Lines {
    fn new(text: &str) -> Lines {
        let mut starts = vec![0];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        Lines { starts }
    }

    /// The byte offset of a line (from 1) and a column (in characters, from 0)
    fn offset(&self, text: &str, line: usize, col: usize) -> usize {
        let start = *self.starts.get(line - 1).unwrap_or(&text.len());
        let rest = &text[start..];
        start + rest.char_indices().nth(col).map(|(i, _)| i).unwrap_or(rest.len())
    }
}

fn literal_str(t: &TokenTree) -> Option<String> {
    let TokenTree::Literal(l) = t else { return None };
    let text = l.to_string();
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.to_string())
}

fn walk_tokens(
    ts: TokenStream,
    dir: &Path,
    lines: &Lines,
    text: &str,
    edits: &mut Vec<(usize, usize, String)>,
    module_level: bool,
) {
    let trees: Vec<TokenTree> = ts.into_iter().collect();
    let abs = |rel: &str| -> String {
        let p = Path::new(rel);
        let full = if p.is_absolute() { p.to_path_buf() } else { dir.join(p) };
        format!("\"{}\"", full.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""))
    };
    let span_of = |t: &TokenTree| {
        let s = t.span();
        (
            lines.offset(text, s.start().line, s.start().column),
            lines.offset(text, s.end().line, s.end().column),
        )
    };
    let mut i = 0;
    while i < trees.len() {
        match &trees[i] {
            TokenTree::Ident(id) if id == "use" && module_level => {
                let public = match i.checked_sub(1).map(|j| &trees[j]) {
                    Some(TokenTree::Ident(p)) if p == "pub" => true,
                    Some(TokenTree::Group(g))
                        if g.delimiter() == proc_macro2::Delimiter::Parenthesis =>
                    {
                        i >= 2 && matches!(&trees[i - 2], TokenTree::Ident(p) if p == "pub")
                    }
                    _ => false,
                };
                if !public {
                    let (a, _) = span_of(&trees[i]);
                    edits.push((a, a, "pub ".into()));
                }
            }
            TokenTree::Ident(id)
                if module_level
                    && matches!(
                        id.to_string().as_str(),
                        "fn" | "struct" | "enum" | "trait" | "type" | "const" | "static" | "mod"
                    ) =>
            {
                let next_is = |names: &[&str]| {
                    matches!(trees.get(i + 1), Some(TokenTree::Ident(n)) if names.contains(&n.to_string().as_str()))
                };
                let skip = (id == "const" && next_is(&["fn", "unsafe", "async", "extern", "_"]))
                    || (id == "mod" && !matches!(trees.get(i + 1), Some(TokenTree::Ident(_))))
                    || (id == "static" && next_is(&["_"]));
                if !skip {
                    let mut at = i;
                    while at > 0 {
                        let before = &trees[at - 1];
                        let modifier = match before {
                            TokenTree::Ident(m) => matches!(
                                m.to_string().as_str(),
                                "async" | "const" | "unsafe" | "extern" | "default" | "safe"
                            ),
                            TokenTree::Literal(_) => {
                                at >= 2 && matches!(&trees[at - 2], TokenTree::Ident(m) if m == "extern")
                            }
                            _ => false,
                        };
                        if !modifier {
                            break;
                        }
                        at -= 1;
                    }
                    let public = match at.checked_sub(1).map(|j| &trees[j]) {
                        Some(TokenTree::Ident(p)) if p == "pub" => true,
                        Some(TokenTree::Group(g)) if g.delimiter() == proc_macro2::Delimiter::Parenthesis => {
                            at >= 2 && matches!(&trees[at - 2], TokenTree::Ident(p) if p == "pub")
                        }
                        _ => false,
                    };
                    // `type x = ..` after `impl`-less trait contexts is not module level; a `fn`
                    // after `->`/`:` would be a type (`fn(u8)`), which no item is
                    let after_punct = matches!(at.checked_sub(1).map(|j| &trees[j]), Some(TokenTree::Punct(p)) if p.as_char() != ';');
                    if !public && !after_punct {
                        let (a, _) = span_of(&trees[at]);
                        edits.push((a, a, "pub ".into()));
                    }
                }
            }
            TokenTree::Ident(id) if id == "pub" => {
                if let Some(TokenTree::Group(g)) = trees.get(i + 1)
                    && g.delimiter() == proc_macro2::Delimiter::Parenthesis
                {
                    let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                    let restricted = match inner.first() {
                        Some(TokenTree::Ident(x)) if x == "in" => true,
                        Some(TokenTree::Ident(x)) if inner.len() == 1 => {
                            x == "crate" || x == "super" || x == "self"
                        }
                        _ => false,
                    };
                    if restricted {
                        let (a, b) = span_of(&trees[i + 1]);
                        edits.push((a, b, String::new()));
                    }
                }
            }
            TokenTree::Ident(id)
                if (id == "include_str" || id == "include_bytes" || id == "include")
                    && matches!(trees.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!') =>
            {
                if let Some(TokenTree::Group(g)) = trees.get(i + 2) {
                    let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                    if inner.len() == 1
                        && let Some(rel) = literal_str(&inner[0])
                    {
                        let (a, b) = span_of(&inner[0]);
                        edits.push((a, b, abs(&rel)));
                    }
                }
            }
            TokenTree::Punct(p) if p.as_char() == '#' => {
                let at = if matches!(trees.get(i + 1), Some(TokenTree::Punct(q)) if q.as_char() == '!') { i + 2 } else { i + 1 };
                if let Some(TokenTree::Group(g)) = trees.get(at)
                    && g.delimiter() == proc_macro2::Delimiter::Bracket
                {
                    let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                    if inner.len() == 3
                        && matches!(&inner[0], TokenTree::Ident(x) if x == "path")
                        && matches!(&inner[1], TokenTree::Punct(q) if q.as_char() == '=')
                        && let Some(rel) = literal_str(&inner[2])
                    {
                        let (a, b) = span_of(&inner[2]);
                        edits.push((a, b, abs(&rel)));
                    }
                }
            }
            _ => {}
        }
        if let TokenTree::Group(g) = &trees[i] {
            let is_mod_body = g.delimiter() == proc_macro2::Delimiter::Brace
                && i >= 2
                && matches!(&trees[i - 2], TokenTree::Ident(m) if m == "mod")
                && matches!(&trees[i - 1], TokenTree::Ident(_));
            walk_tokens(g.stream(), dir, lines, text, edits, is_mod_body);
        }
        i += 1;
    }
}

/// `pub(crate)` and its kin become `pub` (what is shared across the crates of a split has to be),
/// and the paths of `include_str!` and `#[path]` become absolute because the file moved
pub fn rewrite_text(text: &str, original: &Path) -> String {
    use std::hash::{Hash, Hasher};
    thread_local! {
        static MEMO: std::cell::RefCell<std::collections::HashMap<(PathBuf, u64), String>> = Default::default();
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    let key = (original.to_path_buf(), hasher.finish());
    if let Some(done) = MEMO.with(|m| m.borrow().get(&key).cloned()) {
        return done;
    }
    let out = rewrite_text_now(text, original);
    MEMO.with(|m| m.borrow_mut().insert(key, out.clone()));
    out
}

fn rewrite_text_now(text: &str, original: &Path) -> String {
    let Ok(ts) = text.parse::<TokenStream>() else { return text.to_string() };
    let lines = Lines::new(text);
    let abs_original = if original.is_absolute() {
        original.to_path_buf()
    } else {
        std::env::current_dir().map(|cwd| cwd.join(original)).unwrap_or_else(|_| original.to_path_buf())
    };
    let dir = abs_original.parent().unwrap_or(Path::new("."));
    let mut edits = Vec::new();
    walk_tokens(ts, dir, &lines, text, &mut edits, true);
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = text.to_string();
    let mut last = usize::MAX;
    for (a, b, r) in edits {
        if b > last || a > b || b > out.len() {
            continue;
        }
        out.replace_range(a..b, &r);
        last = a;
    }
    out
}

/// The text with each of the given ranges turned into spaces, so the lines and columns of the rest stay
fn blank(text: &str, ranges: &[((usize, usize), (usize, usize))]) -> String {
    let lines = Lines::new(text);
    let mut out = text.to_string();
    let mut offsets: Vec<(usize, usize)> = ranges
        .iter()
        .map(|(s, e)| (lines.offset(text, s.0, s.1), lines.offset(text, e.0, e.1)))
        .collect();
    offsets.sort();
    for (a, b) in offsets.into_iter().rev() {
        let blanked: String = text[a..b].chars().map(|c| if c == '\n' { '\n' } else { ' ' }).collect();
        out.replace_range(a..b, &blanked);
    }
    out
}

struct Gen<'a> {
    root: &'a Module,
    a: &'a Analysis,
    p: &'a Plan,
    names: Vec<String>,
    unit_group: Vec<usize>,
    copies: BTreeMap<PathBuf, PathBuf>,
    out: PathBuf,
    /// The crate is a program: its `main` is public in the crate that holds it, and the crate the
    /// others were cut out of calls it
    bin: bool,
}

fn module_at<'a>(root: &'a Module, p: &[String]) -> Option<&'a Module> {
    let mut m = root;
    for s in p {
        m = m.children.iter().find(|c| &c.name == s)?;
    }
    Some(m)
}

impl Gen<'_> {
    /// The `#[cfg]` attributes that switch the module of a unit on, with those of the modules
    /// above it
    fn cfg_of(&self, unit: usize) -> String {
        use quote::ToTokens;
        let path = &self.a.units[unit].path;
        let mut out = String::new();
        for n in 1..=path.len() {
            if let Some(m) = module_at(self.root, &path[..n]) {
                for a in m.attrs.iter().filter(|a| a.path().is_ident("cfg")) {
                    out.push_str(&a.to_token_stream().to_string());
                    out.push(' ');
                }
            }
        }
        out
    }

    fn unit_at(&self, path: &[String], own: bool) -> Option<usize> {
        self.a.units.iter().position(|u| u.own == own && u.path == path)
    }

    fn crate_path(&self, group: usize, path: &[String]) -> String {
        let mut s = format!("::{}", self.names[group]);
        for seg in path {
            s.push_str("::");
            s.push_str(seg);
        }
        s
    }

    /// Whether the crate holds or uses anything at or below `path`
    fn present(&self, k: usize, needed: &BTreeSet<usize>, path: &[String]) -> bool {
        self.a.units.iter().enumerate().any(|(i, u)| {
            u.path.starts_with(path) && (self.unit_group[i] == k || needed.contains(&i))
        })
    }

    fn decl_for(
        &self,
        k: usize,
        needed: &BTreeSet<usize>,
        used: &BTreeSet<(ModPath, String)>,
        parent: &[String],
        d: &Decl,
        tail: &mut String,
    ) -> Result<(), String> {
        let mut cp = parent.to_vec();
        cp.push(d.name.clone());
        let attrs = d.attrs.clone();
        if let Some(u) = self.unit_at(&cp, false) {
            if self.unit_group[u] == k {
                let target = self.copies.get(&d.file).ok_or("file not copied")?;
                let _ = writeln!(tail, "{attrs} #[path = {:?}] pub mod {};", target.to_string_lossy(), d.name);
            } else if needed.contains(&u) {
                let _ = writeln!(tail, "{attrs} pub use {};", self.crate_path(self.unit_group[u], &cp));
            }
            return Ok(());
        }
        if self.unit_at(&cp, true).is_some() && self.present(k, needed, &cp) {
            let body = self.body(k, needed, used, &cp)?;
            match body {
                Body::File(file) => {
                    let _ = writeln!(tail, "{attrs} #[path = {:?}] pub mod {};", file.to_string_lossy(), d.name);
                }
                Body::Inline(text) => {
                    let _ = writeln!(tail, "{attrs} pub mod {} {{\n{text}\n}}", d.name);
                }
            }
        }
        Ok(())
    }

    /// What replaces the module at `path` in crate `k`
    fn body(
        &self,
        k: usize,
        needed: &BTreeSet<usize>,
        used: &BTreeSet<(ModPath, String)>,
        path: &[String],
    ) -> Result<Body, String> {
        let m = module_at(self.root, path).ok_or("no such module")?;
        let own = self.unit_at(path, true).ok_or("not a cut module")?;
        let mut tail = String::new();
        let direct: Vec<&Decl> = m
            .decls
            .iter()
            .filter(|d| m.children.iter().any(|c| !c.inline && c.name == d.name && c.file == d.file))
            .collect();
        if m.decls.len() != direct.len() {
            return Err(format!("`{}` has a `mod x;` inside an inline module", path.join("::")));
        }
        for d in &direct {
            self.decl_for(k, needed, used, path, d, &mut tail)?;
        }
        if self.unit_group[own] == k {
            let ranges: Vec<_> = direct.iter().map(|d| (d.start, d.end)).collect();
            let mut text = rewrite_text(&blank(&m.source, &ranges), &m.file);
            if self.bin && path.is_empty() {
                text = publicize_main(&text);
            }
            let unit = if path.is_empty() { "root".to_string() } else { sanitize(&path.join("_")) };
            // a directory of its own, so that what two modules embed under one name stays apart
            let dir = self.out.join(&self.names[k]).join(&unit);
            let file = dir.join(format!("own_{unit}.rs"));
            let mut full = text;
            full.push('\n');
            full.push_str(&self.synth(k, needed, used, path));
            full.push_str(&tail);
            if path.is_empty() {
                for &u in needed {
                    for name in &self.a.units[u].defs.exported_macros {
                        let _ = writeln!(full, "{}pub use {}::{name};", self.cfg_of(u), self.crate_path(self.unit_group[u], &[]));
                    }
                }
            }
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            if let Some(from) = m.file.parent() {
                link_assets(from, &dir)?;
            }
            write_if_changed(&file, &full)?;
            return Ok(Body::File(file));
        }
        let mut text = String::new();
        if path.is_empty() {
            for attr in &m.attrs {
                use quote::ToTokens;
                let _ = writeln!(text, "{}", attr.to_token_stream());
            }
        }
        if needed.contains(&own) {
            let _ = writeln!(text, "pub use {}::*;", self.crate_path(self.unit_group[own], path));
        }
        text.push_str(&self.replicate(used, path));
        text.push_str(&self.synth(k, needed, used, path));
        text.push_str(&tail);
        if path.is_empty() {
            for &u in needed {
                for name in &self.a.units[u].defs.exported_macros {
                    let _ = writeln!(text, "{}pub use {}::{name};", self.cfg_of(u), self.crate_path(self.unit_group[u], &[]));
                }
            }
        }
        if path.is_empty() && self.bin && k == self.p.groups.len() {
            if let Some(sig) = main_signature(self.root) {
                let _ = writeln!(
                    text,
                    "pub fn main() {sig} {{ {}::main() }}",
                    self.crate_path(self.unit_group[self.unit_at(&[], true).unwrap_or(0)], &[])
                );
            }
        }
        if path.is_empty() {
            let file = self.out.join(&self.names[k]).join("lib.rs");
            std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
            write_if_changed(&file, &text)?;
            return Ok(Body::File(file));
        }
        Ok(Body::Inline(text))
    }

    /// The modules below `prefix` that the crate does not hold but whose `use` declarations its
    /// paths go through, written with just those declarations
    fn synth(
        &self,
        k: usize,
        needed: &BTreeSet<usize>,
        used: &BTreeSet<(ModPath, String)>,
        prefix: &[String],
    ) -> String {
        let names: BTreeSet<&String> = used
            .iter()
            .filter(|(at, _)| at.len() > prefix.len() && at.starts_with(prefix))
            .map(|(at, _)| &at[prefix.len()])
            .collect();
        let mut out = String::new();
        for name in names {
            let mut q = prefix.to_vec();
            q.push(name.clone());
            if self.present(k, needed, &q) || module_at(self.root, &q).is_some_and(|m| m.inline) {
                continue;
            }
            let inner = format!("{}{}", self.replicate(used, &q), self.synth(k, needed, used, &q));
            if !inner.trim().is_empty() {
                let _ = writeln!(out, "pub mod {name} {{\n{inner}}}");
            }
        }
        out
    }

    /// The `use` declarations of a module the crate does not hold, as far as the crate needs them,
    /// and of the inline modules below it
    fn replicate(&self, used: &BTreeSet<(ModPath, String)>, path: &[String]) -> String {
        let mut out = String::new();
        for ((at, name), target) in &self.a.aliases {
            if at == path && used.contains(&(at.clone(), name.clone())) {
                let last = target.last().map(String::as_str).unwrap_or("");
                let written = match self.a.resolve(at, target) {
                    Resolved::Here(p) if !p.is_empty() && target.first().is_some_and(|f| f == "crate") => {
                        format!("crate::{}", p.join("::"))
                    }
                    _ => target.join("::"),
                };
                self.a.take_trace();
                if last == name.as_str() && written.rsplit("::").next() == Some(name.as_str()) {
                    let _ = writeln!(out, "pub use {written};");
                } else {
                    let _ = writeln!(out, "pub use {written} as {name};");
                }
            }
        }
        for (at, raw) in &self.a.globs {
            // a glob of another module of the crate that a path went through
            if at == path
                && let Resolved::Here(mut target) = self.a.resolve(at, raw)
            {
                target.pop();
                if used.contains(&(at.clone(), format!("*{}", target.join("::")))) {
                    let _ = writeln!(out, "pub use {};", raw.join("::"));
                    let head = format!("+{}::", target.join("::"));
                    for (_, mark) in used.iter().filter(|(m, n)| m == at && n.starts_with(&head)) {
                        let name = &mark[head.len()..];
                        let _ = writeln!(out, "pub use {}::{name};", raw[..raw.len() - 1].join("::"));
                    }
                }
            }
            if at == path && matches!(self.a.resolve(at, raw), Resolved::External) {
                // `pub use name::*;` where `name` is itself imported in the module
                if raw.len() > 1
                    && let Some(target) = self.a.aliases.get(&(at.clone(), raw[0].clone()))
                    && target.as_slice() != raw.as_slice()
                    && !used.contains(&(at.clone(), raw[0].clone()))
                {
                    let last = target.last().map(String::as_str).unwrap_or("");
                    if last == raw[0].as_str() {
                        let _ = writeln!(out, "pub use {};", target.join("::"));
                    } else {
                        let _ = writeln!(out, "pub use {} as {};", target.join("::"), raw[0]);
                    }
                }
                let _ = writeln!(out, "pub use {};", raw.join("::").replace("::*", "::*"));
            }
        }
        let m = module_at(self.root, path);
        if let Some(m) = m {
            for c in m.children.iter().filter(|c| c.inline && !is_test_cfg(&c.attrs)) {
                let mut q = path.to_vec();
                q.push(c.name.clone());
                let inner = self.replicate(used, &q);
                if !inner.is_empty() {
                    let _ = writeln!(out, "pub mod {} {{\n{inner}}}", c.name);
                }
            }
        }
        out
    }
}

/// The return type of `main`, as written after the parameter list (`-> Result<(), E>` or nothing)
fn main_signature(root: &Module) -> Option<String> {
    use quote::ToTokens;
    root.items.iter().find_map(|i| match i {
        syn::Item::Fn(f) if f.sig.ident == "main" => Some(f.sig.output.to_token_stream().to_string()),
        _ => None,
    })
}

/// Puts `pub` before `fn main` (and its qualifiers) at the top level of the text
fn publicize_main(text: &str) -> String {
    let Ok(ts) = text.parse::<TokenStream>() else { return text.to_string() };
    let trees: Vec<TokenTree> = ts.into_iter().collect();
    let lines = Lines::new(text);
    for (i, t) in trees.iter().enumerate() {
        let (TokenTree::Ident(f), Some(TokenTree::Ident(n))) = (t, trees.get(i + 1)) else { continue };
        if f != "fn" || n != "main" {
            continue;
        }
        let mut start = i;
        while start > 0
            && matches!(&trees[start - 1], TokenTree::Ident(q) if q == "async" || q == "unsafe" || q == "const" || q == "extern")
        {
            start -= 1;
        }
        if start > 0 && matches!(&trees[start - 1], TokenTree::Ident(q) if q == "pub") {
            return text.to_string();
        }
        let s = trees[start].span().start();
        let at = lines.offset(text, s.line, s.column);
        let mut out = text.to_string();
        out.insert_str(at, "pub ");
        return out;
    }
    text.to_string()
}

enum Body {
    File(PathBuf),
    Inline(String),
}

/// Links the files of `from` that are not Rust sources, and those of its directories, to the same
/// places below `to`. A path a macro puts together for `include_bytes!` is read relative to the
/// file it is in and can't be rewritten, so what it names has to be next to the copy too
fn link_assets(from: &Path, to: &Path) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(from) else { return Ok(()) };
    for entry in entries.flatten() {
        let (source, name) = (entry.path(), entry.file_name());
        let hidden = name.to_string_lossy().starts_with('.');
        let Ok(kind) = entry.file_type() else { continue };
        if hidden || name == "target" || source.extension().is_some_and(|x| x == "rs") {
            continue;
        }
        let target = to.join(&name);
        if kind.is_dir() {
            // a real directory: copies of sources may be written into it
            link_assets(&source, &target)?;
            continue;
        }
        if std::fs::read_link(&target).is_ok_and(|to| to == source) {
            continue;
        }
        std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&target);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &target).map_err(|e| e.to_string())?;
        #[cfg(not(unix))]
        std::fs::copy(&source, &target).map(|_| ()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn copy_tree(
    m: &Module,
    src_root: &Path,
    out: &Path,
    copies: &mut BTreeMap<PathBuf, PathBuf>,
    counter: &mut usize,
) -> Result<(), String> {
    for c in &m.children {
        if c.inline {
            // the files of the `mod x;` inside it are copied too
            copy_tree(c, src_root, out, copies, counter)?;
            continue;
        }
        let target = match c.file.strip_prefix(src_root) {
            Ok(rel) => out.join("src").join(rel),
            Err(_) => {
                *counter += 1;
                out.join("ext").join(counter.to_string()).join(c.file.file_name().unwrap_or_default())
            }
        };
        if !copies.contains_key(&c.file) {
            if let (Some(from), Some(to)) = (c.file.parent(), target.parent()) {
                link_assets(from, to)?;
            }
            let stamp = std::fs::metadata(&c.file).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
            let key = (c.file.clone(), target.clone());
            if let Some(stamp) = stamp
                && target.is_file()
                && COPIED.lock().ok().is_some_and(|m| m.get(&key) == Some(&stamp))
            {
                copies.insert(c.file.clone(), target);
                copy_tree(c, src_root, out, copies, counter)?;
                continue;
            }
            let text = std::fs::read_to_string(&c.file).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
            let new = rewrite_text(&pin_children(c, &text, src_root, out), &c.file);
            if std::fs::read_to_string(&target).ok().as_deref() != Some(new.as_str()) {
                std::fs::write(&target, new).map_err(|e| e.to_string())?;
            }
            if let (Some(stamp), Ok(mut m)) = (stamp, COPIED.lock()) {
                m.insert(key, stamp);
            }
            copies.insert(c.file.clone(), target);
        }
        copy_tree(c, src_root, out, copies, counter)?;
    }
    Ok(())
}

/// The text of `m`'s file with `#[path]` on each `mod x;` that has none, naming the copy of its file.
/// The copy is loaded by `#[path]`, and rustc reads the `mod x;` of such a file as it does those of
/// a `mod.rs`: `a.rs` with `mod b;` would look for `b.rs` next to it instead of `a/b.rs`
fn pin_children(m: &Module, text: &str, src_root: &Path, out: &Path) -> String {
    fn declared<'a>(m: &'a Module, found: &mut Vec<&'a Module>) {
        for c in &m.children {
            if c.inline {
                declared(c, found);
            } else {
                found.push(c);
            }
        }
    }
    let mut children = Vec::new();
    declared(m, &mut children);
    let lines = Lines::new(text);
    let mut edits: Vec<(usize, String)> = m
        .decls
        .iter()
        .filter_map(|d| {
            let c = children.iter().find(|c| c.name == d.name && c.file == d.file)?;
            if crate::path_attr(&c.attrs).is_some() {
                return None;
            }
            let rel = c.file.strip_prefix(src_root).ok()?;
            let at = lines.offset(text, d.start.0, d.start.1);
            Some((at, format!("#[path = {:?}] ", out.join("src").join(rel).to_string_lossy())))
        })
        .collect();
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut text = text.to_string();
    for (at, attr) in edits {
        text.insert_str(at, &attr);
    }
    text
}

static COPIED: std::sync::Mutex<BTreeMap<(PathBuf, PathBuf), (std::time::SystemTime, u64)>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Brings the copies of the sources below `out` up to date, for a cut that has not moved
pub fn refresh(root: &Module, out: &Path) -> Result<(), String> {
    let out = &std::path::absolute(out).map_err(|e| e.to_string())?;
    let src_root = root.file.parent().unwrap_or(Path::new("."));
    copy_tree(root, src_root, out, &mut BTreeMap::new(), &mut 0)
}

/// Writes the crates of the split below `out` and says what they are. `pkg` is the name of the crate
/// that was cut (with underscores)
pub fn generate(
    root: &Module,
    a: &Analysis,
    p: &Plan,
    pkg: &str,
    out: &Path,
    bin: bool,
) -> Result<Vec<Crate>, String> {
    let out = &std::path::absolute(out).map_err(|e| e.to_string())?;
    let src_root = root.file.parent().unwrap_or(Path::new("."));
    let mut copies = BTreeMap::new();
    let t0 = std::time::Instant::now();
    copy_tree(root, src_root, out, &mut copies, &mut 0)?;
    if std::env::var_os("YAWN_PROFILE").is_some() {
        crate::profile::push(format!("SIDE-PROF generate copy_tree {:?}", t0.elapsed()));
    }
    let mut names = Vec::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    taken.insert(pkg.to_string());
    for (k, g) in p.groups.iter().enumerate() {
        let name = if k == p.root {
            format!("{pkg}__root")
        } else {
            let first = &a.units[g.units[0]];
            let mut base = format!("{pkg}__{}", sanitize(&first.path.join("_")));
            if g.units.len() > 1 {
                base.push_str("_etc");
            }
            if first.own {
                base.push_str("_own");
            }
            let mut name = base.clone();
            let mut n = 1;
            while !taken.insert(name.clone()) {
                n += 1;
                name = format!("{base}{n}");
            }
            name
        };
        taken.insert(name.clone());
        names.push(name);
    }
    // the crate the others were cut out of: it only names what they hold
    names.push(pkg.to_string());
    let mut unit_group = vec![0; a.units.len()];
    for (k, g) in p.groups.iter().enumerate() {
        for &u in &g.units {
            unit_group[u] = k;
        }
    }
    let gen_ = Gen { root, a, p, names, unit_group, copies, out: out.to_path_buf(), bin };
    let mut crates = Vec::new();
    let facade = p.groups.len();
    for k in 0..=facade {
        let units: Vec<usize> = if k == facade { Vec::new() } else { p.groups[k].units.clone() };
        let in_k: BTreeSet<usize> = units.iter().copied().collect();
        let needed: BTreeSet<usize> = if k == facade {
            (0..a.units.len()).collect()
        } else {
            units
                .iter()
                .flat_map(|&u| gen_.p.edges[u].iter().copied())
                .filter(|j| !in_k.contains(j))
                .collect()
        };
        let used: BTreeSet<(ModPath, String)> = if k == facade {
            a.aliases.keys().cloned().collect()
        } else {
            units.iter().flat_map(|&u| p.used[u].iter().cloned()).collect()
        };
        let Body::File(file) = gen_.body(k, &needed, &used, &[])? else {
            return Err("root is not a file".into());
        };
        let mut deps: BTreeSet<usize> = needed.iter().map(|&j| gen_.unit_group[j]).collect();
        deps.remove(&k);
        crates.push(Crate {
            name: gen_.names[k].clone(),
            root_file: file,
            deps: deps.into_iter().map(|j| gen_.names[j].clone()).collect(),
            is_root: k == facade,
            units: units.iter().map(|&u| a.units[u].name.clone()).collect(),
            files: units
                .iter()
                .flat_map(|&u| {
                    let mut files = Vec::new();
                    if let Some(m) = module_at(root, &a.units[u].path) {
                        if a.units[u].own {
                            files.push(m.file.clone());
                        } else {
                            m.walk(&mut |c| {
                                if !c.inline {
                                    files.push(c.file.clone());
                                }
                            });
                        }
                    }
                    files
                })
                .collect(),
        });
    }
    Ok(crates)
}

fn write_if_changed(file: &Path, text: &str) -> Result<(), String> {
    if std::fs::read_to_string(file).is_ok_and(|old| old == text) {
        return Ok(());
    }
    std::fs::write(file, text).map_err(|e| e.to_string())
}
