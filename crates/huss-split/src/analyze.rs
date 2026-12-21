use crate::Module;
use proc_macro2::{TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet};
use syn::visit::Visit;

pub type ModPath = Vec<String>;

fn is_exported_macro(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("macro_export"))
}

fn has_macro_use(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("macro_use"))
}

/// What one module (not its children) refers to
#[derive(Debug, Default, Clone)]
pub struct Refs {
    /// Paths as written, with the module they are written in
    pub paths: Vec<(ModPath, ModPath)>,
    pub macros: BTreeSet<String>,
    /// Types and traits its impls are for
    pub impls: Vec<(ModPath, Option<ModPath>, Option<ModPath>)>,
    pub pinned: Vec<String>,
    /// Macros invoked, with the names written at the top level of their arguments
    pub invocations: Vec<(ModPath, String, Vec<String>)>,
    /// `macro_rules!` that write `a::b::$name`: the macro and the path before `$name`
    pub templates: Vec<(String, ModPath, ModPath)>,
    /// The paths written in the body of a `macro_rules!`, by macro: its users depend on them
    pub macro_paths: Vec<(String, ModPath)>,
}

/// `use` declarations: the name a module binds, to the path it names
pub type Aliases = BTreeMap<(ModPath, String), ModPath>;

struct Scan<'a> {
    module: ModPath,
    refs: &'a mut Refs,
    aliases: Option<&'a mut Aliases>,
    globs: Option<&'a mut Vec<(ModPath, ModPath)>>,
}

fn flatten(tree: &syn::UseTree, prefix: &mut ModPath, out: &mut Vec<(ModPath, Option<String>)>) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            flatten(&p.tree, prefix, out);
            prefix.pop();
        }
        syn::UseTree::Name(n) => {
            let mut full = prefix.clone();
            // `use a::b::{self}` binds `b`
            if n.ident != "self" {
                full.push(n.ident.to_string());
            }
            let bound = full.last().cloned();
            out.push((full, bound));
        }
        syn::UseTree::Rename(r) => {
            let mut full = prefix.clone();
            if r.ident != "self" {
                full.push(r.ident.to_string());
            }
            out.push((full, Some(r.rename.to_string())));
        }
        syn::UseTree::Glob(_) => {
            let mut full = prefix.clone();
            full.push("*".into());
            out.push((full, None));
        }
        syn::UseTree::Group(g) => {
            for t in &g.items {
                flatten(t, prefix, out);
            }
        }
    }
}

impl Scan<'_> {
    /// Finds `a::b::$name` in the body of a macro: the paths it writes depend on its arguments
    fn templates(&mut self, macro_name: &str, ts: TokenStream) {
        let trees: Vec<TokenTree> = ts.into_iter().collect();
        let punct = |t: Option<&TokenTree>, c: char| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c);
        for (i, t) in trees.iter().enumerate() {
            if let TokenTree::Group(g) = t {
                self.templates(macro_name, g.stream());
                continue;
            }
            // `... :: $ name`
            if punct(Some(t), '$')
                && i >= 2
                && punct(trees.get(i - 1), ':')
                && punct(trees.get(i - 2), ':')
                && matches!(trees.get(i + 1), Some(TokenTree::Ident(_)))
            {
                let mut prefix = Vec::new();
                let mut j = i - 2;
                while j >= 1 {
                    let TokenTree::Ident(id) = &trees[j - 1] else { break };
                    prefix.push(id.to_string());
                    if j >= 3 && punct(trees.get(j - 2), ':') && punct(trees.get(j - 3), ':') {
                        j -= 3;
                    } else {
                        break;
                    }
                }
                prefix.reverse();
                // `:: c :: d` after the name
                let mut suffix = Vec::new();
                let mut j = i + 2;
                while punct(trees.get(j), ':') && punct(trees.get(j + 1), ':') {
                    match trees.get(j + 2) {
                        Some(TokenTree::Ident(n)) => {
                            suffix.push(n.to_string());
                            j += 3;
                        }
                        _ => break,
                    }
                }
                if !prefix.is_empty() {
                    self.refs.templates.push((macro_name.to_string(), prefix, suffix));
                }
            }
        }
    }

    fn path(&mut self, segs: ModPath) {
        if segs.is_empty() {
            return;
        }
        self.refs.paths.push((self.module.clone(), segs));
    }

    fn tokens(&mut self, ts: TokenStream) {
        let trees: Vec<TokenTree> = ts.into_iter().collect();
        let punct = |t: Option<&TokenTree>, c: char| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c);
        let mut i = 0;
        while i < trees.len() {
            match &trees[i] {
                TokenTree::Group(g) => self.tokens(g.stream()),
                TokenTree::Literal(l) => {
                    // a path written as a string, as poise does for `subcommands("a::b")`
                    let text = l.to_string();
                    if let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"'))
                        && inner.contains("::")
                        && inner.split("::").all(|p| {
                            !p.is_empty()
                                && !p.starts_with(|c: char| c.is_ascii_digit())
                                && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        })
                    {
                        self.path(inner.split("::").map(str::to_string).collect());
                    }
                }
                TokenTree::Ident(id) => {
                    let prev = i.checked_sub(1).and_then(|j| trees.get(j));
                    let after_dollar = punct(prev, '$');
                    let after_path = (punct(prev, ':') && i >= 2 && punct(trees.get(i - 2), ':')) || punct(prev, '.');
                    if !after_dollar && !after_path {
                        let mut segs = vec![id.to_string()];
                        let mut j = i + 1;
                        while punct(trees.get(j), ':') && punct(trees.get(j + 1), ':') {
                            match trees.get(j + 2) {
                                Some(TokenTree::Ident(n)) => {
                                    segs.push(n.to_string());
                                    j += 3;
                                }
                                _ => break,
                            }
                        }
                        if segs.len() > 1 || matches!(segs[0].as_str(), "crate" | "super" | "self") {
                            self.path(segs);
                        }
                        i = j.max(i + 1);
                        continue;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_path(&mut self, p: &'ast syn::Path) {
        let segs: ModPath = p.segments.iter().map(|s| s.ident.to_string()).collect();
        self.path(segs);
        syn::visit::visit_path(self, p);
    }

    fn visit_attribute(&mut self, a: &'ast syn::Attribute) {
        match &a.meta {
            syn::Meta::List(l) => self.tokens(l.tokens.clone()),
            syn::Meta::NameValue(nv) => {
                use quote::ToTokens;
                self.tokens(nv.value.to_token_stream());
            }
            _ => {}
        }
        syn::visit::visit_attribute(self, a);
    }

    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        let mut leaves = Vec::new();
        flatten(&u.tree, &mut Vec::new(), &mut leaves);
        for (path, bound) in leaves {
            if let (Some(aliases), Some(name)) = (self.aliases.as_deref_mut(), bound) {
                aliases.insert((self.module.clone(), name), path.clone());
            }
            if path.last().is_some_and(|s| s == "*")
                && let Some(globs) = self.globs.as_deref_mut()
            {
                globs.push((self.module.clone(), path.clone()));
            }
            self.path(path);
        }
    }

    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        if m.path.segments.len() == 1 {
            self.refs.macros.insert(m.path.segments[0].ident.to_string());
        }
        let segs: ModPath = m.path.segments.iter().map(|s| s.ident.to_string()).collect();
        self.path(segs);
        if let Some(last) = m.path.segments.last() {
            let mut names = Vec::new();
            let mut prev_colon = false;
            for t in m.tokens.clone() {
                match &t {
                    TokenTree::Ident(id) if !prev_colon => names.push(id.to_string()),
                    TokenTree::Punct(p) => {
                        prev_colon = p.as_char() == ':';
                        continue;
                    }
                    _ => {}
                }
                prev_colon = false;
            }
            self.refs.invocations.push((self.module.clone(), last.ident.to_string(), names));
        }
        self.tokens(m.tokens.clone());
    }

    fn visit_item_macro(&mut self, m: &'ast syn::ItemMacro) {
        match &m.ident {
            None => self.visit_macro(&m.mac),
            Some(name) => {
                let name = name.to_string();
                self.templates(&name, m.mac.tokens.clone());
                let before = self.refs.paths.len();
                self.tokens(m.mac.tokens.clone());
                let found: Vec<(ModPath, ModPath)> = self.refs.paths.drain(before..).collect();
                for (_, path) in found {
                    self.refs.macro_paths.push((name.clone(), path));
                }
            }
        }
    }

    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        let name = |t: &syn::Type| match t {
            syn::Type::Path(p) => Some(p.path.segments.iter().map(|s| s.ident.to_string()).collect::<ModPath>()),
            syn::Type::Reference(r) => match &*r.elem {
                syn::Type::Path(p) => {
                    Some(p.path.segments.iter().map(|s| s.ident.to_string()).collect::<ModPath>())
                }
                _ => None,
            },
            _ => None,
        };
        let tr = i
            .trait_
            .as_ref()
            .map(|(p, _)| p.segments.iter().map(|s| s.ident.to_string()).collect::<ModPath>());
        self.refs.impls.push((self.module.clone(), name(&i.self_ty), tr));
        syn::visit::visit_item_impl(self, i);
    }
}

/// What a module defines itself
#[derive(Debug, Default, Clone)]
pub struct Defs {
    pub types: BTreeSet<String>,
    pub macros: BTreeSet<String>,
    pub exported_macros: BTreeSet<String>,
}

fn scan_module(
    m: &Module,
    at: &ModPath,
    refs: &mut Refs,
    defs: &mut Defs,
    aliases: &mut Aliases,
    globs: &mut Vec<(ModPath, ModPath)>,
) {
    {
        let mut s = Scan { module: at.clone(), refs, aliases: Some(aliases), globs: Some(globs) };
        for a in &m.attrs {
            if let Ok(ts) = a.meta.require_list().map(|l| l.tokens.clone()) {
                s.tokens(ts);
            }
        }
        for item in &m.items {
            s.visit_item(item);
        }
    }
    for item in &m.items {
        match item {
            syn::Item::Struct(i) => {
                defs.types.insert(i.ident.to_string());
            }
            syn::Item::Enum(i) => {
                defs.types.insert(i.ident.to_string());
            }
            syn::Item::Union(i) => {
                defs.types.insert(i.ident.to_string());
            }
            syn::Item::Trait(i) => {
                defs.types.insert(i.ident.to_string());
            }
            syn::Item::Type(i) => {
                defs.types.insert(i.ident.to_string());
            }
            syn::Item::Macro(i) => {
                if let Some(id) = &i.ident {
                    defs.macros.insert(id.to_string());
                    if is_exported_macro(&i.attrs) {
                        defs.exported_macros.insert(id.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    if m.children.iter().any(|c| has_macro_use(&c.attrs)) {
        refs.pinned.push("`#[macro_use]`".into());
    }
}

/// A module the crate is cut at, with everything below it
#[derive(Debug, Clone)]
pub struct Unit {
    pub name: String,
    pub path: ModPath,
    /// The items of a module that was cut into its children, not the children
    pub own: bool,
    pub lines: usize,
    pub refs: Refs,
    pub defs: Defs,
}

#[derive(Debug)]
pub struct Analysis {
    pub units: Vec<Unit>,
    /// Every module that has a file of its own, by path
    modules: BTreeSet<ModPath>,
    inline: BTreeSet<ModPath>,
    /// Modules that glob-import from another crate
    ext_globs: BTreeSet<ModPath>,
    pub globs: Vec<(ModPath, ModPath)>,
    trace: std::cell::RefCell<Vec<(ModPath, String)>>,
    /// The modules whose glob import of another crate stood in for a name
    glob_hits: std::cell::RefCell<Vec<ModPath>>,
    /// Modules of this crate that glob-import another module of it: module -> the modules
    int_globs: BTreeMap<ModPath, Vec<ModPath>>,
    /// `#[macro_export]` macros, which live at the root of the crate
    exported: BTreeSet<String>,
    /// Names the items of a module bind (items, not `use`)
    items: BTreeSet<(ModPath, String)>,
    pub aliases: Aliases,
}

pub enum Resolved {
    /// A path in this crate
    Here(ModPath),
    External,
}

impl Analysis {
    pub fn is_file_module(&self, p: &[String]) -> bool {
        self.modules.contains(p)
    }

    fn is_module(&self, p: &[String]) -> bool {
        self.modules.contains(p) || self.inline.contains(p)
    }

    pub fn is_inline(&self, p: &[String]) -> bool {
        self.inline.contains(p)
    }

    fn known(&self, base: &[String], name: &str) -> bool {
        if base.is_empty() && self.exported.contains(name) {
            return true;
        }
        let child: ModPath = base.iter().cloned().chain([name.to_string()]).collect();
        self.is_module(&child)
            || self.items.contains(&(base.to_vec(), name.to_string()))
            || self.aliases.contains_key(&(base.to_vec(), name.to_string()))
    }

    /// The modules whose glob imports answered resolutions since the last call
    pub fn take_glob_hits(&self) -> Vec<ModPath> {
        std::mem::take(&mut *self.glob_hits.borrow_mut())
    }

    /// The aliases walked by the resolutions since the last call
    pub fn take_trace(&self) -> Vec<(ModPath, String)> {
        std::mem::take(&mut *self.trace.borrow_mut())
    }

    /// The absolute path a path written in module `at` leads to
    pub fn resolve(&self, at: &[String], raw: &[String]) -> Resolved {
        self.resolve_depth(at, raw, 0)
    }

    fn resolve_depth(&self, at: &[String], raw: &[String], depth: usize) -> Resolved {
        if depth > 12 || raw.is_empty() {
            return Resolved::External;
        }
        let mut base: ModPath;
        let mut rest = raw;
        match raw[0].as_str() {
            "crate" => {
                base = Vec::new();
                rest = &raw[1..];
            }
            "self" => {
                base = at.to_vec();
                rest = &raw[1..];
            }
            "super" => {
                base = at.to_vec();
                while rest.first().is_some_and(|s| s == "super") {
                    if base.pop().is_none() {
                        return Resolved::External;
                    }
                    rest = &rest[1..];
                }
            }
            first => {
                // a name of the module itself: a `use`, an item or a child; anything else is another crate
                let child: ModPath = at.iter().cloned().chain([first.to_string()]).collect();
                if let Some(target) = self.aliases.get(&(at.to_vec(), first.to_string())) {
                    self.trace.borrow_mut().push((at.to_vec(), first.to_string()));
                    if target.as_slice() == raw {
                        return Resolved::External;
                    }
                    let mut next = match self.resolve_depth(at, target, depth + 1) {
                        Resolved::Here(p) => p,
                        Resolved::External => return Resolved::External,
                    };
                    next.extend(raw[1..].iter().cloned());
                    return self.follow(next, depth);
                }
                if self.is_module(&child) || self.items.contains(&(at.to_vec(), first.to_string())) {
                    base = at.to_vec();
                } else {
                    return Resolved::External;
                }
            }
        }
        if let Some(first) = rest.first()
            && self.ext_globs.contains(&base)
            && !self.known(&base, first)
        {
            self.glob_hits.borrow_mut().push(base.clone());
            return Resolved::External;
        }
        let mut p = base;
        p.extend(rest.iter().cloned());
        self.follow(p, depth)
    }

    /// Follows the `use` that the path goes through
    fn follow(&self, p: ModPath, depth: usize) -> Resolved {
        // a name that a module does not define itself may come from a module it glob-imports
        if depth <= 12 {
            for i in 0..p.len() {
                if let Some(targets) = self.int_globs.get(&p[..i])
                    && !self.known(&p[..i], &p[i])
                {
                    for t in targets {
                        if self.known(t, &p[i]) {
                            self.trace.borrow_mut().push((p[..i].to_vec(), format!("*{}", t.join("::"))));
                            self.trace.borrow_mut().push((p[..i].to_vec(), format!("+{}::{}", t.join("::"), p[i])));
                            let mut next = t.clone();
                            next.extend(p[i..].iter().cloned());
                            return self.follow(next, depth + 1);
                        }
                    }
                }
            }
        }
        for i in 1..=p.len() {
            let key = (p[..i - 1].to_vec(), p[i - 1].clone());
            if let Some(target) = self.aliases.get(&key) {
                self.trace.borrow_mut().push(key.clone());
                if depth > 12 {
                    return Resolved::External;
                }
                let at = &p[..i - 1];
                let mut next = match self.resolve_depth(at, target, depth + 1) {
                    Resolved::Here(n) => n,
                    // an item of another crate that the module re-exports is still a name of
                    // the module, which the crate that holds the module has to provide
                    Resolved::External if i == p.len() && i > 1 => return Resolved::Here(p),
                    Resolved::External => {
                        // the module that holds the `use` has to be in the crate that asks
                        self.glob_hits.borrow_mut().push(p[..i - 1].to_vec());
                        return Resolved::External;
                    }
                };
                if next == p[..i] {
                    continue;
                }
                next.extend(p[i..].iter().cloned());
                return self.follow(next, depth + 1);
            }
        }
        Resolved::Here(p)
    }
}

fn collect(
    m: &Module,
    at: &ModPath,
    modules: &mut BTreeSet<ModPath>,
    inline: &mut BTreeSet<ModPath>,
    items: &mut BTreeSet<(ModPath, String)>,
) {
    collect_one(m, at, modules, inline, items);
    for c in &m.children {
        let mut p = at.clone();
        p.push(c.name.clone());
        collect(c, &p, modules, inline, items);
    }
}

fn collect_one(
    m: &Module,
    at: &ModPath,
    modules: &mut BTreeSet<ModPath>,
    inline: &mut BTreeSet<ModPath>,
    items: &mut BTreeSet<(ModPath, String)>,
) {
    if m.inline {
        inline.insert(at.clone());
    } else {
        modules.insert(at.clone());
    }
    for item in &m.items {
        let name = match item {
            syn::Item::Struct(i) => Some(i.ident.to_string()),
            syn::Item::Enum(i) => Some(i.ident.to_string()),
            syn::Item::Union(i) => Some(i.ident.to_string()),
            syn::Item::Trait(i) => Some(i.ident.to_string()),
            syn::Item::Type(i) => Some(i.ident.to_string()),
            syn::Item::Fn(i) => Some(i.sig.ident.to_string()),
            syn::Item::Const(i) => Some(i.ident.to_string()),
            syn::Item::Static(i) => Some(i.ident.to_string()),
            _ => None,
        };
        if let Some(n) = name {
            items.insert((at.clone(), n));
        }
    }
}


/// What the cutting of the crate takes from each file: equal before and after an edit means the
/// edit did not change where anything goes, only what the functions do inside
pub fn digests(
    root: &Module,
    threshold: usize,
    only: Option<&BTreeSet<std::path::PathBuf>>,
) -> BTreeMap<std::path::PathBuf, u64> {
    use std::hash::{Hash, Hasher};
    fn walk(
        m: &Module,
        at: &ModPath,
        threshold: usize,
        only: Option<&BTreeSet<std::path::PathBuf>>,
        out: &mut BTreeMap<std::path::PathBuf, u64>,
    ) {
        if only.is_none_or(|o| o.contains(&m.file)) {
            let mut refs = Refs::default();
            let mut defs = Defs::default();
            let mut aliases = Aliases::new();
            let mut globs = Vec::new();
            scan_module(m, at, &mut refs, &mut defs, &mut aliases, &mut globs);
            let mut modules = BTreeSet::new();
            let mut inline = BTreeSet::new();
            let mut items = BTreeSet::new();
            collect_one(m, at, &mut modules, &mut inline, &mut items);
            let mut h = std::collections::hash_map::DefaultHasher::new();
            format!("{refs:?}{defs:?}{aliases:?}{globs:?}{modules:?}{inline:?}{items:?}").hash(&mut h);
            m.inline.hash(&mut h);
            (m.lines > threshold).hash(&mut h);
            for c in &m.children {
                (&c.name, c.inline, &c.file).hash(&mut h);
            }
            let e = out.entry(m.file.clone()).or_insert(0);
            *e = e.wrapping_mul(1_000_003).wrapping_add(h.finish());
        }
        for c in &m.children {
            let mut p = at.clone();
            p.push(c.name.clone());
            walk(c, &p, threshold, only, out);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &Vec::new(), threshold, only, &mut out);
    out
}

pub fn analyze(root: &Module, threshold: usize) -> Analysis {
    let mut modules = BTreeSet::new();
    let mut inline = BTreeSet::new();
    let mut items = BTreeSet::new();
    collect(root, &Vec::new(), &mut modules, &mut inline, &mut items);
    let mut aliases = Aliases::new();
    let mut globs: Vec<(ModPath, ModPath)> = Vec::new();
    let mut scanned: Vec<(ModPath, Refs, Defs)> = Vec::new();
    fn all(
        m: &Module,
        at: &ModPath,
        out: &mut Vec<(ModPath, Refs, Defs)>,
        aliases: &mut Aliases,
        globs: &mut Vec<(ModPath, ModPath)>,
    ) {
        let mut refs = Refs::default();
        let mut defs = Defs::default();
        scan_module(m, at, &mut refs, &mut defs, aliases, globs);
        out.push((at.clone(), refs, defs));
        for c in &m.children {
            let mut p = at.clone();
            p.push(c.name.clone());
            all(c, &p, out, aliases, globs);
        }
    }
    all(root, &Vec::new(), &mut scanned, &mut aliases, &mut globs);
    let mut units = Vec::new();
    fn cut(
        m: &Module,
        path: ModPath,
        threshold: usize,
        scanned: &[(ModPath, Refs, Defs)],
        units: &mut Vec<Unit>,
    ) {
        if path.is_empty() || (m.lines > threshold && !m.children.is_empty()) {
            let below: usize = m.children.iter().filter(|c| !c.inline).map(|c| c.lines).sum();
            let mut refs = Refs::default();
            let mut defs = Defs::default();
            fn gather(
                m: &Module,
                at: &ModPath,
                scanned: &[(ModPath, Refs, Defs)],
                refs: &mut Refs,
                defs: &mut Defs,
            ) {
                let (_, r, d) = scanned.iter().find(|(p, ..)| p == at).expect("scanned");
                refs.paths.extend(r.paths.iter().cloned());
                refs.macros.extend(r.macros.iter().cloned());
                refs.impls.extend(r.impls.iter().cloned());
                refs.pinned.extend(r.pinned.iter().cloned());
                refs.invocations.extend(r.invocations.iter().cloned());
                refs.templates.extend(r.templates.iter().cloned());
                refs.macro_paths.extend(r.macro_paths.iter().cloned());
                defs.types.extend(d.types.iter().cloned());
                defs.macros.extend(d.macros.iter().cloned());
                defs.exported_macros.extend(d.exported_macros.iter().cloned());
                for c in m.children.iter().filter(|c| c.inline) {
                    let mut p = at.clone();
                    p.push(c.name.clone());
                    gather(c, &p, scanned, refs, defs);
                }
            }
            gather(m, &path, scanned, &mut refs, &mut defs);
            units.push(Unit {
                name: path.last().cloned().unwrap_or_else(|| "(root)".into()),
                path: path.clone(),
                own: true,
                lines: m.lines.saturating_sub(below),
                refs,
                defs,
            });
            for c in m.children.iter().filter(|c| !c.inline) {
                let mut p = path.clone();
                p.push(c.name.clone());
                cut(c, p, threshold, scanned, units);
            }
            return;
        }
        let mut refs = Refs::default();
        let mut defs = Defs::default();
        for (p, r, d) in scanned {
            if p.starts_with(&path) {
                refs.paths.extend(r.paths.iter().cloned());
                refs.macros.extend(r.macros.iter().cloned());
                refs.impls.extend(r.impls.iter().cloned());
                refs.pinned.extend(r.pinned.iter().cloned());
                refs.invocations.extend(r.invocations.iter().cloned());
                refs.templates.extend(r.templates.iter().cloned());
                refs.macro_paths.extend(r.macro_paths.iter().cloned());
                defs.types.extend(d.types.iter().cloned());
                defs.macros.extend(d.macros.iter().cloned());
                defs.exported_macros.extend(d.exported_macros.iter().cloned());
            }
        }
        units.push(Unit {
            name: path.join("::"),
            path,
            own: false,
            lines: m.lines,
            refs,
            defs,
        });
    }
    cut(root, Vec::new(), threshold, &scanned, &mut units);
    let mut a = Analysis {
        units,
        modules,
        inline,
        ext_globs: BTreeSet::new(),
        globs,
        trace: Default::default(),
        glob_hits: Default::default(),
        int_globs: BTreeMap::new(),
        exported: BTreeSet::new(),
        items,
        aliases,
    };
    let mut ext = BTreeSet::new();
    for (at, raw) in &a.globs {
        if matches!(a.resolve(at, raw), Resolved::External) {
            ext.insert(at.clone());
        }
    }
    a.ext_globs = ext;
    a.exported = a.units.iter().flat_map(|u| u.defs.exported_macros.iter().cloned()).collect();
    let mut internal: BTreeMap<ModPath, Vec<ModPath>> = BTreeMap::new();
    for (at, raw) in a.globs.clone() {
        if let Resolved::Here(mut p) = a.resolve(&at, &raw) {
            if p.last().is_some_and(|s| s == "*") {
                p.pop();
                if a.is_module(&p) {
                    internal.entry(at).or_default().push(p);
                }
            }
        }
    }
    a.int_globs = internal;
    a.take_trace();
    a
}

/// A crate of the plan
#[derive(Debug, Clone)]
pub struct Group {
    pub units: Vec<usize>,
    pub lines: usize,
    pub deps: BTreeSet<usize>,
}

#[derive(Debug)]
pub struct Plan {
    /// For each unit the aliases its paths go through
    pub used: Vec<BTreeSet<(ModPath, String)>>,
    /// The group that holds the items of the root of the crate
    pub root: usize,
    pub groups: Vec<Group>,
    pub edges: Vec<BTreeSet<usize>>,
}

pub fn plan(a: &Analysis) -> Plan {
    let t_plan = std::time::Instant::now();
    let n = a.units.len();
    let mut tmpl: BTreeMap<&str, Vec<(&ModPath, &ModPath)>> = BTreeMap::new();
    let mut macro_body: BTreeMap<&str, Vec<&ModPath>> = BTreeMap::new();
    for v in &a.units {
        for (tn, pre, suf) in &v.refs.templates {
            tmpl.entry(tn.as_str()).or_default().push((pre, suf));
        }
        for (mn, p) in &v.refs.macro_paths {
            macro_body.entry(mn.as_str()).or_default().push(p);
        }
    }
    let mut deps: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let macro_owner: BTreeMap<&str, usize> = a
        .units
        .iter()
        .enumerate()
        .flat_map(|(i, u)| u.defs.macros.iter().map(move |m| (m.as_str(), i)))
        .collect();
    let exported_macro_owner: BTreeMap<&str, usize> = a
        .units
        .iter()
        .enumerate()
        .flat_map(|(i, u)| u.defs.exported_macros.iter().map(move |m| (m.as_str(), i)))
        .collect();
    // the unit that holds the item a path leads to
    let mut by_path: std::collections::HashMap<&[String], Vec<usize>> = std::collections::HashMap::new();
    for (j, u) in a.units.iter().enumerate() {
        by_path.entry(u.path.as_slice()).or_default().push(j);
    }
    let owner_of = |p: &[String]| -> Option<usize> {
        for l in (0..=p.len()).rev() {
            let Some(cands) = by_path.get(&p[..l]) else { continue };
            for &j in cands.iter().rev() {
                let u = &a.units[j];
                let hit = if u.own {
                    p.len() == u.path.len() || !a.is_file_module(&p[..u.path.len() + 1])
                } else {
                    true
                };
                if hit {
                    return Some(j);
                }
            }
        }
        None
    };
    let mut used: Vec<BTreeSet<(ModPath, String)>> = vec![BTreeSet::new(); n];
    let mut touched: Vec<BTreeSet<ModPath>> = vec![BTreeSet::new(); n];
    for (i, u) in a.units.iter().enumerate() {
        if !u.refs.pinned.is_empty() {
            deps[i].insert(0);
            deps[0].insert(i);
        }
        for (at, raw) in &u.refs.paths {
            let found = a.resolve(at, raw);
            used[i].extend(a.take_trace());
            for base in a.take_glob_hits() {
                if !base.is_empty() {
                    touched[i].insert(base);
                }
            }
            let Resolved::Here(mut p) = found else { continue };
            if p.last().is_some_and(|s| s == "*") {
                p.pop();
                // a glob brings in everything below the module
                for (j, v) in a.units.iter().enumerate() {
                    if j != i && v.path.starts_with(&p) {
                        if j == 0 && std::env::var_os("HUSS_SPLIT_WHY").is_some() {
                            eprintln!("edge {} -> (root): glob {:?}", u.name, p);
                        }
                        deps[i].insert(j);
                    }
                }
            }
            if p.is_empty() {
                continue;
            }
            let target = if p.len() == 1 {
                exported_macro_owner.get(p[0].as_str()).copied().or_else(|| owner_of(&p))
            } else {
                owner_of(&p)
            };
            if let Some(j) = target
                && j != i
            {
                if j == 0 && std::env::var_os("HUSS_SPLIT_WHY").is_some() {
                    eprintln!("edge {} -> (root): path {:?} (as {:?} in {:?})", u.name, p, raw, at);
                }
                deps[i].insert(j);
            }
        }
        for (at, name, idents) in &u.refs.invocations {
            let Some(body_paths) = macro_body.get(name.as_str()) else { continue };
            for mp in body_paths {
                if tmpl.get(name.as_str()).is_some_and(|ts| ts.iter().any(|(pre, _)| pre.starts_with(mp))) {
                    continue;
                }
                let found = a.resolve(at, mp);
                used[i].extend(a.take_trace());
                if let Resolved::Here(p) = found
                    && !p.is_empty()
                    && a.known(&p[..p.len() - 1], &p[p.len() - 1])
                    && let Some(j) = owner_of(&p)
                    && j != i
                {
                    deps[i].insert(j);
                }
            }
            for (prefix, suffix) in tmpl.get(name.as_str()).into_iter().flatten() {
                for id in idents {
                    let mut raw = (*prefix).clone();
                    raw.push(id.clone());
                    raw.extend(suffix.iter().cloned());
                    let found = a.resolve(at, &raw);
                    used[i].extend(a.take_trace());
                    if let Resolved::Here(p) = found
                        && !p.is_empty()
                        && a.known(&p[..p.len() - 1], &p[p.len() - 1])
                        && let Some(j) = owner_of(&p)
                        && j != i
                    {
                        if j == 0 && std::env::var_os("HUSS_SPLIT_WHY").is_some() {
                            eprintln!("edge {} -> (root): invocation {name} {:?}", u.name, p);
                        }
                        deps[i].insert(j);
                    }
                }
            }
        }
        for m in &u.refs.macros {
            if let Some(&j) = macro_owner.get(m.as_str())
                && j != i
            {
                // a macro used by its bare name is in scope by the order of the text, which the
                // crates of a split do not share
                if (j == 0 || i == 0) && std::env::var_os("HUSS_SPLIT_WHY").is_some() {
                    eprintln!("macro edge {} <-> {}: {m}", u.name, a.units[j].name);
                }
                deps[i].insert(j);
                if !exported_macro_owner.contains_key(m.as_str()) {
                    deps[j].insert(i);
                }
            }
        }
        for (at, ty, tr) in &u.refs.impls {
            // the unit that holds the type or trait the path names, when it is in this crate
            let holder = |p: &Option<ModPath>| match p {
                Some(p) => match a.resolve(at, p) {
                    Resolved::Here(p) => owner_of(&p),
                    Resolved::External => None,
                },
                None => None,
            };
            let (hty, htr) = (holder(ty), holder(tr));
            used[i].extend(a.take_trace());
            if hty == Some(i) || htr == Some(i) {
                continue;
            }
            if let Some(j) = hty.or(htr) {
                if j == 0 && std::env::var_os("HUSS_SPLIT_WHY").is_some() {
                    eprintln!("edge {} -> (root): impl {:?} for {:?}", u.name, tr, ty);
                }
                deps[i].insert(j);
                deps[j].insert(i);
            }
        }
    }
    if std::env::var_os("HUSS_SPLIT_TIME").is_some() {
        eprintln!("plan edges done {:?}", t_plan.elapsed());
    }
    let all: Vec<usize> = (0..n).collect();
    let comps = scc(&all, &deps);
    let owner: BTreeMap<usize, usize> =
        comps.iter().enumerate().flat_map(|(k, g)| g.iter().map(move |&i| (i, k))).collect();
    let groups: Vec<Group> = comps
        .iter()
        .enumerate()
        .map(|(k, g)| Group {
            units: g.clone(),
            lines: g.iter().map(|&i| a.units[i].lines).sum(),
            deps: g
                .iter()
                .flat_map(|&i| deps[i].iter())
                .filter_map(|j| owner.get(j).copied())
                .filter(|&o| o != k)
                .collect(),
        })
        .collect();
    let root = owner[&0];
    for (i, t) in touched.into_iter().enumerate() {
        for path in t {
            used[i].insert((path, String::new()));
        }
    }
    Plan { used, root, groups, edges: deps }
}

fn scc(nodes: &[usize], deps: &[BTreeSet<usize>]) -> Vec<Vec<usize>> {
    struct S<'a> {
        deps: &'a [BTreeSet<usize>],
        set: BTreeSet<usize>,
        index: BTreeMap<usize, usize>,
        low: BTreeMap<usize, usize>,
        stack: Vec<usize>,
        on: BTreeSet<usize>,
        next: usize,
        out: Vec<Vec<usize>>,
    }
    fn visit(s: &mut S, v: usize) {
        s.index.insert(v, s.next);
        s.low.insert(v, s.next);
        s.next += 1;
        s.stack.push(v);
        s.on.insert(v);
        let edges: Vec<usize> = s.deps[v].iter().copied().filter(|w| s.set.contains(w)).collect();
        for w in edges {
            if !s.index.contains_key(&w) {
                visit(s, w);
                let l = s.low[&v].min(s.low[&w]);
                s.low.insert(v, l);
            } else if s.on.contains(&w) {
                let l = s.low[&v].min(s.index[&w]);
                s.low.insert(v, l);
            }
        }
        if s.low[&v] == s.index[&v] {
            let mut comp = Vec::new();
            while let Some(w) = s.stack.pop() {
                s.on.remove(&w);
                comp.push(w);
                if w == v {
                    break;
                }
            }
            comp.sort();
            s.out.push(comp);
        }
    }
    let mut s = S {
        deps,
        set: nodes.iter().copied().collect(),
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on: BTreeSet::new(),
        next: 0,
        out: Vec::new(),
    };
    for &v in nodes {
        if !s.index.contains_key(&v) {
            visit(&mut s, v);
        }
    }
    s.out
}

/// Merges small non-root groups in a split plan into coarser clusters up to `target_lines`
/// without introducing cycles into the dependency DAG. Used in release builds to avoid paying
/// hundreds of `rustc` startups and metadata loads for tiny modules while keeping module-level
/// parallelism and incremental rebuilds.
pub fn coalesce(plan: Plan, a: &Analysis, target_lines: usize) -> Plan {
    if target_lines == 0 || plan.groups.len() <= 2 {
        return plan;
    }
    let max_lines = target_lines.saturating_mul(3) / 2;
    let n = plan.groups.len();
    let mut alive = vec![true; n];
    let mut units: Vec<Vec<usize>> = plan.groups.iter().map(|g| g.units.clone()).collect();
    let mut lines: Vec<usize> = plan.groups.iter().map(|g| g.lines).collect();
    let mut deps: Vec<BTreeSet<usize>> = plan.groups.iter().map(|g| g.deps.clone()).collect();
    let root = plan.root;

    // Shared prefix length between two groups' representative module paths, so sibling modules
    // (e.g. `bot_misc::afk` and `bot_misc::onboarding`) coalesce together first.
    let prefix_of = |g_units: &[usize]| -> &[String] {
        g_units.first().map(|&u| a.units[u].path.as_slice()).unwrap_or(&[])
    };
    let shared_prefix = |a_path: &[String], b_path: &[String]| -> usize {
        a_path.iter().zip(b_path.iter()).take_while(|(x, y)| x == y).count()
    };

    // Whether `dst` is reachable from `src` through at least one intermediate node (path length >= 2).
    let reaches_indirectly = |deps: &[BTreeSet<usize>], alive: &[bool], src: usize, dst: usize| -> bool {
        let mut stack: Vec<usize> = deps[src]
            .iter()
            .copied()
            .filter(|&x| alive[x] && x != dst)
            .collect();
        let mut seen = vec![false; deps.len()];
        seen[src] = true;
        while let Some(cur) = stack.pop() {
            if seen[cur] {
                continue;
            }
            seen[cur] = true;
            for &next in &deps[cur] {
                if !alive[next] {
                    continue;
                }
                if next == dst {
                    return true;
                }
                if !seen[next] {
                    stack.push(next);
                }
            }
        }
        false
    };

    let mut failed: BTreeSet<usize> = BTreeSet::new();
    loop {
        // Pick the smallest non-root group below `target_lines` that hasn't failed to find a partner.
        let Some(g) = (0..n)
            .filter(|&i| alive[i] && i != root && lines[i] < target_lines && !failed.contains(&i))
            .min_by_key(|&i| (lines[i], i))
        else {
            break;
        };

        let g_prefix = prefix_of(&units[g]);
        let mut best: Option<((usize, usize, std::cmp::Reverse<usize>), usize)> = None;
        for p in 0..n {
            if !alive[p] || p == root || p == g {
                continue;
            }
            if lines[g] + lines[p] > max_lines {
                continue;
            }
            // Merging g and p creates a cycle iff there is a path of length >= 2 between them.
            if reaches_indirectly(&deps, &alive, g, p) || reaches_indirectly(&deps, &alive, p, g) {
                continue;
            }
            let pref = shared_prefix(g_prefix, prefix_of(&units[p]));
            let direct = usize::from(deps[g].contains(&p) || deps[p].contains(&g));
            let score = (pref, direct, std::cmp::Reverse(lines[p]));
            if best.is_none_or(|(b, _)| score > b) {
                best = Some((score, p));
            }
        }

        let Some((_, p)) = best else {
            failed.insert(g);
            continue;
        };

        // Merge `g` into `p`.
        let g_units = std::mem::take(&mut units[g]);
        units[p].extend(g_units);
        units[p].sort_unstable();
        lines[p] += lines[g];
        let g_deps = std::mem::take(&mut deps[g]);
        for d in g_deps {
            if d != p && alive[d] {
                deps[p].insert(d);
            }
        }
        deps[p].remove(&g);
        deps[p].remove(&p);
        for i in 0..n {
            if alive[i] && i != g && deps[i].remove(&g) && i != p {
                deps[i].insert(p);
            }
        }
        alive[g] = false;
        // Merging changes topology; previously unmergeable small groups may now have a partner.
        failed.clear();
    }

    let mut remap = vec![0usize; n];
    let mut next_id = 0usize;
    for i in 0..n {
        if alive[i] {
            remap[i] = next_id;
            next_id += 1;
        }
    }
    let groups: Vec<Group> = (0..n)
        .filter(|&i| alive[i])
        .map(|i| Group {
            units: std::mem::take(&mut units[i]),
            lines: lines[i],
            deps: deps[i].iter().filter(|&&d| alive[d]).map(|&d| remap[d]).collect(),
        })
        .collect();

    Plan {
        used: plan.used,
        root: remap[root],
        groups,
        edges: plan.edges,
    }
}

#[cfg(test)]
mod coalesce_tests {
    use super::*;

    fn dummy_analysis(paths: &[&[&str]]) -> Analysis {
        let units = paths
            .iter()
            .enumerate()
            .map(|(i, p)| Unit {
                name: p.last().copied().unwrap_or("(root)").to_string(),
                path: p.iter().map(|s| s.to_string()).collect(),
                own: i == 0,
                lines: 100,
                refs: Refs::default(),
                defs: Defs::default(),
            })
            .collect();
        Analysis {
            units,
            aliases: Aliases::new(),
            globs: Vec::new(),
            int_globs: BTreeMap::new(),
            ext_globs: BTreeSet::new(),
            modules: BTreeSet::new(),
            inline: BTreeSet::new(),
            exported: BTreeSet::new(),
            items: BTreeSet::new(),
            trace: std::cell::RefCell::new(Vec::new()),
            glob_hits: std::cell::RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn coalesce_merges_siblings_and_avoids_cycles() {
        // 0: root, 1: a::x (300), 2: a::y (300), 3: b::z (300)
        // edges: 3 -> 2 -> 1 (so merging 3 and 1 would create cycle 3 <-> 2!)
        let a = dummy_analysis(&[&[], &["a", "x"], &["a", "y"], &["b", "z"]]);
        let plan = Plan {
            used: vec![BTreeSet::new(); 4],
            root: 0,
            groups: vec![
                Group { units: vec![0], lines: 50, deps: BTreeSet::new() },
                Group { units: vec![1], lines: 300, deps: BTreeSet::new() },
                Group { units: vec![2], lines: 300, deps: BTreeSet::from([1]) },
                Group { units: vec![3], lines: 300, deps: BTreeSet::from([2]) },
            ],
            edges: vec![BTreeSet::new(); 4],
        };
        let out = coalesce(plan, &a, 800);
        // Root must remain isolated with unit 0.
        assert_eq!(out.groups[out.root].units, vec![0]);
        // All 4 units preserved, and merged into 2 crates (root + combined 1,2,3).
        let all_units: BTreeSet<usize> = out.groups.iter().flat_map(|g| g.units.iter().copied()).collect();
        assert_eq!(all_units, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(out.groups.len(), 2);
        // Acyclic check via SCC: every SCC must have size 1.
        let deps: Vec<BTreeSet<usize>> = out.groups.iter().map(|g| g.deps.clone()).collect();
        let nodes: Vec<usize> = (0..out.groups.len()).collect();
        assert!(scc(&nodes, &deps).iter().all(|c| c.len() == 1));
    }

    #[test]
    fn coalesce_respects_cycle_blocker() {
        // 0: root, 1: a (300), 2: mid (2000, too large to merge), 3: b (300)
        // edges: 3 -> 2 -> 1. Merging 1 and 3 would create cycle through 2, so they must NOT merge.
        let a = dummy_analysis(&[&[], &["a"], &["mid"], &["b"]]);
        let plan = Plan {
            used: vec![BTreeSet::new(); 4],
            root: 0,
            groups: vec![
                Group { units: vec![0], lines: 50, deps: BTreeSet::new() },
                Group { units: vec![1], lines: 300, deps: BTreeSet::new() },
                Group { units: vec![2], lines: 2000, deps: BTreeSet::from([1]) },
                Group { units: vec![3], lines: 300, deps: BTreeSet::from([2]) },
            ],
            edges: vec![BTreeSet::new(); 4],
        };
        let out = coalesce(plan, &a, 800);
        assert_eq!(out.groups.len(), 4);
    }
}
