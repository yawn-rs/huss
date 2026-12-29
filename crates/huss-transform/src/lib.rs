//! Lets a dev build replace the body of a plain Rust function without rebuilding the app.
//!
//! A component renders through `yawn::dynamic`, so its body can come from a module loaded later.
//! Plain functions are called directly, so [`transform`] gives the eligible ones the same
//! indirection: the function keeps its signature and asks the registry for a newer body first, and
//! its old body moves into `__yawn_body_<name>`. Line numbers of the file stay the same.

use proc_macro2::TokenTree;
use quote::ToTokens;
use std::path::Path;

/// The last line of a transformed file: a hash of the file without the bodies it replaced, so a
/// dev build can tell an edit of a body from any other edit
/// Marks the part of a generated component a running page can swap out (see `yawn::dynamic`)
pub const BODY_BEGIN: &str = "// yawn:body-begin";
pub const BODY_END: &str = "// yawn:body-end";

pub const SKELETON: &str = "// yawn:skeleton ";
const ITEMS: &str = "// yawn:items ";
const COLD: &str = "// yawn:cold ";
const OUTSIDE: &str = "// yawn:outside ";
const COLD_NAMES: &str = "// yawn:coldnames ";

/// The line before it: the signature of each public function as `name#hash`, so a dev build can tell
/// which of them an edit changed
pub const SIGS: &str = "// yawn:sigs ";

/// Whether a public free function takes part in hot swapping like a private one: its symbol and
/// registry key carry a hash of the signature, so a changed signature is a new function and the
/// files that call it can be rebuilt as modules too
pub static HOT_PUB: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Whether generic functions (and the methods of generic impls) are made swappable too. Their code
/// is found by the symbol of the instance, so the libraries that hold instances of them have to be
/// rebuilt with the one that changed: only `yawn hot` does that
pub static GENERICS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const GENS: &str = "// yawn:gens ";

/// The generic functions of a transformed file with a hash of each body
pub fn gens(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines().rev().take(6) {
        if let Some(rest) = line.strip_prefix(GENS) {
            for item in rest.split_whitespace() {
                if let Some((name, hash)) = item.split_once('#') {
                    out.insert(name.to_string(), hash.to_string());
                }
            }
            break;
        }
    }
    out
}

/// The hashes of the functions of a transformed file whose bodies the program does not look up
/// again when it calls them: an edit of one of them only reaches the program by a build
pub fn cold_names(text: &str) -> std::collections::BTreeSet<String> {
    for line in text.lines().rev().take(12) {
        if let Some(rest) = line.strip_prefix(COLD_NAMES) {
            return rest.split_whitespace().map(str::to_string).collect();
        }
    }
    Default::default()
}

pub fn cold(text: &str) -> Vec<String> {
    for line in text.lines().rev().take(12) {
        if let Some(rest) = line.strip_prefix(COLD) {
            return rest.split_whitespace().map(str::to_string).collect();
        }
    }
    Vec::new()
}

/// The hashes of the top-level items of a transformed file (what is left of each once the bodies
/// that are swapped are taken out). A new item adds a hash and leaves the others as they were
pub fn items(text: &str) -> Vec<String> {
    for line in text.lines().rev().take(5) {
        if let Some(rest) = line.strip_prefix(ITEMS) {
            return rest.split_whitespace().map(str::to_string).collect();
        }
    }
    Vec::new()
}

/// The names and hashes of the public functions in a transformed file
pub fn sigs(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines().rev().take(4) {
        if let Some(rest) = line.strip_prefix(SIGS) {
            for item in rest.split_whitespace() {
                if let Some((name, hash)) = item.split_once('#') {
                    out.insert(name.to_string(), hash.to_string());
                }
            }
            break;
        }
    }
    out
}

struct Edit {
    at: usize,
    end: usize,
    text: String,
}

struct Registered {
    key: String,
    target: String,
    /// The `#[cfg(..)]` the function has, which its registration has too
    cfg: String,
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn offset(text: &str, starts: &[usize], line: usize, column: usize) -> Option<usize> {
    let start = *starts.get(line.checked_sub(1)?)?;
    let rest = text.get(start..)?;
    let mut chars = rest.char_indices();
    let mut n = 0;
    while n < column {
        chars.next()?;
        n += 1;
    }
    Some(start + chars.next().map(|(i, _)| i).unwrap_or(rest.len()))
}

fn span_start(text: &str, starts: &[usize], span: proc_macro2::Span) -> Option<usize> {
    let s = span.start();
    offset(text, starts, s.line, s.column)
}

fn span_end(text: &str, starts: &[usize], span: proc_macro2::Span) -> Option<usize> {
    let s = span.end();
    offset(text, starts, s.line, s.column)
}

fn mentions(ts: proc_macro2::TokenStream, word: &str) -> bool {
    ts.into_iter().any(|t| match t {
        TokenTree::Ident(i) => i == word,
        TokenTree::Group(g) => mentions(g.stream(), word),
        _ => false,
    })
}

/// Whether a type has a `_` to infer (`'_`, an elided lifetime, is not one)
fn has_hole(ts: proc_macro2::TokenStream) -> bool {
    let mut after_quote = false;
    for t in ts {
        match t {
            TokenTree::Ident(i) if i == "_" && !after_quote => return true,
            TokenTree::Group(g) if has_hole(g.stream()) => return true,
            _ => {}
        }
        after_quote = matches!(&t, TokenTree::Punct(p) if p.as_char() == '\'');
    }
    false
}

fn plain_attr(a: &syn::Attribute) -> bool {
    a.path().get_ident().is_some_and(|i| {
        matches!(i.to_string().as_str(), "doc" | "inline" | "allow" | "must_use" | "deprecated")
    })
}

fn is_cfg(a: &syn::Attribute) -> bool {
    a.path().is_ident("cfg")
}

fn plain_attrs(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().all(plain_attr)
}

/// `#[command]` (a bot framework's): the function keeps it and the names of its parameters, which
/// the macro reads, while its body moves to a function of its own
/// The type and const parameters of a function as a turbofish: what the signature does not mention is
/// only known from the arguments named at the call
fn turbo_of(g: &syn::Generics) -> String {
    let names: Vec<String> = g
        .params
        .iter()
        .filter_map(|p| match p {
            syn::GenericParam::Type(t) => Some(t.ident.to_string()),
            syn::GenericParam::Const(c) => Some(c.ident.to_string()),
            syn::GenericParam::Lifetime(_) => None,
        })
        .collect();
    if names.is_empty() { String::new() } else { format!("::<{}>", names.join(", ")) }
}

/// The generics and `where` clause of the function that boxes the future of an async generic one:
/// the future holds the type parameters, so they have to outlive the lifetime of the box
fn boxed_generics(g: &syn::Generics, has_self: bool) -> (String, String) {
    let mut params = vec!["'__y".to_string()];
    for p in &g.params {
        match p {
            syn::GenericParam::Type(t) => {
                let mut t = t.clone();
                t.bounds.push(syn::parse_quote!('__y));
                params.push(t.to_token_stream().to_string());
            }
            syn::GenericParam::Lifetime(l) => {
                let mut l = l.clone();
                l.bounds.push(syn::parse_quote!('__y));
                params.push(l.to_token_stream().to_string());
            }
            other => params.push(other.to_token_stream().to_string()),
        }
    }
    let mut preds: Vec<String> = g
        .where_clause
        .iter()
        .flat_map(|w| w.predicates.iter().map(|p| p.to_token_stream().to_string()))
        .collect();
    if has_self {
        preds.push("Self: '__y".into());
    }
    let clause = if preds.is_empty() { String::new() } else { format!("where {}", preds.join(", ")) };
    (format!("<{}>", params.join(", ")), clause)
}

fn is_async_trait(a: &syn::Attribute) -> bool {
    a.path().segments.last().is_some_and(|s| s.ident == "async_trait")
}

fn is_command(a: &syn::Attribute) -> bool {
    a.path().segments.last().is_some_and(|s| s.ident == "command")
}

struct Shape {
    lifetime_params: Vec<String>,
    lifetime_types: Vec<String>,
    borrowed: bool,
    params: Vec<String>,
    types: Vec<String>,
    names: Vec<String>,
    receiver: Option<String>,
    ret: String,
    /// The return type as written, when it is `impl Trait` and `ret` is the boxed one
    shown_ret: Option<String>,
    /// How the boxed return is made, when the function returns `impl Trait`
    boxer: &'static str,
    /// The generic parameters of the function, without the angle brackets
    generics: String,
    where_: String,
}

fn borrows(ts: proc_macro2::TokenStream) -> bool {
    let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
    let is_static = |at: usize| {
        matches!(tokens.get(at), Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '\'')
            && matches!(tokens.get(at + 1), Some(proc_macro2::TokenTree::Ident(i)) if i == "static")
    };
    tokens.iter().enumerate().any(|(at, t)| match t {
        proc_macro2::TokenTree::Punct(p) if p.as_char() == '&' => !is_static(at + 1),
        proc_macro2::TokenTree::Punct(p) if p.as_char() == '\'' => !is_static(at),
        proc_macro2::TokenTree::Group(g) => borrows(g.stream()),
        _ => false,
    })
}

/// Whether a function has instances that other crates may make: type or const parameters, a
/// `where` clause, or an argument of type `impl Trait` (lifetimes alone make no instances)
fn replace_self(text: &str, owner: &str) -> String {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if text[i..].starts_with("Self")
            && (i == 0 || !word(b[i - 1]))
            && (i + 4 >= b.len() || !word(b[i + 4]))
        {
            out.push_str(owner);
            i += 4;
        } else {
            let c = text[i..].chars().next().unwrap_or(' ');
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn has_instances(sig: &syn::Signature, impl_generic: bool) -> bool {
    impl_generic
        || sig.generics.where_clause.is_some()
        || mentions(sig.inputs.to_token_stream(), "impl")
        || sig.generics.params.iter().any(|p| !matches!(p, syn::GenericParam::Lifetime(_)))
}

/// Whether a type has a reference or a lifetime that is not one the function declares: such a
/// lifetime is the compiler's to work out, which a boxed future cannot spell
fn undeclared_lifetime(ts: proc_macro2::TokenStream, declared: &std::collections::BTreeSet<String>) -> bool {
    let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
    for (at, t) in tokens.iter().enumerate() {
        match t {
            proc_macro2::TokenTree::Punct(p) if p.as_char() == '&' => {
                let next = tokens.get(at + 1);
                if !matches!(next, Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '\'') {
                    return true;
                }
            }
            proc_macro2::TokenTree::Punct(p) if p.as_char() == '\'' => {
                match tokens.get(at + 1) {
                    Some(proc_macro2::TokenTree::Ident(i)) => {
                        let name = i.to_string();
                        if name != "static" && !declared.contains(&name) {
                            return true;
                        }
                    }
                    _ => return true,
                }
            }
            proc_macro2::TokenTree::Group(g) => {
                if undeclared_lifetime(g.stream(), declared) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The type with every elided reference given one lifetime, `None` when it names a lifetime
fn one_lifetime(ts: proc_macro2::TokenStream, named: bool) -> Option<String> {
    let mut out = String::new();
    let mut tokens = ts.into_iter().peekable();
    while let Some(t) = tokens.next() {
        match t {
            // `'_` is an elided lifetime like the reference's, a named one is not ours to rename
            proc_macro2::TokenTree::Punct(p) if p.as_char() == '\'' => {
                match tokens.peek() {
                    Some(proc_macro2::TokenTree::Ident(i)) if i == "_" => {
                        tokens.next();
                        out.push_str("'__y ");
                    }
                    // a lifetime of the function itself stays what it is
                    Some(proc_macro2::TokenTree::Ident(i)) if named => {
                        out.push('\'');
                        out.push_str(&i.to_string());
                        out.push(' ');
                        tokens.next();
                    }
                    _ => return None,
                }
            }
            proc_macro2::TokenTree::Punct(p) if p.as_char() == '&' => {
                let named_next = named
                    && matches!(tokens.peek(), Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '\'');
                out.push_str(if named_next { "&" } else { "&'__y " });
            }
            proc_macro2::TokenTree::Punct(p) => {
                out.push(p.as_char());
                if p.spacing() == proc_macro2::Spacing::Alone {
                    out.push(' ');
                }
            }
            proc_macro2::TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    proc_macro2::Delimiter::Parenthesis => ("(", ")"),
                    proc_macro2::Delimiter::Brace => ("{", "}"),
                    proc_macro2::Delimiter::Bracket => ("[", "]"),
                    proc_macro2::Delimiter::None => ("", ""),
                };
                out.push_str(open);
                out.push_str(&one_lifetime(g.stream(), named)?);
                out.push_str(close);
                out.push(' ');
            }
            other => {
                out.push_str(&other.to_string());
                out.push(' ');
            }
        }
    }
    Some(out)
}

fn shape(
    sig: &syn::Signature,
    self_ty: Option<&str>,
    allow_async: bool,
    command: bool,
    generic: bool,
) -> Option<Shape> {
    let has_generics = !sig.generics.params.is_empty() || sig.generics.where_clause.is_some();
    if sig.constness.is_some()
        || (sig.asyncness.is_some() && !allow_async)
        || !matches!(sig.safety, syn::Safety::Default)
        || sig.abi.is_some()
        || sig.variadic.is_some()
        || (has_generics && !generic)
    {
        return None;
    }
    let mut out = Shape {
        lifetime_params: Vec::new(),
        lifetime_types: Vec::new(),
        borrowed: false,
        params: Vec::new(),
        types: Vec::new(),
        names: Vec::new(),
        receiver: None,
        ret: "()".into(),
        shown_ret: None,
        boxer: "",
        generics: sig.generics.params.to_token_stream().to_string(),
        where_: sig
            .generics
            .where_clause
            .as_ref()
            .map(|w| w.to_token_stream().to_string())
            .unwrap_or_default(),
    };
    for (i, arg) in sig.inputs.iter().enumerate() {
        match arg {
            syn::FnArg::Receiver(r) => {
                let owner = self_ty?;
                let (decl, ty) = match (&r.kind, &r.mutability) {
                    (syn::ReceiverKind::Reference(_, None, Some(_)), _) => {
                        ("&mut self".to_string(), format!("&mut {owner}"))
                    }
                    (syn::ReceiverKind::Reference(_, None, None), _) => {
                        ("&self".to_string(), format!("&{owner}"))
                    }
                    (syn::ReceiverKind::Reference(_, Some(lt), Some(_)), _) => {
                        (format!("&{} mut self", lt.to_token_stream()), format!("&{} mut {owner}", lt.to_token_stream()))
                    }
                    (syn::ReceiverKind::Reference(_, Some(lt), None), _) => {
                        (format!("&{} self", lt.to_token_stream()), format!("&{} {owner}", lt.to_token_stream()))
                    }
                    (syn::ReceiverKind::Value, Some(_)) => {
                        ("mut self".to_string(), owner.to_string())
                    }
                    (syn::ReceiverKind::Value, None) => ("self".to_string(), owner.to_string()),
                    (syn::ReceiverKind::Typed(_, t), _) => {
                        let shown = t.to_token_stream().to_string();
                        let m = if r.mutability.is_some() { "mut " } else { "" };
                        (format!("{m}self: {shown}"), replace_self(&shown, owner))
                    }
                    _ => return None,
                };
                out.receiver = Some(decl.clone());
                // an async method borrows its receiver for as long as its future lives
                if sig.asyncness.is_some() && decl.starts_with('&') {
                    out.borrowed = true;
                    out.lifetime_params.push(decl.replacen('&', "&'__y ", 1));
                    out.lifetime_types.push(ty.replacen('&', "&'__y ", 1));
                } else {
                    out.lifetime_params.push(decl.clone());
                    out.lifetime_types.push(ty.clone());
                }
                out.params.push(decl);
                out.types.push(ty);
                out.names.push("self".into());
            }
            syn::FnArg::Typed(t) => {
                let ty = t.ty.to_token_stream();
                // what a generic function takes as `impl Trait` is named by the call, not here
                let impl_arg = mentions(ty.clone(), "impl");
                if (impl_arg && !(generic && sig.asyncness.is_none())) || has_hole(ty.clone()) {
                    return None;
                }
                let mut name = format!("__a{i}");
                let mut decl = None;
                if command {
                    let syn::Pat::Ident(p) = &*t.pat else { return None };
                    if p.by_ref.is_some() || p.subpat.is_some() {
                        return None;
                    }
                    name = p.ident.to_string();
                    let attrs: String =
                        t.attrs.iter().map(|a| format!("{} ", a.to_token_stream())).collect();
                    decl = Some(format!("{attrs}{}{name}: {ty}", if p.mutability.is_some() { "mut " } else { "" }));
                }
                if sig.asyncness.is_some() {
                    out.borrowed |= borrows(ty.clone());
                    let lt = one_lifetime(ty.clone(), true)?;
                    out.lifetime_params.push(format!("{name}: {lt}"));
                    out.lifetime_types.push(lt);
                }
                out.params.push(decl.unwrap_or_else(|| format!("{name}: {ty}")));
                out.types.push(ty.to_string());
                out.names.push(name);
            }
        }
    }
    match &sig.output {
        syn::ReturnType::Default => {}
        syn::ReturnType::Type(_, ty) => {
            let ts = ty.to_token_stream();
            if let syn::Type::ImplTrait(it) = &**ty
                && sig.asyncness.is_none()
                && !has_hole(ts.clone())
            {
                let bounds = it
                    .bounds
                    .iter()
                    .filter(|b| !matches!(b, syn::TypeParamBound::PreciseCapture(_)))
                    .map(|b| b.to_token_stream().to_string())
                    .collect::<Vec<_>>()
                    .join(" + ");
                if mentions(it.bounds.to_token_stream(), "impl") {
                    return None;
                }
                let first = it.bounds.iter().find_map(|b| match b {
                    syn::TypeParamBound::Trait(t) => t.path.segments.last().map(|s| s.ident.to_string()),
                    _ => None,
                });
                let pinned = matches!(first.as_deref(), Some("Stream" | "Future"));
                out.shown_ret = Some(ts.to_string());
                out.boxer = if pinned { "::std::boxed::Box::pin" } else { "::std::boxed::Box::new" };
                // a trait object takes one lifetime bound, and the function may name it already
                let bounded = it.bounds.iter().any(|b| matches!(b, syn::TypeParamBound::Lifetime(_)));
                let life = if !bounded && borrows(ts.clone()) { " + '_" } else { "" };
                out.ret = if pinned {
                    format!("::std::pin::Pin<::std::boxed::Box<dyn {bounds}{life}>>")
                } else {
                    format!("::std::boxed::Box<dyn {bounds}{life}>")
                };
                return Some(out);
            }
            if mentions(ts.clone(), "impl") || has_hole(ts.clone()) {
                return None;
            }
            if sig.asyncness.is_some() && borrows(ts.clone()) {
                let declared: std::collections::BTreeSet<String> = sig
                    .generics
                    .params
                    .iter()
                    .filter_map(|p| match p {
                        syn::GenericParam::Lifetime(l) => Some(l.lifetime.ident.to_string()),
                        _ => None,
                    })
                    .collect();
                if !generic || undeclared_lifetime(ts.clone(), &declared) {
                    return None;
                }
            }
            out.ret = ts.to_string();
        }
    }
    Some(out)
}

/// The type of the pointer to a replacement, with the types left to the compiler: it takes them
/// from the call and from what the function returns. Written out, an elided lifetime often can't be
/// said in a `fn` pointer type (a return that borrows from `&self`, a lifetime a path hides)
fn pointer_type(shape: &Shape) -> String {
    // nothing would say that a call never returns
    let ret = if shape.ret == "!" { "!" } else { "_" };
    format!("fn({}) -> {ret}", vec!["_"; shape.names.len()].join(", "))
}

fn wrapper(vis: &str, name: &str, shape: &Shape, tail: &str, call: &str) -> String {
    let args = shape
        .names
        .iter()
        .map(|n| if n == "self" { "self".to_string() } else { n.clone() })
        .collect::<Vec<_>>()
        .join(", ");
    let sig_ty = if shape.shown_ret.is_some() {
        format!("fn({}) -> {}", shape.types.join(", "), shape.ret)
    } else {
        pointer_type(shape)
    };
    let body = format!("{call}({args})");
    if let Some(shown) = &shape.shown_ret {
        let boxed_name = format!("__yawn_boxed_{name}");
        let boxed_call = if call.starts_with("Self::") { format!("Self::{boxed_name}") } else { boxed_name.clone() };
        return format!(
            "{vis}fn {name}({params}) -> {shown} {{ if let Some(__p) = {rt}::entry_raw(concat!(module_path!(), {tail:?})) {{ let __f: {sig_ty} = unsafe {{ ::core::mem::transmute::<usize, {sig_ty}>(__p) }}; return __f({args}); }} {boxed_call}({args}) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn {boxed_name}({params}) -> {boxed} {{ {boxer}({body}) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
            params = shape.params.join(", "),
            boxed = shape.ret,
            boxer = shape.boxer,
            rt = runtime(),
        );
    }
    format!(
        "{vis}fn {name}({params}) -> {ret} {{ if let Some(__p) = {rt}::entry_raw(concat!(module_path!(), {tail:?})) {{ let __f: {sig_ty} = unsafe {{ ::core::mem::transmute::<usize, {sig_ty}>(__p) }}; return __f({args}); }} {body} }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
        params = shape.params.join(", "),
        ret = shape.ret,
        rt = runtime(),
    )
}

fn wrapper_async(vis: &str, name: &str, shape: &Shape, tail: &str, call: &str) -> String {
    let args = shape.names.join(", ");
    let (hr, generics, bound) =
        if shape.borrowed { ("for<'__y> ", "<'__y>", " + '__y") } else { ("", "", "") };
    let boxed = format!(
        "::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = {}>{bound}>>",
        shape.ret
    );
    let sig_ty = format!("{hr}fn({}) -> {boxed}", shape.lifetime_types.join(", "));
    let params = shape.params.join(", ");
    let boxed_params = shape.lifetime_params.join(", ");
    format!(
        "{vis}async fn {name}({params}) -> {ret} {{ if let Some(__p) = {rt}::entry_raw(concat!(module_path!(), {tail:?})) {{ let __f: {sig_ty} = unsafe {{ ::core::mem::transmute::<usize, {sig_ty}>(__p) }}; return {rt}::AssertSend(__f({args})).await; }} {call}({args}).await }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn __yawn_boxed_{name}{generics}({boxed_params}) -> {boxed} {{ ::std::boxed::Box::pin({call}({args})) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
        ret = shape.ret,
        rt = runtime(),
    )
}

fn vis_start(
    text: &str,
    starts: &[usize],
    vis: &syn::Visibility,
    fn_span: proc_macro2::Span,
) -> Option<usize> {
    match vis {
        syn::Visibility::Inherited => span_start(text, starts, fn_span),
        syn::Visibility::Public(t) => span_start(text, starts, t.span),
        syn::Visibility::Restricted(r) => span_start(text, starts, r.pub_token.span),
    }
}

fn vis_text(vis: &syn::Visibility) -> String {
    match vis {
        syn::Visibility::Inherited => String::new(),
        v => format!("{} ", v.to_token_stream()),
    }
}

struct Statics<'a> {
    text: &'a str,
    starts: &'a [usize],
    unit: String,
    seen: std::collections::BTreeMap<String, usize>,
    edits: Vec<Edit>,
}

struct LocalDecl {
    attrs: Vec<syn::Attribute>,
    vis: syn::Visibility,
    name: syn::Ident,
    ty: syn::Type,
    init: proc_macro2::TokenStream,
    is_const: bool,
}

struct LocalDecls(Vec<LocalDecl>);

impl syn::parse::Parse for LocalDecls {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut out = Vec::new();
        while !input.is_empty() {
            let attrs = input.call(syn::Attribute::parse_outer)?;
            let vis: syn::Visibility = input.parse()?;
            input.parse::<syn::Token![static]>()?;
            let name: syn::Ident = input.parse()?;
            input.parse::<syn::Token![:]>()?;
            let ty: syn::Type = input.parse()?;
            input.parse::<syn::Token![=]>()?;
            let (is_const, init) = if input.peek(syn::Token![const]) && input.peek2(syn::token::Brace) {
                input.parse::<syn::Token![const]>()?;
                let content;
                syn::braced!(content in input);
                (true, content.parse::<proc_macro2::TokenStream>()?)
            } else {
                (false, input.parse::<syn::Expr>()?.to_token_stream())
            };
            if input.peek(syn::Token![;]) {
                input.parse::<syn::Token![;]>()?;
            }
            out.push(LocalDecl { attrs, vis, name, ty, init, is_const });
        }
        Ok(LocalDecls(out))
    }
}

struct LazyDecls(Vec<LocalDecl>);

impl syn::parse::Parse for LazyDecls {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut out = Vec::new();
        while !input.is_empty() {
            let attrs = input.call(syn::Attribute::parse_outer)?;
            let vis: syn::Visibility = input.parse()?;
            input.parse::<syn::Token![static]>()?;
            input.parse::<syn::Token![ref]>()?;
            let name: syn::Ident = input.parse()?;
            input.parse::<syn::Token![:]>()?;
            let ty: syn::Type = input.parse()?;
            input.parse::<syn::Token![=]>()?;
            let init = input.parse::<syn::Expr>()?.to_token_stream();
            input.parse::<syn::Token![;]>()?;
            out.push(LocalDecl { attrs, vis, name, ty, init, is_const: false });
        }
        Ok(LazyDecls(out))
    }
}

impl Statics<'_> {
    fn symbol(&mut self, name: &str) -> String {
        let k = self.seen.entry(name.to_string()).or_insert(0);
        let symbol = format!("__yawn_s_{}_{}_{}", self.unit, name, k);
        *k += 1;
        symbol
    }

    fn thread_locals(&mut self, m: &syn::Macro) -> Option<()> {
        if m.path.segments.last()?.ident != "thread_local" {
            return None;
        }
        let decls: LocalDecls = syn::parse2(m.tokens.clone()).ok()?;
        let at = span_start(self.text, self.starts, m.path.segments.first()?.ident.span())?;
        let close = match &m.delimiter {
            syn::MacroDelimiter::Paren(d) => d.span.close(),
            syn::MacroDelimiter::Brace(d) => d.span.close(),
            syn::MacroDelimiter::Bracket(d) => d.span.close(),
        };
        let mut end = span_end(self.text, self.starts, close)?;
        if self.text[end..].trim_start().starts_with(';') {
            end += self.text[end..].find(';')? + 1;
        }
        let original = self.text.get(at..end)?.trim_end_matches(';').to_string();
        let mut out = format!("#[cfg(target_arch = \"wasm32\")] {original} ");
        for d in &decls.0 {
            let symbol = self.symbol(&d.name.to_string());
            let attrs: String =
                d.attrs.iter().map(|a| format!("{} ", a.to_token_stream())).collect();
            let ty = d.ty.to_token_stream();
            let init = if d.is_const {
                format!("const {{ {} }}", d.init)
            } else {
                format!("{{ {} }}", d.init)
            };
            out.push_str(&format!(
                "#[cfg(not(target_arch = \"wasm32\"))] {attrs}#[unsafe(export_name = {symbol:?})] {}static {}: ::std::thread::LocalKey<{ty}> = {{ ::std::thread_local! {{ static __HUSS_TL_INNER: {ty} = {init}; }} __HUSS_TL_INNER }}; ",
                vis_text(&d.vis),
                d.name,
            ));
        }
        self.edits.push(Edit { at, end, text: out });
        Some(())
    }
}

impl Statics<'_> {
    /// `lazy_static!`: a static the macro makes up inside a function has a name no other object can
    /// bind to, so each static becomes a named `LazyLock` of the same value
    fn lazy_statics(&mut self, m: &syn::Macro) -> Option<()> {
        if m.path.segments.last()?.ident != "lazy_static" {
            return None;
        }
        let decls: LazyDecls = syn::parse2(m.tokens.clone()).ok()?;
        let at = span_start(self.text, self.starts, m.path.segments.first()?.ident.span())?;
        let close = match &m.delimiter {
            syn::MacroDelimiter::Paren(d) => d.span.close(),
            syn::MacroDelimiter::Brace(d) => d.span.close(),
            syn::MacroDelimiter::Bracket(d) => d.span.close(),
        };
        let mut end = span_end(self.text, self.starts, close)?;
        if self.text[end..].trim_start().starts_with(';') {
            end += self.text[end..].find(';')? + 1;
        }
        let original = self.text.get(at..end)?.trim_end_matches(';').to_string();
        let mut out = format!("#[cfg(target_arch = \"wasm32\")] {original} ");
        for d in &decls.0 {
            let symbol = self.symbol(&d.name.to_string());
            let attrs: String =
                d.attrs.iter().map(|a| format!("{} ", a.to_token_stream())).collect();
            out.push_str(&format!(
                "#[cfg(not(target_arch = \"wasm32\"))] {attrs}#[unsafe(export_name = {symbol:?})] {}static {}: ::std::sync::LazyLock<{}> = ::std::sync::LazyLock::new(|| {{ {} }}); ",
                vis_text(&d.vis),
                d.name,
                d.ty.to_token_stream(),
                d.init,
            ));
        }
        self.edits.push(Edit { at, end, text: out });
        Some(())
    }
}

impl<'ast> syn::visit::Visit<'ast> for Statics<'_> {
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        if self.thread_locals(m).is_none() && self.lazy_statics(m).is_none() {
            syn::visit::visit_macro(self, m);
        }
    }

    fn visit_item_enum(&mut self, i: &'ast syn::ItemEnum) {
        let plain = !i.variants.is_empty()
            && i.variants.iter().all(|v| matches!(v.fields, syn::Fields::Unit) && v.discriminant.is_none())
            && !i.attrs.iter().any(|a| a.path().is_ident("repr") || a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
            && !is_test_only(&i.attrs);
        if plain && stable_enums() && let Some(at) = vis_start(self.text, self.starts, &i.vis, i.enum_token.span) {
            self.edits.push(Edit { at, end: at, text: "#[repr(u32)] ".to_string() });
        }
        syn::visit::visit_item_enum(self, i);
    }

    fn visit_item_static(&mut self, i: &'ast syn::ItemStatic) {
        let shared = i.attrs.iter().any(|a| {
            let p = a.path();
            p.is_ident("no_mangle")
                || p.is_ident("export_name")
                || p.is_ident("link_section")
                || p.is_ident("unsafe")
                || p.is_ident("thread_local")
        });
        if !shared && let Some(at) = vis_start(self.text, self.starts, &i.vis, i.static_token.span)
        {
            let name = i.ident.to_string();
            let symbol = self.symbol(&name);
            self.edits.push(Edit {
                at,
                end: at,
                text: format!("#[unsafe(export_name = {symbol:?})] "),
            });
        }
        syn::visit::visit_item_static(self, i);
    }
}

/// Whether every async function of the server's own modules may be made replaceable (their
/// futures must be `Send`, as the handlers' are), not just the handlers
/// How many files of the project's `src/` mention each word, to tell a `pub fn` only its own file knows
/// (so a change of its signature has no caller elsewhere to break) from one other files may call
static WORDS: std::sync::Mutex<Option<std::collections::HashMap<String, usize>>> =
    std::sync::Mutex::new(None);

/// Whether enums without fields are given a fixed size (`HUSS_STABLE_ENUMS=0` turns it off)
fn stable_enums() -> bool {
    std::env::var("HUSS_STABLE_ENUMS").map(|v| v != "0").unwrap_or(true)
}

/// Whether the variants of the enum `name` in `old` are the first ones of the enum in `new`, both
/// without fields
pub fn enum_appended(old: &str, new: &str, name: &str) -> bool {
    let list = |text: &str| -> Option<Vec<String>> {
        let file = syn::parse_file(text).ok()?;
        fn find<'a>(items: &'a [syn::Item], name: &str) -> Option<&'a syn::ItemEnum> {
            items.iter().find_map(|it| match it {
                syn::Item::Enum(e) if e.ident == name => Some(e),
                syn::Item::Mod(m) => m.content.as_ref().and_then(|(_, c)| find(c, name)),
                _ => None,
            })
        }
        let e = find(&file.items, name)?;
        let plain = e.variants.iter().all(|v| matches!(v.fields, syn::Fields::Unit) && v.discriminant.is_none())
            && !e.attrs.iter().any(|a| {
                (a.path().is_ident("repr") && a.meta.require_list().map(|l| l.tokens.to_string() != "u32").unwrap_or(true))
                    || a.path().is_ident("cfg")
                    || a.path().is_ident("cfg_attr")
            });
        plain.then(|| e.variants.iter().map(|v| v.ident.to_string()).collect())
    };
    match (list(old), list(new)) {
        (Some(a), Some(b)) => b.len() > a.len() && b[..a.len()] == a[..],
        _ => false,
    }
}

static TAG: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

static EXCLUDED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Names of functions that stay as they are (a mirror of them did not compile)
pub fn set_excluded(names: &[String]) {
    if let Ok(mut e) = EXCLUDED.lock() {
        *e = names.to_vec();
    }
}

fn excluded(name: &str) -> bool {
    EXCLUDED.lock().is_ok_and(|e| e.iter().any(|n| n == name))
}

static RUNTIME: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The path of the runtime the generated code calls (`::yawn::dynamic` unless set): a project that
/// is not a Yawn app names the `yawn-hot` crate here
pub fn set_runtime(path: &str) {
    if let Ok(mut r) = RUNTIME.lock() {
        *r = path.to_string();
    }
}

fn runtime() -> String {
    match RUNTIME.lock() {
        Ok(r) if !r.is_empty() => r.clone(),
        _ => "::yawn::dynamic".to_string(),
    }
}

/// What names the library the code being transformed belongs to ("" for the application): the
/// symbols of its statics must not be those of a file of the same name in another crate
pub fn set_tag(tag: &str) {
    if let Ok(mut t) = TAG.lock() {
        *t = tag.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    }
}

fn symbol_unit(unit: &str) -> String {
    let tag = TAG.lock().map(|t| t.clone()).unwrap_or_default();
    let unit: String = unit.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if tag.is_empty() { unit } else { format!("{tag}_{unit}") }
}

pub fn index_words(dirs: &[std::path::PathBuf]) {
    fn walk(dir: &Path, counts: &mut std::collections::HashMap<String, usize>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, counts);
            } else if p.extension().is_some_and(|x| x == "rs" || x == "rsx") {
                let Ok(text) = std::fs::read_to_string(&p) else { continue };
                let words: std::collections::HashSet<&str> = text
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .filter(|w| !w.is_empty())
                    .collect();
                for w in words {
                    *counts.entry(w.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    let mut counts = std::collections::HashMap::new();
    for dir in dirs {
        walk(dir, &mut counts);
    }
    if let Ok(mut g) = WORDS.lock() {
        *g = Some(counts);
    }
}

fn known_only_here(name: &str) -> bool {
    WORDS
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|m| m.get(name).copied() == Some(1)))
        .unwrap_or(false)
}

/// Treats every module like the server's own ones: its async functions become replaceable too (a
/// program that is not a Yawn app has no other kind)
pub static EVERYWHERE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub static ASYNC_ALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

struct Work<'a> {
    unit_path: String,
    text: &'a str,
    unit: String,
    sigs: Vec<String>,
    hot_pub: bool,
    starts: Vec<usize>,
    edits: Vec<Edit>,
    skeleton: Vec<(usize, usize)>,
    registered: Vec<Registered>,
    handlers: bool,
    async_all: bool,
    item_ranges: Vec<(usize, usize)>,
    item_names: Vec<String>,
    uses: Vec<(usize, usize)>,
    items_known: bool,
    gens: Vec<String>,
    impl_generic: bool,
    /// The associated types of the trait impl being read and the trait, so that `Self::Err` of a
    /// signature that moves to an inherent method is still understood
    assoc: Vec<String>,
    trait_path: String,
    /// The inline modules the function being looked at is in, as a path (`logic`, `a::b`)
    prefix: String,
    /// The `#[cfg]` of those modules
    mod_cfg: String,
}

/// The block of a body that moves to an inherent method, with the trait it was written in brought
/// into scope as the impl it came from had it
fn with_trait_scope(body: &str, trait_path: &str) -> String {
    let bare: String = {
        let mut depth = 0;
        let mut out = String::new();
        for c in trait_path.chars() {
            match c {
                '<' => depth += 1,
                '>' => depth -= 1,
                c if depth == 0 => out.push(c),
                _ => {}
            }
        }
        out.split_whitespace().collect::<Vec<_>>().join("")
    };
    match body.strip_prefix('{') {
        Some(rest) if !bare.is_empty() => format!("{{ #[allow(unused_imports)] use {bare} as _; {rest}"),
        _ => body.to_string(),
    }
}

/// Writes `Self::Name` as `<Self as Trait>::Name` for the names that are associated types
fn qualify_assoc(text: &str, names: &[String], trait_path: &str) -> String {
    if names.is_empty() {
        return text.to_string();
    }
    let b = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let word_start = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        if word_start && text[i..].starts_with("Self") {
            let mut j = i + 4;
            while j < b.len() && b[j] == b' ' {
                j += 1;
            }
            if text[j..].starts_with("::") {
                j += 2;
                while j < b.len() && b[j] == b' ' {
                    j += 1;
                }
                let k = text[j..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .map_or(text.len(), |n| j + n);
                if names.iter().any(|n| n == &text[j..k]) {
                    out.push_str(&format!("< Self as {trait_path} > :: {}", &text[j..k]));
                    i = k;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// What a top-level item is, for the dev build to tell which items an edit touched: a letter for
/// its kind (`f` function, `i` inherent impl, `t` trait impl, `u` use, `m` a `mod x;` that names a file, `c` a constant, `r` a `macro_rules!`, `o` anything else), then the
/// name of a type, function, constant..., the type of an `impl`, `-` for what has no name
fn item_name(item: &syn::Item) -> String {
    use syn::Item::*;
    let attrs: &[syn::Attribute] = match item {
        Mod(i) => &i.attrs,
        Fn(i) => &i.attrs,
        Impl(i) => &i.attrs,
        Use(i) => &i.attrs,
        Const(i) => &i.attrs,
        Static(i) => &i.attrs,
        Struct(i) => &i.attrs,
        Enum(i) => &i.attrs,
        Type(i) => &i.attrs,
        Trait(i) => &i.attrs,
        _ => &[],
    };
    if is_test_only(attrs) {
        return "x:test".to_string();
    }
    let kind = match item {
        Fn(_) => "f",
        Impl(i) if i.trait_.is_some() => "t",
        Impl(_) => "i",
        Use(_) => "u",
        Mod(m) if m.content.is_none() => "m",
        Const(_) => "c",
        Struct(_) | Enum(_) => "s",
        Trait(_) => "T",
        Macro(m) if m.ident.is_some() => "r",
        _ => "o",
    };
    let ident = match item {
        Struct(i) => Some(i.ident.to_string()),
        Enum(i) => Some(i.ident.to_string()),
        Union(i) => Some(i.ident.to_string()),
        Fn(i) => Some(i.sig.ident.to_string()),
        Const(i) => Some(i.ident.to_string()),
        Static(i) => Some(i.ident.to_string()),
        Type(i) => Some(i.ident.to_string()),
        Trait(i) => Some(i.ident.to_string()),
        Mod(i) => Some(i.ident.to_string()),
        Macro(m) => m.ident.as_ref().map(|i| i.to_string()),
        Impl(i) => match &*i.self_ty {
            syn::Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        },
        _ => None,
    };
    format!("{kind}:{}", ident.unwrap_or_else(|| "-".into()))
}

/// What of a struct or an enum decides how its values lie in memory, and nothing else: the kind,
/// the generics, the attributes that are not known to leave the layout alone, and for each field or
/// variant the type, in order. Names, visibility, docs and derives are left out, so an edit of
/// those is not a change of layout
fn layout_signature(text: &str) -> Option<String> {
    let item = syn::parse_str::<syn::Item>(text).ok()?;
    let quiet = |a: &syn::Attribute| {
        a.path().is_ident("doc")
            || a.path().is_ident("derive")
            || a.path().is_ident("allow")
            || a.path().is_ident("warn")
            || a.path().is_ident("deny")
            || a.path().is_ident("expect")
            || a.path().is_ident("must_use")
            || a.path().is_ident("serde")
    };
    let attrs = |list: &[syn::Attribute]| -> String {
        list.iter().filter(|a| !quiet(a)).map(|a| a.to_token_stream().to_string()).collect::<Vec<_>>().join(" ")
    };
    let fields = |f: &syn::Fields| -> String {
        let shape = match f {
            syn::Fields::Named(_) => "n",
            syn::Fields::Unnamed(_) => "u",
            syn::Fields::Unit => "-",
        };
        let inner: Vec<String> =
            f.iter().map(|x| format!("{}:{}", attrs(&x.attrs), x.ty.to_token_stream())).collect();
        format!("{shape}({})", inner.join(","))
    };
    match &item {
        syn::Item::Struct(i) => Some(format!(
            "struct {} {} {} {}",
            i.generics.to_token_stream(),
            i.generics.where_clause.to_token_stream(),
            attrs(&i.attrs),
            fields(&i.fields)
        )),
        syn::Item::Enum(i) => {
            let variants: Vec<String> = i
                .variants
                .iter()
                .map(|v| {
                    let d = v.discriminant.as_ref().map(|(_, e)| e.to_token_stream().to_string()).unwrap_or_default();
                    format!("{}{}={d}{}", v.ident, attrs(&v.attrs), fields(&v.fields))
                })
                .collect();
            Some(format!(
                "enum {} {} {} {}",
                i.generics.to_token_stream(),
                i.generics.where_clause.to_token_stream(),
                attrs(&i.attrs),
                variants.join("|")
            ))
        }
        _ => None,
    }
}

fn item_hashes(
    text: &str,
    ranges: &[(usize, usize)],
    names: &[String],
    cuts: &[(usize, usize)],
) -> Vec<String> {
    ranges
        .iter()
        .zip(names)
        .filter_map(|(&(a, b), name)| {
            let mut one = String::new();
            let mut at = a;
            for &(ca, cb) in cuts.iter().filter(|&&(ca, cb)| ca < b && cb > a) {
                one.push_str(text.get(at..ca.max(at))?);
                at = cb.max(at);
            }
            one.push_str(text.get(at..b)?);
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let body = without_bodies(&one);
            let key = if name.starts_with("s:") { layout_signature(&body).unwrap_or(body) } else { body };
            std::hash::Hash::hash(&key, &mut h);
            Some(format!("{:016x}@{name}", std::hash::Hasher::finish(&h)))
        })
        .collect()
}

fn item_range(text: &str, starts: &[usize], item: &syn::Item) -> Option<(usize, usize)> {
    let tokens: Vec<proc_macro2::TokenTree> = item.to_token_stream().into_iter().collect();
    let first = span_start(text, starts, tokens.first()?.span())?;
    let last = span_end(text, starts, tokens.last()?.span())?;
    Some((first, last))
}

impl Work<'_> {
    /// Whether the function, or a module around it, is only there for the server, where an `async fn`
    /// can be boxed as `Send` as the handlers are
    fn server_only(&self, own: &str) -> bool {
        let cfg = format!("{}{own}", self.mod_cfg);
        cfg.contains("not") && cfg.contains("wasm32")
    }

    fn is_excluded(&self, name: &str) -> bool {
        excluded(name) || excluded(&format!("{}|{name}", self.unit_path))
    }

    /// A method of `impl Trait for Type`: the method keeps its place and signature and calls the
    /// replaceable body, which lives in an inherent method of the type (added after the impl)
    fn trait_method(
        &mut self,
        owner: &str,
        trait_name: &str,
        f: &syn::ImplItemFn,
        bodies: &mut String,
        impl_generic: bool,
    ) -> Option<()> {
        let name = f.sig.ident.to_string();
        let both = format!("{trait_name}_{name}");
        if !plain_attrs(&f.attrs) || name.starts_with("__yawn") || self.is_excluded(&both) {
            return None;
        }
        let is_async = f.sig.asyncness.is_some();
        let generic = impl_generic
            || !f.sig.generics.params.is_empty()
            || f.sig.generics.where_clause.is_some()
            || mentions(f.sig.inputs.to_token_stream(), "impl");
        if generic && !GENERICS.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let shape = shape(&f.sig, Some(owner), (is_async && self.handlers) || (generic && is_async), true, generic)?;
        if generic {
            return self.generic_trait_method(&both, f, &shape, bodies, impl_generic);
        }
        let starts = &self.starts;
        let text = self.text;
        let open = span_start(text, starts, f.block.brace_token.span.open())?;
        let close = span_end(text, starts, f.block.brace_token.span.close())?;
        let body_text = with_trait_scope(text.get(open..close)?, &self.trait_path);
        let key = format!("::{owner}::{trait_name}::{name}");
        let body = format!("__yawn_body_{both}");
        let args = shape.names.join(", ");
        let rt = runtime();
        let ret = &shape.ret;
        let body_ret = qualify_assoc(ret, &self.assoc, &self.trait_path);
        let body_params: Vec<String> =
            shape.params.iter().map(|p| qualify_assoc(p, &self.assoc, &self.trait_path)).collect();
        let delegation = if is_async {
            let boxed = format!(
                "::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = {ret}> + '__y>>"
            );
            let sig_ty = format!("for<'__y> fn({}) -> {boxed}", shape.lifetime_types.join(", "));
            format!(
                "{{ if let Some(__p) = {rt}::entry_raw(concat!(module_path!(), {key:?})) {{ let __f: {sig_ty} = unsafe {{ ::core::mem::transmute::<usize, {sig_ty}>(__p) }}; return {rt}::AssertSend(__f({args})).await; }} <{owner}>::{body}({args}).await }}"
            )
        } else {
            let sig_ty = pointer_type(&shape);
            format!(
                "{{ if let Some(__p) = {rt}::entry_raw(concat!(module_path!(), {key:?})) {{ let __f: {sig_ty} = unsafe {{ ::core::mem::transmute::<usize, {sig_ty}>(__p) }}; return __f({args}); }} <{owner}>::{body}({args}) }}"
            )
        };
        let target = if is_async {
            let boxed = format!(
                "::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = {ret}> + '__y>>"
            );
            bodies.push_str(&format!(
                "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] async fn {body}({}) -> {body_ret} {body_text} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn __yawn_boxed_{both}<'__y>({}) -> {boxed} {{ ::std::boxed::Box::pin(<{owner}>::{body}({args})) }} ",
                body_params.join(", "),
                shape.lifetime_params.join(", "),
            ));
            format!("<{owner}>::__yawn_boxed_{both}")
        } else {
            bodies.push_str(&format!(
                "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn {body}({}) -> {body_ret} {body_text} ",
                body_params.join(", "),
            ));
            format!("<{owner}>::{body}")
        };
        self.edits.push(Edit { at: open, end: close, text: delegation });
        self.skeleton.push((open + 1, close.saturating_sub(1)));
        self.registered.push(Registered { key, target, cfg: String::new() });
        Some(())
    }

    /// The generic case of [`trait_method`](Self::trait_method): the instance of the body is found
    /// by its symbol, so nothing needs a key
    fn generic_trait_method(
        &mut self,
        both: &str,
        f: &syn::ImplItemFn,
        shape: &Shape,
        bodies: &mut String,
        impl_generic: bool,
    ) -> Option<()> {
        let is_async = f.sig.asyncness.is_some();
        let n = shape.names.len();
        if n > 24 {
            return None;
        }
        let starts = &self.starts;
        let text = self.text;
        let open = span_start(text, starts, f.block.brace_token.span.open())?;
        let close = span_end(text, starts, f.block.brace_token.span.close())?;
        let body_text = with_trait_scope(text.get(open..close)?, &self.trait_path);
        let hash = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&(&shape.generics, &shape.where_, &shape.types, &shape.ret), &mut h);
            format!("{:08x}", std::hash::Hasher::finish(&h) as u32)
        };
        if self.is_excluded(&format!("{both}_{hash}")) {
            return None;
        }
        let body = format!("__yawn_body_{both}_{hash}");
        let turbo = turbo_of(&f.sig.generics);
        let args = shape.names.join(", ");
        let rt = runtime();
        let ret = &shape.ret;
        let gens = if shape.generics.is_empty() { String::new() } else { format!("<{}>", shape.generics) };
        let params = shape.params.join(", ");
        let call = format!("Self::{body}{turbo}");
        let delegation = if is_async {
            let boxed_name = format!("__yawn_boxed_{both}_{hash}");
            let (boxed_gens, boxed_where) = boxed_generics(&f.sig.generics, true);
            let boxed = format!(
                "::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = {ret}> + '__y>>"
            );
            bodies.push_str(&format!(
                "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] async fn {body}{gens}({params}) -> {ret} {} {body_text} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn {boxed_name}{boxed_gens}({}) -> {boxed} {boxed_where} {{ ::std::boxed::Box::pin({call}({args})) }} ",
                shape.where_,
                shape.lifetime_params.join(", "),
            ));
            format!(
                "{{ if let Some(__f) = {rt}::fwd{n}(Self::{boxed_name}{turbo}) {{ return {rt}::AssertSend(__f({args})).await; }} {call}({args}).await }}"
            )
        } else {
            bodies.push_str(&format!(
                "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn {body}{gens}({params}) -> {ret} {} {body_text} ",
                shape.where_,
            ));
            format!("{{ let __f = {rt}::hot{n}({call}); __f({args}) }}")
        };
        let body_hash = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&body_text, &mut h);
            format!("{:016x}", std::hash::Hasher::finish(&h))
        };
        if has_instances(&f.sig, impl_generic) {
            self.gens.push(format!("{}.{both}#{body_hash}", self.gens.len()));
        }
        self.edits.push(Edit { at: open, end: close, text: delegation });
        self.skeleton.push((open + 1, close.saturating_sub(1)));
        Some(())
    }

    fn function(
        &mut self,
        vis: &syn::Visibility,
        sig: &syn::Signature,
        block: &syn::Block,
        attrs: &[syn::Attribute],
        self_ty: Option<&str>,
    ) -> Option<()> {
        let name = sig.ident.to_string();
        let command = self_ty.is_none() && attrs.iter().any(is_command);
        let allowed = if command {
            attrs.iter().all(|a| plain_attr(a) || is_command(a) || is_cfg(a))
        } else {
            attrs.iter().all(|a| plain_attr(a) || is_cfg(a))
        };
        let cfg: String = attrs
            .iter()
            .filter(|a| is_cfg(a))
            .map(|a| format!("{} ", a.to_token_stream()))
            .collect();
        if !allowed || name.starts_with("__yawn") || name == "main" || self.is_excluded(&name) {
            return None;
        }
        let is_async = sig.asyncness.is_some();
        let handler = matches!(
            name.as_str(),
            "get" | "post" | "put" | "patch" | "delete" | "head" | "options"
        ) || self.async_all;
        let generic = !sig.generics.params.is_empty()
            || sig.generics.where_clause.is_some()
            || self.impl_generic
            || mentions(sig.inputs.to_token_stream(), "impl");
        if generic && (!GENERICS.load(std::sync::atomic::Ordering::Relaxed) || !cfg.is_empty()) {
            return None;
        }
        let shape = shape(
            sig,
            self_ty,
            ((self.handlers || self.server_only(&cfg)) && handler && is_async) || (generic && is_async),
            command,
            generic,
        )?;
        let starts = &self.starts;
        let text = self.text;
        let ident_at = span_start(text, starts, sig.ident.span())?;
        let ident_end = span_end(text, starts, sig.ident.span())?;
        let open = span_start(text, starts, block.brace_token.span.open())?;
        let close = span_end(text, starts, block.brace_token.span.close())?;
        let begin = match (vis, &sig.asyncness) {
            (syn::Visibility::Inherited, Some(a)) => span_start(text, starts, a.span)?,
            _ => vis_start(text, starts, vis, sig.fn_token.span)?,
        };
        if generic {
            let hash = {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(
                    &(&shape.generics, &shape.where_, &shape.types, &shape.ret),
                    &mut h,
                );
                format!("{:08x}", std::hash::Hasher::finish(&h) as u32)
            };
            if self.is_excluded(&format!("{name}_{hash}")) {
                return None;
            }
            let body_name = format!("__yawn_body_{name}_{hash}");
            let turbo = turbo_of(&sig.generics);
            let prefix = if self_ty.is_some() { "Self::" } else { "" };
            let call = format!("{prefix}{body_name}{turbo}");
            let n = shape.names.len();
            if n > 24 {
                return None;
            }
            let args = shape.names.join(", ");
            let gens =
                if shape.generics.is_empty() { String::new() } else { format!("<{}>", shape.generics) };
            let rt = runtime();
            let params = shape.params.join(", ");
            let w = if is_async {
                let boxed_name = format!("__yawn_boxed_{name}_{hash}");
                let (boxed_gens, boxed_where) = boxed_generics(&sig.generics, self_ty.is_some());
                let boxed = format!(
                    "::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = {}> + '__y>>",
                    shape.ret
                );
                format!(
                    "{vis}async fn {name}{gens}({params}) -> {ret} {where_} {{ if let Some(__f) = {rt}::fwd{n}({prefix}{boxed_name}{turbo}) {{ return {rt}::AssertSend(__f({args})).await; }} {call}({args}).await }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn {boxed_name}{boxed_gens}({lparams}) -> {boxed} {boxed_where} {{ ::std::boxed::Box::pin({call}({args})) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
                    vis = vis_text(vis),
                    ret = shape.ret,
                    where_ = shape.where_,
                    lparams = shape.lifetime_params.join(", "),
                )
            } else {
                if let Some(shown) = &shape.shown_ret {
                    let boxed_name = format!("__yawn_boxed_{name}_{hash}");
                    format!(
                        "{vis}fn {name}{gens}({params}) -> {shown} {where_} {{ let __f = {rt}::hot{n}({prefix}{boxed_name}{turbo}); __f({args}) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] fn {boxed_name}{gens}({params}) -> {boxed} {where_} {{ {boxer}({call}({args})) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
                        vis = vis_text(vis),
                        boxed = shape.ret,
                        boxer = shape.boxer,
                        where_ = shape.where_,
                    )
                } else {
                    format!(
                        "{vis}fn {name}{gens}({params}) -> {ret} {where_} {{ let __f = {rt}::hot{n}({call}); __f({args}) }} #[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
                        vis = vis_text(vis),
                        ret = shape.ret,
                        where_ = shape.where_,
                    )
                }
            };
            let body_hash = {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                std::hash::Hash::hash(text.get(open..close)?, &mut h);
                format!("{:016x}", std::hash::Hasher::finish(&h))
            };
            if has_instances(sig, self.impl_generic) {
                self.gens.push(format!("{}.{name}#{body_hash}", self.gens.len()));
            }
            self.edits.push(Edit { at: begin, end: begin, text: w });
            self.edits.push(Edit { at: ident_at, end: ident_end, text: body_name });
            self.skeleton.push((open + 1, close.saturating_sub(1)));
            return Some(());
        }
        let inherited = matches!(vis, syn::Visibility::Inherited);
        let hot_pub = self_ty.is_none() && !inherited && !self.handlers && self.hot_pub;
        let private = self_ty.is_none()
            && (inherited
                || hot_pub
                || (matches!(vis, syn::Visibility::Public(_))
                    && !self.handlers
                    && known_only_here(&name)));
        let sig_hash = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&(&shape.types, &shape.ret, is_async), &mut h);
            format!("{:08x}", std::hash::Hasher::finish(&h) as u32)
        };
        let key_tail = match self_ty {
            Some(ty) => format!("::{ty}::{name}"),
            None if private => format!("::{name}#{sig_hash}"),
            None => format!("::{name}"),
        };
        let vis_prefix = if hot_pub {
            self.sigs.push(format!("{name}#{sig_hash}"));
            format!(
                "#[unsafe(export_name = \"__yawn_pub_{}_{}{name}_{sig_hash}\")] {}",
                self.unit,
                if self.prefix.is_empty() { String::new() } else { format!("{}_", self.prefix.replace("::", "_")) },
                vis_text(vis)
            )
        } else {
            vis_text(vis)
        };
        let body_name = format!("__yawn_body_{name}");
        let call = match (self_ty, shape.receiver.is_some()) {
            (Some(_), _) => format!("Self::{body_name}"),
            (None, _) => body_name.clone(),
        };
        let target = match (self_ty, is_async) {
            (Some(ty), true) => format!("<{ty}>::__yawn_boxed_{name}"),
            // what is registered has to return what the pointer to it is read as: the box
            (Some(ty), false) if shape.shown_ret.is_some() => format!("<{ty}>::__yawn_boxed_{name}"),
            (Some(ty), false) => format!("<{ty}>::{body_name}"),
            (None, true) => format!("__yawn_boxed_{name}"),
            (None, false) if shape.shown_ret.is_some() => format!("__yawn_boxed_{name}"),
            (None, false) => body_name.clone(),
        };
        let w = if is_async {
            wrapper_async(&vis_prefix, &name, &shape, &key_tail, &call)
        } else {
            wrapper(&vis_prefix, &name, &shape, &key_tail, &call)
        };
        if command {
            // the macro reads these from the function that keeps the name; the body's own has none
            for arg in &sig.inputs {
                if let syn::FnArg::Typed(t) = arg {
                    for a in &t.attrs {
                        let from = span_start(text, starts, a.pound_token.span)?;
                        let to = span_end(text, starts, a.bracket_token.span.close())?;
                        self.edits.push(Edit { at: from, end: to, text: String::new() });
                    }
                }
            }
        }
        let w = if cfg.is_empty() {
            w
        } else {
            w.replace(
                "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ",
                &format!("{cfg}#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] "),
            )
        };
        self.edits.push(Edit { at: begin, end: begin, text: w });
        self.edits.push(Edit { at: ident_at, end: ident_end, text: body_name });
        if private {
            self.skeleton.push((begin, close));
        } else {
            self.skeleton.push((open + 1, close.saturating_sub(1)));
        }
        let (key_tail, target) = if self.prefix.is_empty() {
            (key_tail, target)
        } else {
            (format!("::{}{key_tail}", self.prefix), format!("{}::{target}", self.prefix))
        };
        self.registered.push(Registered { key: key_tail, target, cfg: format!("{}{cfg}", self.mod_cfg) });
        Some(())
    }

    /// The plain functions of an inline module: they are replaceable too, registered under the path
    /// of the module
    fn module(&mut self, m: &syn::ItemMod) {
        let Some((_, items)) = &m.content else { return };
        if !m.attrs.iter().all(|a| plain_attr(a) || is_cfg(a)) {
            return;
        }
        let cfg: String = m
            .attrs
            .iter()
            .filter(|a| is_cfg(a))
            .map(|a| format!("{} ", a.to_token_stream()))
            .collect();
        let saved = (self.prefix.clone(), self.mod_cfg.clone());
        let name = m.ident.to_string();
        self.prefix = if self.prefix.is_empty() { name } else { format!("{}::{name}", self.prefix) };
        self.mod_cfg.push_str(&cfg);
        for item in items {
            match item {
                syn::Item::Fn(f) => {
                    self.function(&f.vis, &f.sig, &f.block, &f.attrs, None);
                }
                syn::Item::Mod(inner) => self.module(inner),
                _ => {}
            }
        }
        (self.prefix, self.mod_cfg) = saved;
    }
}

fn includes_rewritten(text: &str, dir: &Path) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'scan: loop {
        let mut next: Option<(usize, usize)> = None;
        for name in ["include_str!", "include_bytes!", "include!"] {
            if let Some(i) = rest.find(name)
                && next.is_none_or(|(j, _)| i < j)
            {
                next = Some((i, name.len()));
            }
        }
        let Some((i, len)) = next else { break 'scan };
        out.push_str(&rest[..i + len]);
        rest = &rest[i + len..];
        let trimmed = rest.trim_start();
        let inner = trimmed.strip_prefix('(')?;
        let open = &rest[..rest.len() - trimmed.len() + 1];
        let inner_trim = inner.trim_start();
        let mut lead = inner[..inner.len() - inner_trim.len()].to_string();
        let mut inner_trim = inner_trim;
        let mut joined = false;
        if let Some(r) = inner_trim.strip_prefix("concat!") {
            let r = r.trim_start();
            let r = r.strip_prefix('(')?;
            let r_trim = r.trim_start();
            lead.push_str("concat!(");
            lead.push_str(&r[..r.len() - r_trim.len()]);
            inner_trim = r_trim;
            joined = true;
        }
        // a path that is not written here (`$file` in a macro, `env!("OUT_DIR")`) stays as it is:
        // the copy of the sources has the files beside it
        let Some(lit) = inner_trim.strip_prefix('"') else { continue 'scan };
        let end = lit.find('"')?;
        let path = &lit[..end];
        if path.contains('\\') {
            return None;
        }
        let after = &lit[end + 1..];
        if !joined && !after.trim_start().starts_with(')') {
            return None;
        }
        out.push_str(open);
        out.push_str(&lead);
        let full = if Path::new(path).is_absolute() {
            path.to_string()
        } else {
            dir.join(path).to_string_lossy().replace('\\', "/")
        };
        out.push_str(&format!("{full:?}"));
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

fn has_path_attr(text: &str) -> bool {
    text.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("#[path") || t.starts_with("#![path")
    })
}

/// The text of the mirror of a source file: its relative `include_*!` paths made absolute, and its
/// eligible functions made replaceable. `None` when the file uses something the mirror cannot
/// keep working (a computed include, a `#[path]`). `unit` names the file, so that the function that
/// registers its replacements has a name of its own.
/// A hash of what the browser's build of a module is made of: every item but those that are only
/// there for the server (`#[cfg(not(target_arch = "wasm32"))]`). It does not change when only the
/// server's code does. `None` when the text does not parse
pub fn wasm_view(text: &str) -> Option<u64> {
    fn server_only(attrs: &[syn::Attribute]) -> bool {
        attrs.iter().any(|a| {
            a.path().is_ident("cfg") && {
                let t = a.to_token_stream().to_string();
                t.contains("not") && t.contains("wasm32")
            }
        })
    }
    fn walk(items: &[syn::Item], h: &mut std::collections::hash_map::DefaultHasher) {
        for item in items {
            let attrs: &[syn::Attribute] = match item {
                syn::Item::Fn(i) => &i.attrs,
                syn::Item::Mod(i) => &i.attrs,
                syn::Item::Struct(i) => &i.attrs,
                syn::Item::Enum(i) => &i.attrs,
                syn::Item::Impl(i) => &i.attrs,
                syn::Item::Static(i) => &i.attrs,
                syn::Item::Const(i) => &i.attrs,
                syn::Item::Use(i) => &i.attrs,
                syn::Item::Type(i) => &i.attrs,
                syn::Item::Trait(i) => &i.attrs,
                _ => &[],
            };
            if server_only(attrs) {
                continue;
            }
            match item {
                syn::Item::Mod(m) if m.content.is_some() => {
                    std::hash::Hash::hash(&m.ident.to_string(), h);
                    walk(m.content.as_ref().map(|(_, i)| i.as_slice()).unwrap_or(&[]), h);
                }
                _ => std::hash::Hash::hash(&item.to_token_stream().to_string(), h),
            }
        }
    }
    let file = syn::parse_file(text).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    walk(&file.items, &mut h);
    Some(std::hash::Hasher::finish(&h))
}

/// Whether [`transform`] makes every item of a module public, so that a library built later against
/// the compiled crate can use what the module keeps private
pub static PUBLICIZE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `text` with every module-level item, field and inherent method made `pub` (visibility only:
/// nothing else moves, so the lines stay where they were)
pub fn publicize(text: &str) -> String {
    let Ok(file) = syn::parse_file(text) else { return text.to_string() };
    let starts = line_starts(text);
    let mut edits: Vec<Edit> = Vec::new();
    publicize_items(text, &starts, &file.items, &mut edits);
    edits.sort_by_key(|e| (e.at, e.end));
    let mut out = String::with_capacity(text.len() + edits.len() * 4);
    let mut at = 0;
    for e in edits {
        if e.at < at {
            continue;
        }
        out.push_str(&text[at..e.at]);
        out.push_str(&e.text);
        at = e.end;
    }
    out.push_str(&text[at..]);
    out
}

fn publicize_one(
    text: &str,
    starts: &[usize],
    vis: &syn::Visibility,
    whole: proc_macro2::TokenStream,
    edits: &mut Vec<Edit>,
) {
    let mut tokens = whole.into_iter().peekable();
    while matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '#') {
        tokens.next();
        tokens.next();
    }
    let Some(first) = tokens.next() else { return };
    match vis {
        syn::Visibility::Public(_) => {}
        syn::Visibility::Inherited => {
            if let Some(at) = span_start(text, starts, first.span()) {
                edits.push(Edit { at, end: at, text: "pub ".into() });
            }
        }
        _ => {
            let last = tokens.next().unwrap_or_else(|| first.clone());
            if let (Some(at), Some(end)) =
                (span_start(text, starts, first.span()), span_end(text, starts, last.span()))
            {
                edits.push(Edit { at, end, text: "pub".into() });
            }
        }
    }
}

fn publicize_fields(text: &str, starts: &[usize], fields: &syn::Fields, edits: &mut Vec<Edit>) {
    for field in fields.iter() {
        publicize_one(text, starts, &field.vis, field.to_token_stream(), edits);
    }
}

fn publicize_items(text: &str, starts: &[usize], items: &[syn::Item], edits: &mut Vec<Edit>) {
    for item in items {
        match item {
            syn::Item::Fn(f) => publicize_one(text, starts, &f.vis, item.to_token_stream(), edits),
            syn::Item::Const(c) => publicize_one(text, starts, &c.vis, item.to_token_stream(), edits),
            syn::Item::Static(c) => publicize_one(text, starts, &c.vis, item.to_token_stream(), edits),
            syn::Item::Type(c) => publicize_one(text, starts, &c.vis, item.to_token_stream(), edits),
            syn::Item::Trait(c) => publicize_one(text, starts, &c.vis, item.to_token_stream(), edits),
            syn::Item::Struct(c) => {
                publicize_one(text, starts, &c.vis, item.to_token_stream(), edits);
                publicize_fields(text, starts, &c.fields, edits);
            }
            syn::Item::Union(c) => publicize_one(text, starts, &c.vis, item.to_token_stream(), edits),
            syn::Item::Enum(c) => publicize_one(text, starts, &c.vis, item.to_token_stream(), edits),
            syn::Item::Mod(m) => {
                publicize_one(text, starts, &m.vis, item.to_token_stream(), edits);
                if let Some((_, inner)) = &m.content {
                    publicize_items(text, starts, inner, edits);
                }
            }
            syn::Item::Impl(i) if i.trait_.is_none() => {
                for member in &i.items {
                    match member {
                        syn::ImplItem::Fn(f) => {
                            publicize_one(text, starts, &f.vis, member.to_token_stream(), edits)
                        }
                        syn::ImplItem::Const(c) => {
                            publicize_one(text, starts, &c.vis, member.to_token_stream(), edits)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// What a library that only replaces the bodies of a transformed module needs of the module's text:
/// its `use` lines, the functions that hold the bodies, and the registration of them, with the
/// inline modules around the bodies kept (each opens with a glob of what the module has in the
/// crate it came from: `{HOME}` stands for the path of the file's module there). The bodies of
/// methods become functions of their own, taking the receiver as the first argument, since a
/// library cannot add methods to a type of another crate. `None` for what cannot be done that way
/// (a generic impl, a receiver with a type of its own)
pub fn patch_parts(text: &str) -> Option<String> {
    let file = syn::parse_file(text).ok()?;
    let starts = line_starts(text);
    let mut register: Option<&syn::ItemFn> = None;
    for item in &file.items {
        if let syn::Item::Fn(f) = item
            && f.sig.ident.to_string().starts_with("__yawn_register_fns_")
        {
            register = Some(f);
        }
    }
    let mut all: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> =
        Default::default();
    for item in &file.items {
        if let syn::Item::Impl(i) = item
            && i.trait_.is_none()
        {
            let ty = i.self_ty.to_token_stream().to_string();
            for member in &i.items {
                if let syn::ImplItem::Fn(f) = member
                    && patch_method(&f.sig.ident.to_string())
                {
                    if !i.generics.params.is_empty() || i.generics.where_clause.is_some() {
                        return None;
                    }
                    let name = f.sig.ident.to_string();
                    let free = format!("__patch_{}_{name}", patch_sanitize(&ty));
                    all.entry(ty.clone()).or_default().insert(name, free);
                }
            }
        }
    }
    let mut targets: Vec<String> = Vec::new();
    let mut registered = String::new();
    if let Some(register) = register {
        for stmt in &register.block.stmts {
            let syn::Stmt::Expr(syn::Expr::Call(call), _) = stmt else { return None };
            let mut args = call.args.iter();
            let key = args.next()?;
            let mut target = args.next()?;
            while let syn::Expr::Cast(c) = target {
                target = &c.expr;
            }
            let syn::Expr::Path(p) = target else { return None };
            let mut last = None;
            for seg in &p.path.segments {
                if !seg.arguments.is_none()
                    || matches!(seg.ident.to_string().as_str(), "Self" | "crate" | "super" | "self")
                {
                    return None;
                }
                last = Some(seg.ident.to_string());
            }
            let last = last?;
            let shown = match &p.qself {
                Some(q) => {
                    let ty = q.ty.to_token_stream().to_string();
                    all.get(&ty)?.get(&last)?.clone()
                }
                None => {
                    targets.push(last);
                    p.path.to_token_stream().to_string()
                }
            };
            let attrs: String = call.attrs.iter().map(|a| format!("{} ", a.to_token_stream())).collect();
            registered.push_str(&format!(
                "{attrs}{}({}, {shown} as *const () as usize);\n",
                call.func.to_token_stream(),
                key.to_token_stream()
            ));
        }
    }
    let (mut out, _) = patch_items(text, &starts, &file.items, &[], &targets, &all)?;
    if let Some(register) = register {
        let attrs: String = register.attrs.iter().map(|a| format!("{} ", a.to_token_stream())).collect();
        out.push_str(&format!(
            "{attrs}pub extern \"C\" fn {}() {{\n{registered}}}\n",
            register.sig.ident
        ));
    }
    Some(out)
}

fn patch_method(name: &str) -> bool {
    name == "__yawn_body"
        || name == "__yawn_register"
        || name.starts_with("__yawn_body_")
        || name.starts_with("__yawn_boxed_")
}

fn patch_sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect()
}

type PatchNames = std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

fn is_colons(tokens: &[TokenTree], at: usize) -> bool {
    matches!((tokens.get(at), tokens.get(at + 1)),
        (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)))
            if a.as_char() == ':' && b.as_char() == ':' && a.spacing() == proc_macro2::Spacing::Joint)
}

/// The tokens of a method turned into those of a function: `self` is `__self`, `Self` is the type,
/// and a path to a method that became a function is the function
fn patch_rewrite(
    ts: proc_macro2::TokenStream,
    ty: Option<&proc_macro2::TokenStream>,
    all: &PatchNames,
) -> proc_macro2::TokenStream {
    let tokens: Vec<TokenTree> = ts.into_iter().collect();
    let own = ty.and_then(|t| all.get(&t.to_string()));
    let mut out: Vec<TokenTree> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Group(g) => {
                let mut inner = proc_macro2::Group::new(g.delimiter(), patch_rewrite(g.stream(), ty, all));
                inner.set_span(g.span());
                out.push(TokenTree::Group(inner));
            }
            TokenTree::Ident(id) if id == "self" && !is_colons(&tokens, i + 1) => {
                out.push(TokenTree::Ident(proc_macro2::Ident::new("__self", id.span())));
            }
            TokenTree::Ident(id) if id == "Self" => {
                if is_colons(&tokens, i + 1)
                    && let Some(TokenTree::Ident(m)) = tokens.get(i + 3)
                    && let Some(free) = own.and_then(|o| o.get(&m.to_string()))
                {
                    out.push(TokenTree::Ident(proc_macro2::Ident::new(free, id.span())));
                    i += 4;
                    continue;
                }
                match ty {
                    Some(t) => out.extend(t.clone()),
                    None => out.push(tokens[i].clone()),
                }
            }
            TokenTree::Ident(id) if is_colons(&tokens, i + 1) => {
                if let Some(TokenTree::Ident(m)) = tokens.get(i + 3)
                    && let Some(free) = all.get(&id.to_string()).and_then(|o| o.get(&m.to_string()))
                {
                    out.push(TokenTree::Ident(proc_macro2::Ident::new(free, id.span())));
                    i += 4;
                    continue;
                }
                out.push(tokens[i].clone());
            }
            other => out.push(other.clone()),
        }
        i += 1;
    }
    out.into_iter().collect()
}

fn patch_function(f: &syn::ImplItemFn, ty: &syn::Type, free: &str, all: &PatchNames) -> Option<String> {
    let sig = &f.sig;
    let mut params: Vec<proc_macro2::TokenStream> = Vec::new();
    for arg in &sig.inputs {
        match arg {
            syn::FnArg::Receiver(r) => {
                let m = r.mutability.map(|_| quote::quote!(mut));
                let param = match &r.kind {
                    syn::ReceiverKind::Reference(_, lifetime, refmut) => {
                        let lt = lifetime.as_ref().map(|l| quote::quote!(#l));
                        let rm = refmut.map(|_| quote::quote!(mut));
                        quote::quote!(__self: & #lt #rm #ty)
                    }
                    syn::ReceiverKind::Value => quote::quote!(#m __self: #ty),
                    syn::ReceiverKind::Typed(_, t) => quote::quote!(#m __self: #t),
                    _ => return None,
                };
                params.push(param);
            }
            other => params.push(other.to_token_stream()),
        }
    }
    let name = proc_macro2::Ident::new(free, proc_macro2::Span::call_site());
    let (asyncness, generics, output, block) = (&sig.asyncness, &sig.generics, &sig.output, &f.block);
    let where_clause = &sig.generics.where_clause;
    let ts = quote::quote! {
        #[allow(warnings)] pub #asyncness fn #name #generics ( #(#params),* ) #output #where_clause #block
    };
    let ty_tokens = ty.to_token_stream();
    Some(patch_rewrite(ts, Some(&ty_tokens), all).to_string())
}

fn patch_items(
    text: &str,
    starts: &[usize],
    items: &[syn::Item],
    path: &[String],
    targets: &[String],
    all: &PatchNames,
) -> Option<(String, bool)> {
    let mut out = String::new();
    let mut any = false;
    for item in items {
        let keep = match item {
            syn::Item::Use(_) => true,
            syn::Item::Const(c) => !c.attrs.iter().any(|a| a.path().is_ident("cfg") && a.to_token_stream().to_string().contains("test")),
            syn::Item::Fn(f) => {
                let name = f.sig.ident.to_string();
                let is_test = f.attrs.iter().any(|a| {
                    a.path().is_ident("test")
                        || (a.path().is_ident("cfg") && a.to_token_stream().to_string().contains("test"))
                });
                let is_reg = name.starts_with("__yawn_register_fns_");
                let hot = targets.contains(&name)
                    || name.starts_with("__yawn_body_")
                    || name.starts_with("__yawn_boxed_");
                any |= hot;
                hot || (!is_test && !is_reg)
            }
            syn::Item::Static(s) => {
                let name = s.ident.to_string();
                if name.starts_with("__YAWN_REGISTER") {
                    let attrs: String = s.attrs.iter().map(|a| format!("{} ", a.to_token_stream())).collect();
                    let rest = patch_rewrite(
                        {
                            let mut c = s.clone();
                            c.attrs.clear();
                            c.to_token_stream()
                        },
                        None,
                        all,
                    );
                    out.push_str(&format!("{attrs}{rest}\n"));
                    any = true;
                }
                let is_yawn_static = s.attrs.iter().any(|a| a.to_token_stream().to_string().contains("__yawn_s_"));
                name.starts_with("__YAWN_FNS") || is_yawn_static
            }
            syn::Item::Impl(i) if i.trait_.is_none() && path.is_empty() => {
                for member in &i.items {
                    if let syn::ImplItem::Fn(f) = member {
                        let name = f.sig.ident.to_string();
                        if patch_method(&name) {
                            let ty = i.self_ty.to_token_stream().to_string();
                            let free = all.get(&ty)?.get(&name)?;
                            out.push_str(&patch_function(f, &i.self_ty, free, all)?);
                            out.push('\n');
                            any = true;
                        }
                    }
                }
                false
            }
            syn::Item::Mod(m) => {
                let Some((_, inner)) = &m.content else { continue };
                let mut inner_path = path.to_vec();
                inner_path.push(m.ident.to_string());
                let (body, hot) = patch_items(text, starts, inner, &inner_path, targets, all)?;
                if hot {
                    any = true;
                    let attrs: String = m
                        .attrs
                        .iter()
                        .filter(|a| matches!(a.style, syn::AttrStyle::Outer))
                        .map(|a| format!("{} ", a.to_token_stream()))
                        .collect();
                    let name = m.ident.to_string();
                    let home = inner_path.join("::");
                    out.push_str(&format!(
                        "{attrs}pub mod {name} {{\npub use {{HOME}}::{home}::*;\n{body}}}\n"
                    ));
                }
                false
            }
            _ => false,
        };
        if keep {
            let (a, b) = item_range(text, starts, item)?;
            out.push_str(&text[a..b]);
            out.push('\n');
        }
    }
    Some((out, any))
}

pub fn transform(text: &str, source_dir: &Path, unit: &str) -> Option<String> {
    let out = transform_unpublic(text, source_dir, unit)?;
    if PUBLICIZE.load(std::sync::atomic::Ordering::Relaxed) {
        Some(publicize(&out))
    } else {
        Some(out)
    }
}

fn transform_unpublic(text: &str, source_dir: &Path, unit: &str) -> Option<String> {
    // a byte order mark is only allowed first, where the replacements are not put
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if has_path_attr(text) {
        return None;
    }
    let text = includes_rewritten(text, source_dir)?;
    let Ok(file) = syn::parse_file(&text) else { return Some(text) };
    let mut work = Work {
        text: &text,
        unit_path: unit.to_string(),
        unit: symbol_unit(unit),
        sigs: Vec::new(),
        hot_pub: HOT_PUB.load(std::sync::atomic::Ordering::Relaxed),
        starts: line_starts(&text),
        edits: Vec::new(),
        skeleton: Vec::new(),
        registered: Vec::new(),
        handlers: EVERYWHERE.load(std::sync::atomic::Ordering::Relaxed)
            || Path::new(unit).starts_with("api")
            || Path::new(unit).starts_with("server")
            || Path::new(unit) == Path::new("server.rs"),
        async_all: ASYNC_ALL.load(std::sync::atomic::Ordering::Relaxed),
        item_ranges: Vec::new(),
        item_names: Vec::new(),
        uses: Vec::new(),
        items_known: true,
        gens: Vec::new(),
        impl_generic: false,
        assoc: Vec::new(),
        trait_path: String::new(),
        prefix: String::new(),
        mod_cfg: String::new(),
    };
    for item in &file.items {
        let private_use =
            matches!(item, syn::Item::Use(u) if matches!(u.vis, syn::Visibility::Inherited));
        match item_range(&text, &work.starts, item) {
            Some(r) if private_use => work.uses.push(r),
            Some(r) => {
                work.item_ranges.push(r);
                work.item_names.push(item_name(item));
            }
            None => work.items_known = false,
        }
        if private_use {
            continue;
        }
        match item {
            syn::Item::Fn(f) => {
                work.function(&f.vis, &f.sig, &f.block, &f.attrs, None);
            }
            syn::Item::Mod(m) => work.module(m),
            syn::Item::Impl(i)
                if i.trait_.is_none()
                    && (GENERICS.load(std::sync::atomic::Ordering::Relaxed)
                        || (i.generics.params.is_empty() && i.generics.where_clause.is_none()))
                    && i.modifiers.defaultness.is_none()
                    && i.unsafety.is_none()
                    && plain_attrs(&i.attrs) =>
            {
                let ty = i.self_ty.to_token_stream();
                if mentions(ty.clone(), "impl") || mentions(ty.clone(), "_") {
                    continue;
                }
                let generic = !i.generics.params.is_empty() || i.generics.where_clause.is_some();
                let ty = if generic { "Self".to_string() } else { ty.to_string() };
                work.impl_generic = generic;
                for member in &i.items {
                    if let syn::ImplItem::Fn(f) = member {
                        work.function(&f.vis, &f.sig, &f.block, &f.attrs, Some(&ty));
                    }
                }
                work.impl_generic = false;
            }
            syn::Item::Impl(i)
                if i.trait_.is_some()
                    && (GENERICS.load(std::sync::atomic::Ordering::Relaxed)
                        || (i.generics.params.is_empty() && i.generics.where_clause.is_none()))
                    && i.modifiers.defaultness.is_none()
                    && i.unsafety.is_none()
                    && i.attrs.iter().all(|a| plain_attr(a) || is_async_trait(a)) =>
            {
                let owner = i.self_ty.to_token_stream();
                let impl_generic = !i.generics.params.is_empty() || i.generics.where_clause.is_some();
                let simple = matches!(&*i.self_ty, syn::Type::Path(p)
                    if p.qself.is_none()
                        && (impl_generic
                            || GENERICS.load(std::sync::atomic::Ordering::Relaxed)
                            || p.path.segments.iter().all(|s| s.arguments.is_none())));
                if !simple || mentions(owner.clone(), "impl") || has_hole(owner.clone()) {
                    continue;
                }
                let header = format!(
                    "impl{} {} {}",
                    if i.generics.params.is_empty() {
                        String::new()
                    } else {
                        format!("<{}>", i.generics.params.to_token_stream())
                    },
                    owner,
                    i.generics.where_clause.as_ref().map(|w| w.to_token_stream().to_string()).unwrap_or_default()
                );
                let owner = if impl_generic { "Self".to_string() } else { owner.to_string() };
                // `From<&str>` and `From<String>` are two traits to the type that has both
                let Some(trait_name) = i.trait_.as_ref().and_then(|t| {
                    let last = t.0.segments.last()?.ident.to_string();
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    std::hash::Hash::hash(&t.0.to_token_stream().to_string(), &mut h);
                    Some(format!("{last}{:08x}", std::hash::Hasher::finish(&h) as u32))
                }) else {
                    continue;
                };
                let mut bodies = String::new();
                work.assoc = i
                    .items
                    .iter()
                    .filter_map(|m| match m {
                        syn::ImplItem::Type(t) => Some(t.ident.to_string()),
                        _ => None,
                    })
                    .collect();
                work.trait_path = i.trait_.as_ref().map(|t| t.0.to_token_stream().to_string()).unwrap_or_default();
                for member in &i.items {
                    if let syn::ImplItem::Fn(f) = member {
                        work.trait_method(&owner, &trait_name, f, &mut bodies, impl_generic);
                    }
                }
                if !bodies.is_empty()
                    && let Some((_, end)) = item_range(&text, &work.starts, item)
                {
                    work.edits.push(Edit {
                        at: end,
                        end,
                        text: format!(
                            "\n#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] {header} {{ {bodies} }}\n"
                        ),
                    });
                }
            }
            _ => {}
        }
    }
    let mut statics = Statics {
        text: &text,
        starts: &work.starts,
        unit: symbol_unit(unit),
        seen: Default::default(),
        edits: Vec::new(),
    };
    syn::visit::Visit::visit_file(&mut statics, &file);
    work.edits.extend(statics.edits);
    if work.edits.is_empty() {
        if work.items_known && !unit.is_empty() {
            let mut items = item_hashes(&text, &work.item_ranges, &work.item_names, &[]);
            items.sort();
            let mut uses = work.uses.clone();
            uses.sort();
            let skeleton = without_bodies(&cut(&text, &uses)?);
            let mut out = text.clone();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&cold_line(&text, &work.starts, &[]));
            out.push_str(&outside_line(&skeleton));
            out.push_str(&format!("{ITEMS}{}\n", items.join(" ")));
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&skeleton, &mut h);
            out.push_str(&format!("{SKELETON}{:016x}\n", std::hash::Hasher::finish(&h)));
            return Some(out);
        }
        return Some(text);
    }
    finish(work, unit)
}

pub fn statics_only(text: &str, unit: &str) -> Option<String> {
    let text = text.to_string();
    let Ok(file) = syn::parse_file(&text) else { return Some(text) };
    let starts = line_starts(&text);
    let mut statics = Statics {
        text: &text,
        starts: &starts,
        unit: symbol_unit(unit),
        seen: Default::default(),
        edits: Vec::new(),
    };
    syn::visit::Visit::visit_file(&mut statics, &file);
    let mut edits = statics.edits;
    edits.sort_by_key(|e| e.at);
    let mut out = String::with_capacity(text.len() + edits.len() * 60);
    let mut at = 0;
    for e in &edits {
        out.push_str(text.get(at..e.at)?);
        out.push_str(&e.text);
        at = e.end;
    }
    out.push_str(text.get(at..)?);
    Some(lift_unsafe_ban(out))
}

/// `text` without what the generated code of a component keeps between its body markers: those
/// bodies are swapped by their own mechanism, so editing one leaves the skeleton as it was
fn without_bodies(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for line in text.lines() {
        let t = line.trim();
        if t == BODY_BEGIN {
            inside = true;
        } else if t == BODY_END {
            inside = false;
        } else if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// `text` without the given ranges (sorted, not overlapping)
fn cut(text: &str, ranges: &[(usize, usize)]) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for &(a, b) in ranges {
        out.push_str(text.get(last..a.max(last))?);
        last = b.max(last);
        if text.get(last..).is_some_and(|rest| rest.starts_with('\n')) {
            last += 1;
        }
    }
    out.push_str(text.get(last..)?);
    Some(out)
}


/// How often the constants and macros of a file are named outside the bodies the program looks up
/// again, as `name:count`
fn outside_line(skeleton: &str) -> String {
    let skeleton = &without_uses(skeleton);
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let b = skeleton.as_bytes();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        if ident(b[i]) && (i == 0 || !ident(b[i - 1])) {
            let mut j = i;
            while j < b.len() && ident(b[j]) {
                j += 1;
            }
            let w = &skeleton[i..j];
            let shouting = w.len() > 1
                && w.bytes().any(|c| c.is_ascii_uppercase())
                && !w.bytes().any(|c| c.is_ascii_lowercase());
            if shouting || b.get(j) == Some(&b'!') {
                *counts.entry(w.to_string()).or_default() += 1;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    let list: Vec<String> = counts.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    format!("{OUTSIDE}{}\n", list.join(" "))
}

/// `text` without its `use` declarations, which only name what other code defines
fn without_uses(text: &str) -> String {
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

pub fn outside(text: &str) -> std::collections::BTreeMap<String, usize> {
    for line in text.lines().rev().take(12) {
        if let Some(rest) = line.strip_prefix(OUTSIDE) {
            return rest
                .split_whitespace()
                .filter_map(|x| x.rsplit_once(':'))
                .filter_map(|(k, v)| Some((k.to_string(), v.parse().ok()?)))
                .collect();
        }
    }
    std::collections::BTreeMap::new()
}

/// What the structs, enums and statics of a file say about where a value of a type can live
#[derive(Default)]
pub struct Types {
    /// A struct or an enum, with the names its fields are made of
    pub fields: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// The names of what stays alive between calls: statics, thread locals and the shared state of the app
    pub roots: std::collections::BTreeSet<String>,
    /// The structs and enums that code outside their module can name
    pub public: std::collections::BTreeSet<String>,
    /// The names that stand where a value of an enum around them may use the room an enum leaves
    /// unused (in `Option<..>`, in the payload of an enum, in a generic of unknown layout): adding a
    /// variant to an enum named here changes how those values are stored
    pub exposed: std::collections::BTreeSet<String>,
}

/// What a generic argument of these keeps to itself: a value in them lies the same way whatever it is
const SHIELDS: [&str; 17] = [
    "Vec", "Box", "Arc", "Rc", "HashMap", "BTreeMap", "HashSet", "BTreeSet", "VecDeque", "Mutex", "RwLock",
    "RefCell", "Cell", "OnceLock", "DashMap", "DashSet", "IndexMap",
];

fn exposed_in(tokens: proc_macro2::TokenStream, stack: &mut Vec<String>, into: &mut std::collections::BTreeSet<String>) {
    let mut it = tokens.into_iter().peekable();
    while let Some(tt) = it.next() {
        match tt {
            proc_macro2::TokenTree::Ident(i) => {
                let name = i.to_string();
                if matches!(it.peek(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '<') {
                    it.next();
                    stack.push(name);
                } else if stack.last().is_some_and(|a| a.is_empty() || !SHIELDS.contains(&a.as_str())) {
                    into.insert(name);
                }
            }
            proc_macro2::TokenTree::Punct(p) if p.as_char() == '<' => stack.push(String::new()),
            proc_macro2::TokenTree::Punct(p) if p.as_char() == '>' => {
                stack.pop();
            }
            proc_macro2::TokenTree::Group(g) => exposed_in(g.stream(), stack, into),
            _ => {}
        }
    }
}

fn idents_of(tokens: proc_macro2::TokenStream, into: &mut std::collections::BTreeSet<String>) {
    for tt in tokens {
        match tt {
            proc_macro2::TokenTree::Ident(i) => {
                into.insert(i.to_string());
            }
            proc_macro2::TokenTree::Group(g) => idents_of(g.stream(), into),
            _ => {}
        }
    }
}

pub fn types(text: &str) -> Types {
    struct V(Types);
    impl<'ast> syn::visit::Visit<'ast> for V {
        fn visit_item_struct(&mut self, i: &'ast syn::ItemStruct) {
            let mut names = std::collections::BTreeSet::new();
            idents_of(i.fields.to_token_stream(), &mut names);
            self.0.fields.entry(i.ident.to_string()).or_default().extend(names);
            exposed_in(i.fields.to_token_stream(), &mut Vec::new(), &mut self.0.exposed);
            if !matches!(i.vis, syn::Visibility::Inherited) {
                self.0.public.insert(i.ident.to_string());
            }
            if i.ident == "Data" {
                self.0.roots.insert("Data".into());
            }
            syn::visit::visit_item_struct(self, i);
        }
        fn visit_item_trait(&mut self, i: &'ast syn::ItemTrait) {
            self.0.fields.entry(i.ident.to_string()).or_default();
            if !matches!(i.vis, syn::Visibility::Inherited) {
                self.0.public.insert(i.ident.to_string());
            }
            syn::visit::visit_item_trait(self, i);
        }
        fn visit_item_enum(&mut self, i: &'ast syn::ItemEnum) {
            let mut names = std::collections::BTreeSet::new();
            for v in &i.variants {
                idents_of(v.fields.to_token_stream(), &mut names);
                idents_of(v.fields.to_token_stream(), &mut self.0.exposed);
            }
            self.0.fields.entry(i.ident.to_string()).or_default().extend(names);
            if !matches!(i.vis, syn::Visibility::Inherited) {
                self.0.public.insert(i.ident.to_string());
            }
            syn::visit::visit_item_enum(self, i);
        }
        fn visit_item_static(&mut self, i: &'ast syn::ItemStatic) {
            idents_of(i.ty.to_token_stream(), &mut self.0.roots);
            idents_of(i.expr.to_token_stream(), &mut self.0.roots);
            exposed_in(i.ty.to_token_stream(), &mut Vec::new(), &mut self.0.exposed);
            syn::visit::visit_item_static(self, i);
        }
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            let last = m.path.segments.last().map(|s| s.ident.to_string()).unwrap_or_default();
            if matches!(last.as_str(), "thread_local" | "lazy_static" | "static_cell" | "singleton") {
                idents_of(m.tokens.clone(), &mut self.0.roots);
            }
        }
    }
    let mut v = V(Types::default());
    if let Ok(file) = syn::parse_file(text) {
        syn::visit::Visit::visit_file(&mut v, &file);
    }
    v.0
}

/// Code that only a test build has: `#[cfg(test)]` and `#[test]`
fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg")
                && a.meta.require_list().is_ok_and(|l| l.tokens.to_string().trim() == "test"))
    })
}

/// The functions with a body that no swap carries, as `hash` of their tokens
fn cold_line(text: &str, starts: &[usize], swapped: &[(usize, usize)]) -> String {
    struct Cold<'a> {
        text: &'a str,
        starts: &'a [usize],
        swapped: &'a [(usize, usize)],
        out: Vec<String>,
        names: std::collections::BTreeSet<String>,
    }
    impl Cold<'_> {
        fn one(&mut self, block: &syn::Block, whole: proc_macro2::TokenStream) {
            let open = span_start(self.text, self.starts, block.brace_token.span.open());
            let swapped = open.is_some_and(|o| self.swapped.iter().any(|&(a, b)| a <= o + 1 && o < b));
            if swapped {
                return;
            }
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&whole.to_string(), &mut h);
            self.out.push(format!("{:016x}", std::hash::Hasher::finish(&h)));
            idents_of(whole, &mut self.names);
        }
    }
    impl<'a, 'ast> syn::visit::Visit<'ast> for Cold<'a> {
        fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
            if !is_test_only(&i.attrs) {
                syn::visit::visit_item_mod(self, i);
            }
        }
        fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
            if !is_test_only(&i.attrs) {
                self.one(&i.block, i.to_token_stream());
            }
        }
        fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
            if !is_test_only(&i.attrs) {
                self.one(&i.block, i.to_token_stream());
            }
        }
        fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
            if let Some(b) = &i.default {
                self.one(b, i.to_token_stream());
            }
        }
    }
    let Ok(file) = syn::parse_file(text) else { return String::new() };
    let mut v = Cold { text, starts, swapped, out: Vec::new(), names: Default::default() };
    syn::visit::Visit::visit_file(&mut v, &file);
    v.out.sort();
    let names: Vec<String> = v.names.into_iter().collect();
    format!("{COLD}{}\n{COLD_NAMES}{}\n", v.out.join(" "), names.join(" "))
}

pub fn lift_unsafe_ban(text: String) -> String {
    if !text.contains("unsafe_code") {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        let inner = t.starts_with("#![forbid(") || t.starts_with("#![deny(");
        if inner && t.contains("unsafe_code") && t.trim_end().ends_with(")]") {
            let args = t.trim_end().trim_end_matches(")]");
            let args = args.split_once('(').map(|x| x.1).unwrap_or("");
            let kept: Vec<&str> = args.split(',').map(str::trim).filter(|a| !a.is_empty() && *a != "unsafe_code").collect();
            let lead = &line[..line.len() - t.len()];
            let verb = if t.starts_with("#![forbid(") { "forbid" } else { "deny" };
            if kept.is_empty() {
                out.push_str(lead);
                out.push_str("#![allow(unsafe_code)]");
            } else {
                out.push_str(&format!("{lead}#![{verb}({})] #![allow(unsafe_code)]", kept.join(", ")));
            }
            if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

fn finish(work: Work<'_>, unit: &str) -> Option<String> {
    let text = work.text;
    let mut cuts = work.skeleton.clone();
    cuts.sort();
    let mut with_uses = cuts.clone();
    with_uses.extend(work.uses.iter().copied());
    with_uses.sort();
    let skeleton = without_bodies(&cut(text, &with_uses)?);
    let items: Option<Vec<String>> =
        work.items_known.then(|| item_hashes(text, &work.item_ranges, &work.item_names, &cuts));
    let mut edits = work.edits;
    edits.sort_by_key(|e| (e.at, e.end));
    // a body that moves to a function of its own takes its text with it: what was to be edited
    // inside stays as it was in the copy
    let spans: Vec<(usize, usize)> = edits.iter().filter(|e| e.end > e.at).map(|e| (e.at, e.end)).collect();
    edits.retain(|e| !spans.iter().any(|&(a, b)| a < e.at && e.end <= b));
    let mut out = String::with_capacity(text.len() + edits.len() * 400);
    let mut at = 0;
    for e in &edits {
        out.push_str(text.get(at..e.at)?);
        out.push_str(&e.text);
        at = e.end;
    }
    out.push_str(text.get(at..)?);
    let out = lift_unsafe_ban(out);
    let mut out = out;
    let ident: String =
        symbol_unit(unit);
    let registrar = format!("__yawn_register_fns_{ident}");
    let calls = work
        .registered
        .iter()
        .map(|r| {
            format!(
                "{}{}::register_raw(concat!(module_path!(), {:?}), {} as *const () as usize);",
                r.cfg, runtime(), r.key, r.target
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] #[unsafe(no_mangle)] pub extern \"C\" fn {registrar}() {{ {calls} }}\n"
    ));
    out.push_str(&format!(
        "#[cfg(target_os = \"linux\")] #[allow(non_upper_case_globals)] #[used] #[unsafe(link_section = \".init_array\")] static __YAWN_FNS_{ident}: extern \"C\" fn() = {registrar};\n"
    ));
    out.push_str(&format!(
        "#[cfg(target_os = \"macos\")] #[allow(non_upper_case_globals)] #[used] #[unsafe(link_section = \"__DATA,__mod_init_func\")] static __YAWN_FNS_MAC_{ident}: extern \"C\" fn() = {registrar};\n"
    ));
    out.push_str(&cold_line(text, &work.starts, &work.skeleton));
    out.push_str(&outside_line(&skeleton));
    if !work.gens.is_empty() {
        out.push_str(&format!("{GENS}{}\n", work.gens.join(" ")));
    }
    let mut sigs = work.sigs.clone();
    sigs.sort();
    if !sigs.is_empty() {
        out.push_str(&format!("{SIGS}{}\n", sigs.join(" ")));
    }
    if let Some(items) = items {
        let mut items = items;
        items.sort();
        out.push_str(&format!("{ITEMS}{}\n", items.join(" ")));
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&skeleton, &mut h);
    out.push_str(&format!("{SKELETON}{:016x}\n", std::hash::Hasher::finish(&h)));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"use std::fmt;

/// Adds.
#[inline]
pub fn add(a: u32, (b, c): (u32, u32)) -> u32 {
    a + b + c
}

pub(crate) fn name(s: &str) -> &str
{
    s
}

fn generic<T>(t: T) -> T { t }
async fn later() {}
pub fn lit() -> &'static str { include_str!("x.json") }

pub struct Entry(u32);

impl Entry {
    pub fn new(n: u32) -> Self { Entry(n) }
    pub fn get(&self) -> u32 { self.0 }
    fn bump(&mut self, by: u32) { self.0 += by }
    fn take(self) -> u32 { self.0 }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, "{}", self.0) }
}
"#;

    #[test]
    fn keeps_the_lines_and_parses() {
        let out = transform(SAMPLE, Path::new("/p/src"), "m").unwrap();
        println!("{out}");
        syn::parse_file(&out).unwrap();
        let before: Vec<&str> = SAMPLE.lines().collect();
        let after: Vec<&str> = out.lines().collect();
        assert!(after.len() > before.len());
        assert!(out.contains("__yawn_body_add"));
        assert!(out.contains("__yawn_body_new"));
        // bodies carry the type's name, `__yawn_body_Entry_fmt` and the like, so they're not snake case
        assert!(!out.contains("#[allow(dead_code, clippy::all)]"), "{out}");
        assert!(!out.contains("__yawn_body_generic"));
        assert!(!out.contains("__yawn_body_later"));
        assert!(!out.contains("__yawn_body_fmt"));
        assert!(out.contains("\"/p/src/x.json\""));
        for (i, l) in before.iter().enumerate() {
            if l.contains("a + b + c") || l.trim() == "s" {
                assert_eq!(after[i], *l);
            }
        }
    }

    #[test]
    fn publicize_opens_everything() {
        let text = "const A: u32 = 1;\npub(crate) fn f() {}\n#[derive(Debug)]\nstruct S { a: u32, pub b: u32 }\nstruct T(u32);\nimpl S { fn m(&self) {} pub fn n() {} }\nimpl Drop for S { fn drop(&mut self) {} }\nmod inner { static X: u8 = 0; async fn g() {} }\nuse std::fmt;\n";
        let out = publicize(text);
        assert_eq!(
            out,
            "pub const A: u32 = 1;\npub fn f() {}\n#[derive(Debug)]\npub struct S { pub a: u32, pub b: u32 }\npub struct T(pub u32);\nimpl S { pub fn m(&self) {} pub fn n() {} }\nimpl Drop for S { fn drop(&mut self) {} }\npub mod inner { pub static X: u8 = 0; pub async fn g() {} }\nuse std::fmt;\n"
        );
    }

    #[test]
    fn a_public_function_can_change_its_signature_without_changing_the_skeleton() {
        let text = "pub fn shown() -> u32 { helper(1) }\nfn helper(x: u32) -> u32 { x + 1 }\npub struct S(u32);\n";
        let last = |t: &str| t.lines().last().unwrap().to_string();
        let a = transform(text, Path::new("/p/src"), "m").unwrap();
        let b = transform(
            &text.replace("x: u32) -> u32 { x + 1 }", "x: u64, y: u64) -> u32 { (x + y) as u32 }"),
            Path::new("/p/src"),
            "m",
        )
        .unwrap();
        let c = transform(
            &text.replace("pub fn shown() -> u32", "pub fn shown() -> u64"),
            Path::new("/p/src"),
            "m",
        )
        .unwrap();
        let d = transform(
            &text.replace("pub struct S(u32)", "pub struct S(u64)"),
            Path::new("/p/src"),
            "m",
        )
        .unwrap();
        assert_eq!(last(&a), last(&b));
        assert_eq!(last(&a), last(&c));
        assert_ne!(last(&a), last(&d));
        assert_ne!(sigs(&a), sigs(&c));
        assert_eq!(sigs(&a), sigs(&b));
        assert!(sigs(&a).contains_key("shown"));
        assert!(a.contains("export_name = \"__yawn_pub_m_shown_"));
    }

    #[test]
    fn a_body_edit_keeps_the_skeleton_and_a_struct_edit_changes_it() {
        let a = transform(SAMPLE, Path::new("/p/src"), "m").unwrap();
        let b =
            transform(&SAMPLE.replace("a + b + c", "a * b * c"), Path::new("/p/src"), "m").unwrap();
        let c = transform(
            &SAMPLE.replace("pub struct Entry(u32);", "pub struct Entry(u64);"),
            Path::new("/p/src"),
            "m",
        )
        .unwrap();
        let tail = |t: &str| t.lines().last().unwrap().to_string();
        assert_ne!(a, b);
        assert_eq!(tail(&a), tail(&b));
        assert_ne!(tail(&a), tail(&c));
    }

    #[test]
    fn a_private_use_edit_keeps_the_skeleton() {
        let tail = |t: &str| t.lines().last().unwrap().to_string();
        let a = transform(SAMPLE, Path::new("/p/src"), "m").unwrap();
        let b =
            transform(&format!("use std::fmt::Write as _;\n{SAMPLE}"), Path::new("/p/src"), "m")
                .unwrap();
        assert_eq!(tail(&a), tail(&b));
    }
}

#[cfg(test)]
mod patch_tests {
    #[test]
    fn typed_receiver_becomes_a_parameter() {
        let src = "struct A; impl A { fn f(self: Box<Self>) -> u8 { 1 } }\n";
        let out = crate::transform(src, std::path::Path::new("."), "t").unwrap();
        let out = super::patch_parts(&out).unwrap();
        assert!(out.contains("__self : Box < A >"), "{out}");
    }
}

#[cfg(test)]
mod elision_tests {
    #[test]
    fn the_pointer_to_a_replacement_leaves_its_types_to_the_compiler() {
        let src = "struct A; impl A { pub fn f(&self, p: &str) -> Option<&u8> { None } }\n";
        let out = crate::transform(src, std::path::Path::new("."), "t").unwrap();
        assert!(out.contains("transmute::<usize, fn(_, _) -> _>"), "{out}");
    }

    #[test]
    fn an_impl_trait_return_with_a_lifetime_gets_no_second_one() {
        let src = "struct A(Vec<u8>); impl A { pub fn f(&self) -> impl Iterator<Item = &u8> + '_ { self.0.iter() } }\n";
        let out = crate::transform(src, std::path::Path::new("."), "t").unwrap();
        assert!(!out.contains("'_ + '_"), "{out}");
    }

    #[test]
    fn a_method_returning_impl_trait_registers_the_boxed_body() {
        let src = "pub struct A(Vec<u8>); impl A { pub fn f(&self) -> impl Iterator<Item = &u8> { self.0.iter() } }\n";
        let out = crate::transform(src, std::path::Path::new("."), "t").unwrap();
        assert!(out.contains("<A>::__yawn_boxed_f as *const ()"), "{out}");
    }

    #[test]
    fn an_include_of_a_macro_argument_keeps_the_file_replaceable() {
        let src = "macro_rules! m { ($f:expr) => { include_bytes!($f) }; }\npub fn g() -> u8 { 1 }\n";
        let out = crate::transform(src, std::path::Path::new("."), "t").unwrap();
        assert!(out.contains("include_bytes!($f)") && out.contains("__yawn_body_g"), "{out}");
    }
}
