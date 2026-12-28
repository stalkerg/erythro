//! Lower one source file to owned declarations. No syn nodes or spans enter a cache.

use std::sync::Arc;

use crate::protocol::DocItemKind as Kind;
use proc_macro2::{Delimiter, Ident, TokenStream, TokenTree};
use quote::{ToTokens, quote};
use serde::{Deserialize, Serialize};
use syn::parse::{ParseStream, Parser, discouraged::Speculative};
use syn::{Attribute, Expr, ImplItem, Item, Lit, Meta, TraitItem, Type, UseTree, Visibility};

use crate::launch::docs::macros::{MAX_BYTES, MAX_DEPTH, Rules, shallow};

#[derive(Default)]
pub struct Module {
    pub docs: String,
    pub items: Vec<Decl>,
    pub exports: Vec<Export>,
    pub implementations: Vec<Implementation>,
    pub events: Vec<Event>,
}

// Only these declarations interact with lexical macro scope. Keep their exact
// source order, even when several of them occur on the same line.
pub enum Event {
    Module(Box<Submodule>),
    Define {
        name: String,
        rules: Arc<Rules>,
        exported: bool,
    },
    Invoke {
        name: String,
        args: String,
        line: usize,
    },
}

#[derive(Clone)]
pub struct Decl {
    pub kind: Kind,
    pub name: String,
    pub signature: String,
    pub docs: String,
    pub line: usize,
    pub members: Vec<Decl>,
}

pub struct Submodule {
    pub decl: Decl,
    pub public: bool,
    pub path: Option<String>,
    pub inline: Option<Module>,
    pub macro_use: bool,
}

#[derive(Clone)]
pub struct Implementation {
    pub ty: String,
    pub trait_name: Option<String>,
    pub methods: Vec<Decl>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Export {
    pub target: String,
    /// None denotes a glob.
    pub alias: Option<String>,
}

fn public(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn literal(attr: &Attribute, name: &str) -> Option<String> {
    if attr.path().is_ident(name)
        && let Meta::NameValue(value) = &attr.meta
    {
        if name == "doc" {
            return doc_expr(&value.value, 0);
        }
        if let Expr::Lit(expr) = &value.value
            && let Lit::Str(s) = &expr.lit
        {
            return Some(s.value());
        }
    }
    None
}

// Evaluate only pure, local built-ins. Never follow include_str! or read env!.
fn doc_expr(expr: &Expr, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Str(s) => Some(s.value()),
            Lit::Char(c) => Some(c.value().to_string()),
            Lit::Bool(b) => Some(b.value.to_string()),
            Lit::Int(n) => Some(n.base10_digits().to_owned()),
            Lit::Float(n) => Some(n.base10_digits().to_owned()),
            _ => None,
        },
        Expr::Paren(e) => doc_expr(&e.expr, depth + 1),
        Expr::Group(e) => doc_expr(&e.expr, depth + 1),
        Expr::Macro(e) if e.mac.path.is_ident("stringify") => Some(render(&e.mac.tokens)),
        Expr::Macro(e) if e.mac.path.is_ident("concat") => {
            let args = e
                .mac
                .parse_body_with(
                    syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated,
                )
                .ok()?;
            args.iter().map(|arg| doc_expr(arg, depth + 1)).collect()
        }
        _ => None,
    }
}

fn docs(attrs: &[Attribute]) -> String {
    attrs
        .iter()
        .filter_map(|attr| literal(attr, "doc"))
        .map(|s| s.strip_prefix(' ').unwrap_or(&s).to_owned())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

pub fn summary(text: &str) -> Option<String> {
    let first = text
        .trim()
        .lines()
        .take_while(|s| !s.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    (!first.is_empty()).then_some(first)
}

pub fn crate_summary(text: &str) -> Option<String> {
    let header = text
        .lines()
        .map(str::trim_start)
        .take_while(|s| s.is_empty() || s.starts_with("//") || s.starts_with("#!"))
        .collect::<Vec<_>>()
        .join("\n");
    if header.contains("#![doc") {
        return summary(&parse(&header).docs);
    }
    let lines = header
        .lines()
        .filter_map(|l| l.strip_prefix("//!"))
        .collect::<Vec<_>>();
    summary(&lines.join("\n"))
}

// Print only the AST nodes belonging to a header. TokenStream's Display uses
// spaces around all punctuation; restore conventional Rust type spacing.
fn render(tokens: impl ToTokens) -> String {
    let mut s = tokens.into_token_stream().to_string();
    for (from, to) in [
        (" :: ", "::"),
        (" : ", ": "),
        (" ,", ","),
        (" < ", "<"),
        ("< ", "<"),
        (" >", ">"),
        (" (", "("),
        ("( ", "("),
        (" )", ")"),
        ("[ ", "["),
        (" ]", "]"),
        (" ;", ";"),
        ("& ", "&"),
        ("? ", "?"),
        (" !", "!"),
        (",)", ")"),
        ("->(", "-> ("),
        ("->!", "-> !"),
        ("=(", "= ("),
        (":(", ": ("),
        (",(", ", ("),
    ] {
        s = s.replace(from, to);
    }
    s
}

fn decl(kind: Kind, id: &Ident, attrs: &[Attribute], signature: String) -> Decl {
    Decl {
        kind,
        name: id.to_string(),
        signature,
        docs: docs(attrs),
        line: id.span().start().line,
        members: Vec::new(),
    }
}

fn function(kind: Kind, attrs: &[Attribute], sig: &syn::Signature, is_pub: bool) -> Decl {
    let prefix = if is_pub { "pub " } else { "" };
    decl(kind, &sig.ident, attrs, format!("{prefix}{}", render(sig)))
}

fn export(tree: &UseTree, prefix: &str, out: &mut Vec<Export>) {
    let (name, alias) = match tree {
        UseTree::Path(p) => return export(&p.tree, &format!("{prefix}{}::", p.ident), out),
        UseTree::Group(g) => {
            for child in &g.items {
                export(child, prefix, out);
            }
            return;
        }
        UseTree::Glob(_) => ("self".to_owned(), None),
        UseTree::Name(n) => (n.ident.to_string(), Some(n.ident.to_string())),
        UseTree::Rename(r) => (r.ident.to_string(), Some(r.rename.to_string())),
    };
    let target = if name == "self" {
        prefix.trim_end_matches("::").to_owned()
    } else {
        format!("{prefix}{name}")
    };
    let alias = alias.map(|a| {
        if a == "self" {
            target.rsplit("::").next().unwrap_or_default().to_owned()
        } else {
            a
        }
    });
    if alias.as_deref() != Some("_") {
        out.push(Export { target, alias });
    }
}

fn implementation(item: &syn::ItemImpl) -> Option<Implementation> {
    let Type::Path(ty) = item.self_ty.as_ref() else {
        return None;
    };
    if item.modifiers.polarity.is_some() || ty.qself.is_some() {
        return None;
    }
    let ty = ty
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::");
    let trait_name = item
        .trait_
        .as_ref()
        .and_then(|(path, _)| path.segments.last())
        .map(|s| s.ident.to_string());
    let mut methods = Vec::new();
    if trait_name.is_none() {
        for member in &item.items {
            if let ImplItem::Fn(f) = member
                && public(&f.vis)
            {
                methods.push(function(Kind::Method, &f.attrs, &f.sig, true));
            }
        }
    }
    Some(Implementation {
        ty,
        trait_name,
        methods,
    })
}

impl Module {
    fn from_file(file: syn::File, depth: usize) -> Self {
        let mut module = Self {
            docs: docs(&file.attrs),
            ..Self::default()
        };
        module.collect(&file.items, depth);
        module
    }

    fn collect(&mut self, items: &[Item], depth: usize) {
        if depth > 32 {
            return;
        }
        for item in items {
            let entry = match item {
                Item::Mod(m) => {
                    if m.attrs.iter().any(|a| {
                        a.path().is_ident("cfg")
                            && a.parse_args::<Ident>().is_ok_and(|id| id == "test")
                    }) {
                        continue;
                    }
                    let inline = m.content.as_ref().map(|(_, items)| {
                        let mut sub = Self::default();
                        sub.collect(items, depth + 1);
                        sub
                    });
                    self.events.push(Event::Module(Box::new(Submodule {
                        decl: decl(
                            Kind::Module,
                            &m.ident,
                            &m.attrs,
                            format!("pub mod {}", m.ident),
                        ),
                        public: public(&m.vis),
                        path: m.attrs.iter().find_map(|a| literal(a, "path")),
                        inline,
                        macro_use: m.attrs.iter().any(|a| a.path().is_ident("macro_use")),
                    })));
                    continue;
                }
                Item::Struct(s) if public(&s.vis) => {
                    let (id, g, w) = (&s.ident, &s.generics, &s.generics.where_clause);
                    let mut d = decl(
                        Kind::Struct,
                        id,
                        &s.attrs,
                        render(quote!(pub struct #id #g #w)),
                    );
                    for (i, field) in s.fields.iter().enumerate() {
                        let Visibility::Public(vis) = &field.vis else {
                            continue;
                        };
                        let ty = &field.ty;
                        let name = field
                            .ident
                            .as_ref()
                            .map_or_else(|| i.to_string(), Ident::to_string);
                        // The protocol has no separate field/variant kinds. Keep the
                        // enclosing kind and show the member's own declaration.
                        d.members.push(Decl {
                            kind: Kind::Struct,
                            signature: format!("pub {name}: {}", render(ty)),
                            name,
                            docs: docs(&field.attrs),
                            line: vis.span.start().line,
                            members: Vec::new(),
                        });
                    }
                    d
                }
                Item::Enum(e) if public(&e.vis) => {
                    let (id, g, w) = (&e.ident, &e.generics, &e.generics.where_clause);
                    let mut d = decl(Kind::Enum, id, &e.attrs, render(quote!(pub enum #id #g #w)));
                    for v in &e.variants {
                        let (name, fields) = (&v.ident, &v.fields);
                        d.members.push(decl(
                            Kind::Enum,
                            name,
                            &v.attrs,
                            render(quote!(#name #fields)),
                        ));
                    }
                    d
                }
                Item::Trait(t) if public(&t.vis) => {
                    let (id, g, w) = (&t.ident, &t.generics, &t.generics.where_clause);
                    let (u, colon, bounds) = (&t.unsafety, &t.colon_token, &t.supertraits);
                    let mut d = decl(
                        Kind::Trait,
                        id,
                        &t.attrs,
                        render(quote!(pub #u trait #id #g #colon #bounds #w)),
                    );
                    for member in &t.items {
                        if let TraitItem::Fn(f) = member {
                            d.members
                                .push(function(Kind::Method, &f.attrs, &f.sig, false));
                        }
                    }
                    d
                }
                Item::Fn(f) if public(&f.vis) => function(Kind::Function, &f.attrs, &f.sig, true),
                Item::Type(t) if public(&t.vis) => {
                    let (id, g, w, ty) = (&t.ident, &t.generics, &t.generics.where_clause, &t.ty);
                    decl(
                        Kind::TypeAlias,
                        id,
                        &t.attrs,
                        render(quote!(pub type #id #g #w = #ty)),
                    )
                }
                Item::Const(c) if public(&c.vis) => {
                    let (id, ty) = (&c.ident, &c.ty);
                    decl(
                        Kind::Const,
                        id,
                        &c.attrs,
                        render(quote!(pub const #id: #ty)),
                    )
                }
                Item::Static(s) if public(&s.vis) => {
                    let (id, ty, m) = (&s.ident, &s.ty, &s.mutability);
                    decl(
                        Kind::Static,
                        id,
                        &s.attrs,
                        render(quote!(pub static #m #id: #ty)),
                    )
                }
                Item::Impl(i) => {
                    self.implementations.extend(implementation(i));
                    continue;
                }
                Item::Use(u) if public(&u.vis) => {
                    export(&u.tree, "", &mut self.exports);
                    continue;
                }
                Item::Macro(m) => {
                    self.collect_macro(m);
                    continue;
                }
                _ => continue,
            };
            self.items.push(entry);
        }
    }

    fn collect_macro(&mut self, m: &syn::ItemMacro) {
        let path = &m.mac.path;
        if path.is_ident("macro_rules")
            && let Some(id) = &m.ident
        {
            let exported = m.attrs.iter().any(|a| a.path().is_ident("macro_export"));
            if exported {
                self.items.push(decl(
                    Kind::Macro,
                    id,
                    &m.attrs,
                    format!("macro_rules! {id}"),
                ));
            }
            self.events.push(Event::Define {
                name: id.to_string(),
                rules: Arc::new(Rules::parse(m.mac.tokens.clone())),
                exported,
            });
        } else if (path.get_ident().is_some()
            || (path.segments.len() == 2 && path.segments[0].ident == "crate"))
            && shallow(m.mac.tokens.clone())
        {
            let args = m.mac.tokens.to_string();
            if args.len() <= MAX_BYTES {
                self.events.push(Event::Invoke {
                    name: render(path),
                    args,
                    line: path.segments[0].ident.span().start().line,
                });
            }
        }
    }

    fn at_invocation(&mut self, line: usize) {
        for decl in self
            .items
            .iter_mut()
            .chain(self.implementations.iter_mut().flat_map(|i| &mut i.methods))
        {
            decl.line = line;
            for member in &mut decl.members {
                member.line = line;
            }
        }
        for event in &mut self.events {
            match event {
                Event::Module(child) => {
                    child.decl.line = line;
                    if let Some(inline) = &mut child.inline {
                        inline.at_invocation(line);
                    }
                }
                Event::Invoke { line: origin, .. } => *origin = line,
                Event::Define { .. } => {}
            }
        }
    }
}

pub fn expanded(tokens: Option<TokenStream>, line: usize) -> Option<Module> {
    let result = tokens.and_then(|tokens| {
        if !shallow(tokens.clone()) {
            return None;
        }
        let file = syn::parse2::<syn::File>(tokens.clone())
            .or_else(|_| recover.parse2(tokens))
            .ok()?;
        let mut module = Module::from_file(file, 0);
        module.at_invocation(line);
        Some(module)
    });
    // Even unsuccessful matches may have allocated source locations.
    proc_macro2::extra::invalidate_current_thread_spans();
    result
}

pub fn parse(text: &str) -> Module {
    let module = match syn::parse_file(text) {
        Ok(file) => Module::from_file(file, 0),
        Err(_) => fallback(text),
    };
    // This worker can parse gigabytes over its lifetime. All spans have been
    // converted to plain line numbers; release proc-macro2's thread-local map.
    proc_macro2::extra::invalidate_current_thread_spans();
    module
}

// Salvage complete top-level declarations on either side of syntax that syn
// does not understand, then handle even incomplete token streams line by line.
fn recover(input: ParseStream<'_>) -> syn::Result<syn::File> {
    let attrs = input.call(Attribute::parse_inner)?;
    let mut items = Vec::new();
    while !input.is_empty() {
        let fork = input.fork();
        if let Ok(item) = fork.parse::<Item>() {
            input.advance_to(&fork);
            items.push(item);
        } else {
            while !input.is_empty() {
                match input.parse::<TokenTree>()? {
                    TokenTree::Punct(p) if p.as_char() == ';' => break,
                    TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => break,
                    _ => {}
                }
            }
        }
    }
    Ok(syn::File {
        frontmatter: None,
        shebang: None,
        attrs,
        items,
    })
}

fn fallback(text: &str) -> Module {
    if let Ok(file) = recover.parse_str(text) {
        return Module::from_file(file, 0);
    }
    let mut module = Module::default();
    let mut comments = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if let Some(doc) = line.strip_prefix("//!") {
            module.docs.push_str(doc.trim_start());
            module.docs.push('\n');
        } else if let Some(doc) = line.strip_prefix("///") {
            comments.push(doc.trim_start());
        } else if line.starts_with("pub ") || line.starts_with("mod ") {
            let stub = line.split_once('{').map(|(head, _)| format!("{head}{{}}"));
            if let Ok(item) = syn::parse_str::<Item>(stub.as_deref().unwrap_or(line)) {
                let mut part = Module::default();
                part.collect(&[item], 0);
                for d in part
                    .items
                    .iter_mut()
                    .chain(part.events.iter_mut().filter_map(|event| match event {
                        Event::Module(m) => Some(&mut m.decl),
                        _ => None,
                    }))
                {
                    d.docs = comments.join("\n");
                    d.line = i + 1;
                }
                module.items.extend(part.items);
                module.events.extend(part.events);
                module.exports.extend(part.exports);
            }
            comments.clear();
        } else if !line.starts_with("#[") {
            comments.clear();
        }
    }
    module.docs = module.docs.trim_end().to_owned();
    module
}
