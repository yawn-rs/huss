//! Cuts a crate into smaller crates along its top-level modules.
//!
//! `load` reads the module tree of a crate, `analyze` finds which top-level module uses which, and
//! `plan` groups the modules into crates: modules that use each other in a cycle share one, a module
//! that needs something of the crate root stays in the root crate with everything that uses it.

use std::path::{Path, PathBuf};

mod analyze;
pub mod profile;
mod generate;
pub use generate::*;
pub use analyze::*;

/// Where a `mod x;` is written in the file of its parent
#[derive(Debug, Clone)]
pub struct Decl {
    pub name: String,
    /// The attributes of the declaration other than `#[path]`, as text
    pub attrs: String,
    pub vis: String,
    /// Start and end as (line, column), lines from 1 and columns in characters from 0
    pub start: (usize, usize),
    pub end: (usize, usize),
    pub file: PathBuf,
}

/// A module with the items it holds itself; its submodules are `children`
#[derive(Debug, Clone)]
pub struct Module {
    /// The text of the file it starts in (empty for an inline module)
    pub source: String,
    /// The `mod x;` declarations of that file
    pub decls: Vec<Decl>,
    pub name: String,
    /// The file the module's text starts in (the file of the parent for an inline module)
    pub file: PathBuf,
    pub inline: bool,
    pub attrs: Vec<syn::Attribute>,
    pub vis: syn::Visibility,
    pub items: Vec<syn::Item>,
    pub children: Vec<Module>,
    /// Lines of the files the module and its children are read from
    pub lines: usize,
}

impl Module {
    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a Module)) {
        f(self);
        for c in &self.children {
            c.walk(f);
        }
    }
}

fn path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|a| {
        if !a.path().is_ident("path") {
            return None;
        }
        match &a.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        }
    })
}

fn load_items(
    items: Vec<syn::Item>,
    file: &Path,
    dir: &Path,
    out_items: &mut Vec<syn::Item>,
    decls: &mut Vec<Decl>,
    children: &mut Vec<Module>,
    _lines: &mut usize,
) -> Result<(), String> {
    for item in items {
        let syn::Item::Mod(m) = item else {
            out_items.push(item);
            continue;
        };
        let name = m.ident.to_string();
        match m.content {
            Some((_, inner)) => {
                let mut sub_items = Vec::new();
                let mut sub_decls = Vec::new();
                let mut sub_children = Vec::new();
                let mut sub_lines = 0;
                let sub_dir = dir.join(&name);
                load_items(inner, file, &sub_dir, &mut sub_items, &mut sub_decls, &mut sub_children, &mut sub_lines)?;
                decls.extend(sub_decls);
                children.push(Module {
                    source: String::new(),
                    decls: Vec::new(),
                    name,
                    file: file.to_path_buf(),
                    inline: true,
                    attrs: m.attrs,
                    vis: m.vis,
                    items: sub_items,
                    children: sub_children,
                    lines: sub_lines,
                });
            }
            None => {
                let target = match path_attr(&m.attrs) {
                    Some(p) => {
                        let p = Path::new(&p);
                        if p.is_absolute() { p.to_path_buf() } else { file.parent().unwrap_or(dir).join(p) }
                    }
                    None => {
                        let flat = dir.join(format!("{name}.rs"));
                        let nested = dir.join(&name).join("mod.rs");
                        if flat.is_file() {
                            flat
                        } else if nested.is_file() {
                            nested
                        } else {
                            return Err(format!("no file for `mod {name};` in {}", file.display()));
                        }
                    }
                };
                let mut module = load_file(&target)?;
                {
                    use quote::ToTokens;
                    let toks: Vec<proc_macro2::TokenTree> =
                        m.to_token_stream().into_iter().collect();
                    let first = toks.first().map(|t| t.span().start()).unwrap_or(proc_macro2::LineColumn { line: 1, column: 0 });
                    let last = toks.last().map(|t| t.span().end()).unwrap_or(first);
                    let attrs: String = m
                        .attrs
                        .iter()
                        .filter(|a| !a.path().is_ident("path"))
                        .map(|a| a.to_token_stream().to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    decls.push(Decl {
                        name: name.clone(),
                        attrs,
                        vis: m.vis.to_token_stream().to_string(),
                        start: (first.line, first.column),
                        end: (last.line, last.column),
                        file: target.clone(),
                    });
                }
                module.name = name;
                module.attrs = m.attrs;
                module.vis = m.vis;
                children.push(module);
            }
        }
    }
    Ok(())
}

type Parsed = ((std::time::SystemTime, u64), String, syn::File);

fn parsed_file(file: &Path) -> Result<(String, syn::File), String> {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<PathBuf, Parsed>> = Default::default();
    }
    let meta = std::fs::metadata(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let stamp = (meta.modified().map_err(|e| e.to_string())?, meta.len());
    let hit = CACHE.with(|c| {
        c.borrow().get(file).filter(|(seen, _, _)| *seen == stamp).map(|(_, t, p)| (t.clone(), p.clone()))
    });
    if let Some(hit) = hit {
        return Ok(hit);
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let parsed = syn::parse_file(&text).map_err(|e| format!("{}: {e}", file.display()))?;
    CACHE.with(|c| c.borrow_mut().insert(file.to_path_buf(), (stamp, text.clone(), parsed.clone())));
    Ok((text, parsed))
}

fn load_file(file: &Path) -> Result<Module, String> {
    let (text, parsed) = parsed_file(file)?;
    let is_mod_rs = file.file_name().is_some_and(|n| n == "mod.rs" || n == "lib.rs" || n == "main.rs");
    let dir = if is_mod_rs {
        file.parent().unwrap_or(Path::new(".")).to_path_buf()
    } else {
        file.with_extension("")
    };
    let mut items = Vec::new();
    let mut decls = Vec::new();
    let mut children = Vec::new();
    let mut lines = text.lines().count();
    load_items(parsed.items, file, &dir, &mut items, &mut decls, &mut children, &mut lines)?;
    for c in &children {
        if !c.inline {
            lines += c.lines;
        }
    }
    Ok(Module {
        source: text,
        decls,
        name: String::new(),
        file: file.to_path_buf(),
        inline: false,
        attrs: parsed.attrs,
        vis: syn::Visibility::Inherited,
        items,
        children,
        lines,
    })
}

/// Reads the module tree of the crate whose root file is `root`
pub fn load(root: &Path) -> Result<Module, String> {
    load_file(root)
}


/// Whether the crate takes macros from another crate by `#[macro_use] extern crate`, which every
/// module sees and the crates of a split would not
pub fn has_macro_use(root: &Module) -> bool {
    root.items.iter().any(|i| match i {
        syn::Item::ExternCrate(e) => e.attrs.iter().any(|a| a.path().is_ident("macro_use")),
        _ => false,
    })
}
