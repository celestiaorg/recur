//! Where machine-scoped ids sit in the JSON of every argument, result and event, derived from
//! the type definitions. `ids.txt` says which fields are ids; a field that looks like one and is
//! not listed, or a type that is neither defined in [`SOURCES`] nor listed as opaque, fails the
//! build.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Expr, Fields, Item, Lit, Pat, Type};

use crate::table::{Method, Table, type_args};

/// Relative to the crate: the sources that define the types on the wire.
pub const SOURCES: &[&str] = &[
    "../domain/src",
    "../services/src/api",
    "../services/src/events.rs",
    "../lsp/src",
    "../term/src/manager.rs",
];
const EVENTS: &str = "../services/src/events.rs";
/// Types a foreign type has on the wire.
const WIRE_AS: &[(&str, &str)] = &[("TermInfo", "Info"), ("recur_term::Event", "TermWire")];
/// Ids by their names; these need no entry.
const IDS: &[(&str, Kind)] = &[
    ("workspace_id", Kind::Workspace),
    ("project_id", Kind::Project),
    ("pr_id", Kind::Pr),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Plain,
    Id,
    Workspace,
    Project,
    Pr,
    Workspaces,
    Projects,
    Target,
    Url,
    Text,
    Agent,
    App,
    Card,
}

struct Struct {
    fields: Vec<Field>,
}

struct Field {
    name: String,
    key: String,
    ty: Type,
    flatten: bool,
}

enum Def {
    Struct(Struct),
    /// No ids inside: a fieldless enum, or listed as opaque.
    Leaf,
    Alias(Box<Type>),
    Ambiguous,
    /// An enum with data, or a struct serde treats specially.
    Unsupported,
}

pub struct Ids {
    defs: BTreeMap<String, Def>,
    kinds: BTreeMap<String, Kind>,
    used: BTreeSet<String>,
    renamed: BTreeMap<String, Type>,
    returns: BTreeMap<String, Type>,
    /// Generated statics by type, `None` for a type with no ids.
    done: BTreeMap<String, Option<TokenStream>>,
    statics: Vec<TokenStream>,
    missing: Vec<String>,
}

impl Ids {
    pub fn load() -> Self {
        let mut defs = BTreeMap::new();
        for src in SOURCES {
            read_types(Path::new(src), &mut defs);
        }
        let mut ids = Self {
            defs,
            kinds: BTreeMap::new(),
            used: BTreeSet::new(),
            renamed: BTreeMap::new(),
            returns: BTreeMap::new(),
            done: BTreeMap::new(),
            statics: Vec::new(),
            missing: Vec::new(),
        };
        ids.read_table();
        ids
    }

    fn read_table(&mut self) {
        let text = std::fs::read_to_string("ids.txt").expect("ids.txt");
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                [] => {}
                ["opaque", names @ ..] => {
                    for n in names {
                        self.defs.insert((*n).to_owned(), Def::Leaf);
                    }
                }
                ["alias", name, of] => {
                    self.renamed.insert((*name).to_owned(), parse_type(of));
                }
                ["return", method, ty] => {
                    self.returns.insert((*method).to_owned(), parse_type(ty));
                }
                [field, kind] => {
                    let kind = match *kind {
                        "plain" => Kind::Plain,
                        "id" => Kind::Id,
                        "workspace" => Kind::Workspace,
                        "project" => Kind::Project,
                        "pr" => Kind::Pr,
                        "workspaces" => Kind::Workspaces,
                        "projects" => Kind::Projects,
                        "target" => Kind::Target,
                        "url" => Kind::Url,
                        "text" => Kind::Text,
                        "agent" => Kind::Agent,
                        "app" => Kind::App,
                        "card" => Kind::Card,
                        other => panic!("ids.txt: {field}: unknown kind {other:?}"),
                    };
                    let old = self.kinds.insert((*field).to_owned(), kind);
                    assert!(old.is_none(), "ids.txt lists {field} twice");
                }
                _ => panic!("ids.txt: {line:?}"),
            }
        }
    }

    fn kind(&mut self, owner: &str, name: &str, ty: &Type) -> Option<Kind> {
        let full = format!("{owner}.{name}");
        let of = self.renamed.get(owner).map(path_name);
        for row in [Some(full.clone()), of.map(|o| format!("{o}.{name}"))] {
            if let Some((row, k)) = row.and_then(|r| self.kinds.get_key_value(&r)) {
                self.used.insert(row.clone());
                return Some(*k);
            }
        }
        if let Some(k) = by_name(name) {
            return Some(k);
        }
        let looks = matches!(name, "id" | "ids" | "target")
            || name.ends_with("_id")
            || name.ends_with("_ids")
            || name.ends_with("_url")
            || (name == "url" && holds_string(ty));
        if looks && holds_string(ty) {
            self.missing.push(full);
        }
        None
    }

    /// The rule for a value of `ty`, or `None` when it holds no ids.
    fn rule(&mut self, ty: &Type, ctx: &str) -> Option<TokenStream> {
        match ty {
            Type::Reference(r) => return self.rule(&r.elem, ctx),
            Type::Slice(s) => return self.list(&s.elem, ctx),
            Type::Array(a) => return self.list(&a.elem, ctx),
            Type::Tuple(t) => {
                let held = t.elems.iter().any(|e| self.rule(e, ctx).is_some());
                assert!(!held, "{ctx}: ids inside a tuple");
                return None;
            }
            _ => {}
        }
        let Type::Path(p) = ty else {
            panic!("{ctx}: unsupported type")
        };
        let last = p.path.segments.last().expect("a path").ident.to_string();
        match last.as_str() {
            "String" | "str" | "bool" | "char" | "f32" | "f64" | "i32" | "i64" | "u8" | "u16"
            | "u32" | "u64" | "usize" => return None,
            "Option" | "Box" | "Arc" => return self.rule(&type_args(p)[0], ctx),
            "Vec" => return self.list(&type_args(p)[0], ctx),
            "BTreeMap" | "HashMap" => {
                let inner = self.rule(&type_args(p)[1], ctx)?;
                return Some(quote!(Rule::Map(&#inner)));
            }
            _ => {}
        }
        let full = path_text(p);
        let name = WIRE_AS
            .iter()
            .find(|(from, _)| *from == full || *from == last)
            .map_or(last, |(_, to)| (*to).to_owned());
        self.named(&name, ctx)
    }

    fn list(&mut self, elem: &Type, ctx: &str) -> Option<TokenStream> {
        let inner = self.rule(elem, ctx)?;
        Some(quote!(Rule::List(&#inner)))
    }

    fn named(&mut self, name: &str, ctx: &str) -> Option<TokenStream> {
        if let Some(done) = self.done.get(name) {
            return done.clone();
        }
        let source = match self.renamed.get(name) {
            Some(of) => path_name(of),
            None => name.to_owned(),
        };
        let fields = match self.defs.get(&source) {
            Some(Def::Leaf) => {
                self.done.insert(name.to_owned(), None);
                return None;
            }
            Some(Def::Alias(of)) => {
                let of = of.clone();
                return self.rule(&of, ctx);
            }
            Some(Def::Struct(s)) => s
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.key.clone(), f.ty.clone(), f.flatten))
                .collect::<Vec<_>>(),
            Some(Def::Ambiguous) => panic!("{ctx}: several types are named {source}"),
            Some(Def::Unsupported) => {
                panic!("{ctx}: {source} needs an `opaque` line in ids.txt, or support here")
            }
            None => panic!("{ctx}: {source} is not defined in SOURCES: add it or an `opaque` line"),
        };
        let ident = format_ident!("T_{}", name.to_uppercase());
        // A recursive type refers to its own static.
        self.done.insert(name.to_owned(), Some(quote!(#ident)));
        let rows = self.fields(name, fields);
        if rows.is_empty() {
            self.done.insert(name.to_owned(), None);
            return None;
        }
        self.statics.push(quote! {
            pub(crate) static #ident: Rule = Rule::Struct(&[#(#rows),*]);
        });
        Some(quote!(#ident))
    }

    fn fields(
        &mut self,
        owner: &str,
        fields: Vec<(String, String, Type, bool)>,
    ) -> Vec<TokenStream> {
        let mut rows = Vec::new();
        for (name, key, ty, flatten) in fields {
            let ctx = format!("{owner}.{name}");
            if flatten {
                let inner = path_name(&ty);
                let Some(Def::Struct(s)) = self.defs.get(&inner) else {
                    panic!("{ctx}: flattened {inner} is not a struct")
                };
                let nested = s
                    .fields
                    .iter()
                    .map(|f| (f.name.clone(), f.key.clone(), f.ty.clone(), f.flatten))
                    .collect();
                rows.extend(self.fields(&inner, nested));
                continue;
            }
            let rule = match self.kind(owner, &name, &ty) {
                Some(k) => self.kinded(k, &ty, &ctx),
                None => self.rule(&ty, &ctx),
            };
            if let Some(rule) = rule {
                rows.push(quote!((#key, &#rule)));
            }
        }
        rows
    }

    fn kinded(&mut self, kind: Kind, ty: &Type, ctx: &str) -> Option<TokenStream> {
        Some(match kind {
            Kind::Plain => return None,
            Kind::Id => quote!(Rule::Id),
            Kind::Workspace => quote!(Rule::Workspace),
            Kind::Project => quote!(Rule::Project),
            Kind::Pr => quote!(Rule::Pr),
            Kind::Target => quote!(Rule::Target),
            Kind::Url => quote!(Rule::Url),
            Kind::Text => quote!(Rule::Text),
            Kind::Agent => quote!(Rule::Agent),
            Kind::App => quote!(Rule::App),
            Kind::Card => quote!(Rule::Card),
            Kind::Workspaces | Kind::Projects => {
                let Some(value) = map_value(ty) else {
                    panic!("{ctx}: keys on a type that is not a map")
                };
                let inner = self.rule(&value, ctx).unwrap_or(quote!(Rule::Plain));
                match kind {
                    Kind::Workspaces => quote!(Rule::Keys(&Rule::Workspace, &#inner)),
                    _ => quote!(Rule::Keys(&Rule::Project, &#inner)),
                }
            }
        })
    }

    fn method(&mut self, m: &Method) -> TokenStream {
        let args: Vec<TokenStream> = m
            .args
            .iter()
            .filter_map(|a| {
                let name = a.name.to_string();
                let ctx = format!("{}({name})", m.wire);
                let rule = match self.kind(&m.wire, &name, &a.owned) {
                    Some(k) => self.kinded(k, &a.owned, &ctx),
                    None => self.rule(&a.owned, &ctx),
                }?;
                Some(quote!((#name, &#rule)))
            })
            .collect();
        let ret = match self.returns.remove(&m.wire) {
            Some(ty) => self.rule(&ty, &m.wire),
            None if self.kinds.contains_key(&format!("{}.return", m.wire)) => {
                let kind = self.kind(&m.wire, "return", &m.ret).expect("listed");
                self.kinded(kind, &m.ret, &m.wire)
            }
            None => self.rule(&m.ret, &m.wire),
        }
        .unwrap_or(quote!(Rule::Plain));
        quote!(CallRule { args: &[#(#args),*], ret: &#ret })
    }

    /// The `&str` arguments of `m` that are ids, and their kinds.
    pub fn id_args(&self, m: &Method) -> Vec<(TokenStream, Kind)> {
        let strs = m.args.iter().filter(|a| path_name(&a.owned) == "String");
        strs.filter_map(|a| {
            let name = &a.name;
            let kind = self.listed(&m.wire, &name.to_string())?;
            is_id(kind).then(|| (quote!(#name), kind))
        })
        .collect()
    }

    /// The ids a route names inside struct arguments (`rc.workspace_id`), and their kinds.
    pub fn ids_in(&self, m: &Method, exprs: &[String]) -> Vec<(TokenStream, Kind)> {
        let one = |e: &String| {
            let expr: Expr = syn::parse_str(e).expect("an argument");
            let (arg, field) = e.split_once('.').expect("a field of an argument");
            let arg = m.args.iter().find(|a| a.name == arg).expect("an argument");
            let kind = self.listed(&path_name(&arg.owned), field);
            let kind = kind.filter(|k| is_id(*k));
            (quote!(&#expr), kind.expect("an id"))
        };
        exprs.iter().map(one).collect()
    }

    pub fn text_args(&self, m: &Method) -> Vec<syn::Ident> {
        let strs = m.args.iter().filter(|a| path_name(&a.owned) == "String");
        strs.filter(|a| self.listed(&m.wire, &a.name.to_string()) == Some(Kind::Text))
            .map(|a| a.name.clone())
            .collect()
    }

    fn listed(&self, owner: &str, name: &str) -> Option<Kind> {
        let listed = self.kinds.get(&format!("{owner}.{name}")).copied();
        listed.or_else(|| by_name(name))
    }

    /// A `CallRule` per method, and `event_rule` by wire name.
    pub fn generate(mut self, t: &Table) -> TokenStream {
        let calls: Vec<TokenStream> = t
            .services
            .iter()
            .flat_map(|s| &s.methods)
            .map(|m| self.method(m))
            .collect();
        let consts = t
            .services
            .iter()
            .flat_map(|s| &s.methods)
            .zip(&calls)
            .map(|(m, rule)| {
                let ident = const_name(&m.wire);
                quote!(pub(crate) static #ident: CallRule = #rule;)
            });
        let mut arms = Vec::new();
        for (names, ty) in events() {
            let rule = ty.and_then(|ty| self.rule(&ty, &names[0]));
            let rule = rule.unwrap_or(quote!(Rule::Plain));
            arms.push(quote!(#(#names)|* => &#rule,));
        }
        assert!(
            self.missing.is_empty(),
            "these look like ids: list each in crates/remote/ids.txt as id or plain:\n{}",
            self.missing.join("\n")
        );
        let unused: Vec<&String> = self
            .kinds
            .keys()
            .filter(|k| !self.used.contains(*k))
            .collect();
        assert!(unused.is_empty(), "ids.txt names nothing: {unused:?}");
        let statics = &self.statics;
        quote! {
            #(#statics)*
            #(#consts)*
            /// Where the ids of an event's payload are; `None` for an event nobody sends.
            pub(crate) fn event_rule(name: &str) -> Option<&'static Rule> {
                Some(match name {
                    #(#arms)*
                    _ => return None,
                })
            }
        }
    }
}

/// Tests: `(wire name, payload)` of every event, sampled.
pub fn event_samples() -> TokenStream {
    let rows = events().into_iter().filter_map(|(names, ty)| {
        let ty = ty?;
        let ty = match &ty {
            Type::Path(p) if path_name(&ty) == "Arc" => type_args(p)[0].clone(),
            _ => ty.clone(),
        };
        // `updater:` and `term.` have no payload type of their own.
        (path_text(match &ty {
            Type::Path(p) => p,
            _ => return None,
        }) != "recur_term::Event")
            .then(|| quote!(#((#names, json(&sample_named::<#ty>(permanent)))),*))
    });
    quote! {
        pub mod events {
            use recur_domain::*;
            use recur_services::api::Snapshot;
            use recur_services::events::*;
            use super::*;
            pub fn samples(permanent: bool) -> Vec<(&'static str, serde_json::Value)> {
                vec![#(#rows),*]
            }
        }
    }
}

fn by_name(name: &str) -> Option<Kind> {
    IDS.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
}

fn is_id(kind: Kind) -> bool {
    matches!(kind, Kind::Id | Kind::Workspace | Kind::Project | Kind::Pr)
}

pub fn const_name(wire: &str) -> syn::Ident {
    format_ident!("R_{}", wire.replace('.', "_").to_uppercase())
}

/// Every event's wire names and payload type, from `AppEvent` and `AppEvent::name`.
pub fn events() -> Vec<(Vec<String>, Option<Type>)> {
    let file = parse(Path::new(EVENTS));
    let mut payloads = BTreeMap::new();
    let mut names = BTreeMap::new();
    for item in &file.items {
        match item {
            Item::Enum(e) if e.ident == "AppEvent" => {
                for v in &e.variants {
                    let ty = match &v.fields {
                        Fields::Unit => None,
                        Fields::Unnamed(f) if f.unnamed.len() == 1 => Some(f.unnamed[0].ty.clone()),
                        _ => panic!("AppEvent::{} has an unsupported payload", v.ident),
                    };
                    payloads.insert(v.ident.to_string(), ty);
                }
            }
            Item::Impl(i) => {
                for f in &i.items {
                    if let syn::ImplItem::Fn(f) = f
                        && f.sig.ident == "name"
                        && i.trait_.is_none()
                    {
                        read_names(&f.block, &mut names);
                    }
                }
            }
            _ => {}
        }
    }
    payloads
        .into_iter()
        .map(|(variant, ty)| match names.remove(&variant) {
            Some(name) => (vec![name], ty),
            None if variant == "Term" => {
                let names = ["data", "detached", "exit", "busy", "idle", "open"]
                    .map(|n| format!("term.{n}"))
                    .to_vec();
                (names, ty)
            }
            // Never leaves the host's own window.
            None if variant == "Updater" => (vec!["updater:".to_owned()], None),
            None => panic!("AppEvent::{variant} has no name"),
        })
        .collect()
}

fn read_names(block: &syn::Block, out: &mut BTreeMap<String, String>) {
    for stmt in &block.stmts {
        let syn::Stmt::Expr(Expr::Match(m), _) = stmt else {
            continue;
        };
        for arm in &m.arms {
            let path = match &arm.pat {
                Pat::TupleStruct(p) => &p.path,
                Pat::Path(p) => &p.path,
                _ => continue,
            };
            let variant = path.segments.last().expect("a path").ident.to_string();
            if let Expr::Lit(l) = &*arm.body
                && let Lit::Str(s) = &l.lit
            {
                out.insert(variant, s.value());
            }
        }
    }
}

fn parse(path: &Path) -> syn::File {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn parse_type(s: &str) -> Type {
    syn::parse_str(s).unwrap_or_else(|e| panic!("ids.txt: {s}: {e}"))
}

fn read_types(path: &Path, defs: &mut BTreeMap<String, Def>) {
    if path.is_dir() {
        let mut inside: Vec<_> = std::fs::read_dir(path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .map(|e| e.expect("entry").path())
            .filter(|p| p.is_dir() || p.extension().is_some_and(|x| x == "rs"))
            .collect();
        inside.sort();
        for p in inside {
            read_types(&p, defs);
        }
        return;
    }
    for item in parse(path).items {
        let (name, def) = match &item {
            Item::Struct(s) => (s.ident.to_string(), struct_def(s)),
            Item::Enum(e) => (
                e.ident.to_string(),
                if e.variants.iter().all(|v| v.fields.is_empty()) {
                    Def::Leaf
                } else {
                    Def::Unsupported
                },
            ),
            Item::Type(t) => (t.ident.to_string(), Def::Alias(t.ty.clone())),
            // `string_enum!` declares a string.
            Item::Macro(m) if m.mac.path.is_ident("string_enum") => {
                let name = m
                    .mac
                    .tokens
                    .clone()
                    .into_iter()
                    .find_map(|t| match t {
                        proc_macro2::TokenTree::Ident(i) => Some(i.to_string()),
                        _ => None,
                    })
                    .expect("string_enum! name");
                (name, Def::Leaf)
            }
            _ => continue,
        };
        defs.entry(name)
            .and_modify(|d| *d = Def::Ambiguous)
            .or_insert(def);
    }
}

fn struct_def(s: &syn::ItemStruct) -> Def {
    let outer = serde_attrs(&s.attrs);
    if outer.contains_key("transparent") || outer.contains_key("into") {
        return Def::Unsupported;
    }
    let camel = match outer.get("rename_all").map(String::as_str) {
        Some("camelCase") => true,
        None => false,
        Some(_) => return Def::Unsupported,
    };
    let Fields::Named(named) = &s.fields else {
        return Def::Unsupported;
    };
    let fields = named
        .named
        .iter()
        .filter_map(|f| {
            let attrs = serde_attrs(&f.attrs);
            if attrs.contains_key("skip") {
                return None;
            }
            let name = f.ident.as_ref().expect("named").to_string();
            let name = name.strip_prefix("r#").unwrap_or(&name).to_owned();
            let key = match attrs.get("rename") {
                Some(k) => k.clone(),
                None if camel => camel_case(&name),
                None => name.clone(),
            };
            Some(Field {
                key,
                name,
                ty: f.ty.clone(),
                flatten: attrs.contains_key("flatten"),
            })
        })
        .collect();
    Def::Struct(Struct { fields })
}

fn serde_attrs(attrs: &[syn::Attribute]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for a in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        let _ = a.parse_nested_meta(|meta| {
            let name = meta.path.get_ident().map(ToString::to_string);
            let value = match meta.value() {
                Ok(v) => v
                    .parse::<syn::LitStr>()
                    .map(|s| s.value())
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            out.insert(name.unwrap_or_default(), value);
            Ok(())
        });
    }
    out
}

fn camel_case(s: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in s.chars() {
        match c {
            '_' => up = true,
            c if up => {
                out.extend(c.to_uppercase());
                up = false;
            }
            c => out.push(c),
        }
    }
    out
}

fn path_name(ty: &Type) -> String {
    let Type::Path(p) = ty else {
        return String::new();
    };
    p.path.segments.last().expect("a path").ident.to_string()
}

fn path_text(p: &syn::TypePath) -> String {
    let names: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    names.join("::")
}

fn map_value(ty: &Type) -> Option<Type> {
    let Type::Path(p) = ty else { return None };
    match path_name(ty).as_str() {
        "Option" => map_value(&type_args(p)[0]),
        "BTreeMap" | "HashMap" => Some(type_args(p)[1].clone()),
        _ => None,
    }
}

fn holds_string(ty: &Type) -> bool {
    match ty {
        Type::Reference(r) => holds_string(&r.elem),
        Type::Slice(s) => holds_string(&s.elem),
        Type::Path(p) => match path_name(ty).as_str() {
            "String" | "str" => true,
            "Option" | "Vec" | "Box" | "Arc" => holds_string(&type_args(p)[0]),
            _ => false,
        },
        _ => false,
    }
}
