//! The service traits as data: every service, its methods, and each method's argument names and
//! types, return type, error type and device scope.

use std::collections::BTreeMap;
use std::path::Path;

use quote::ToTokens;
use syn::visit_mut::VisitMut;
use syn::{
    FnArg, GenericArgument, Ident, Item, ItemUse, Pat, PathArguments, ReturnType, TraitItem, Type,
};

pub struct Table {
    pub services: Vec<Service>,
}

pub struct Service {
    /// The `Services` field, which is also the wire prefix: `workspaces`.
    pub field: Ident,
    /// `WorkspacesService`.
    pub trait_name: Ident,
    /// The trait file's imports, rewritten to resolve outside `recur-services`. The method types
    /// below are valid in a module that has these.
    pub uses: Vec<ItemUse>,
    pub methods: Vec<Method>,
}

pub struct Method {
    pub name: Ident,
    /// `workspaces.create_workspace`.
    pub wire: String,
    pub args: Vec<Arg>,
    /// The `T` of `Result<T, E>`.
    pub ret: Type,
    pub err: Type,
    pub scope: Scope,
    /// `None`: the ids among its arguments say.
    pub route: Option<Route>,
}

#[derive(Clone)]
pub enum Route {
    Local,
    Custom,
    Here,
    /// `rc.workspace_id`: ids inside struct arguments.
    By(Vec<String>),
}

pub struct Arg {
    pub name: Ident,
    /// As the trait declares it: `&str`, `&[String]`, `Option<bool>`.
    pub ty: Type,
    /// What it decodes into: `String`, `Vec<String>`, `Option<bool>`.
    pub owned: Type,
    pub by_ref: bool,
}

#[derive(Clone, Copy)]
pub enum Scope {
    None,
    Desktop,
    Phone,
}

impl Table {
    pub fn load(api: &Path, methods: &Path) -> Self {
        let mut scopes = read_scopes(methods);
        let fields = service_fields(&parse(&api.join("mod.rs")));
        let mut files: Vec<_> = std::fs::read_dir(api)
            .expect("the service traits")
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|x| x == "rs") && !p.ends_with("mod.rs"))
            .collect();
        files.sort();
        let mut services = Vec::new();
        for path in files {
            services.extend(service(&parse(&path), &fields, &mut scopes));
        }
        assert_eq!(
            services.len(),
            fields.len(),
            "every `Services` field needs its trait parsed"
        );
        assert!(
            scopes.is_empty(),
            "methods.txt names methods no service has: {:?}",
            scopes.keys().collect::<Vec<_>>()
        );
        Self { services }
    }
}

fn parse(path: &Path) -> syn::File {
    let text = std::fs::read_to_string(path).expect("service source");
    syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn read_scopes(path: &Path) -> BTreeMap<String, (Scope, Option<Route>)> {
    let text = std::fs::read_to_string(path).expect("methods.txt");
    text.lines()
        .map(|l| l.split('#').next().unwrap_or_default().trim())
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut words = l.split_whitespace();
            let (Some(name), Some(scope)) = (words.next(), words.next()) else {
                panic!("methods.txt: {l:?}")
            };
            let scope = match scope {
                "none" => Scope::None,
                "desktop" => Scope::Desktop,
                "phone" => Scope::Phone,
                other => panic!("methods.txt: {name}: unknown scope {other:?}"),
            };
            let route = words.next().map(|r| match r {
                "local" => Route::Local,
                "custom" => Route::Custom,
                "here" => Route::Here,
                _ => match r.strip_prefix("by:") {
                    Some(by) => Route::By(by.split(',').map(str::to_owned).collect()),
                    None => panic!("methods.txt: {name}: unknown route {r:?}"),
                },
            });
            (name.to_owned(), (scope, route))
        })
        .collect()
}

/// `Services`' fields by the trait each holds.
fn service_fields(file: &syn::File) -> BTreeMap<String, Ident> {
    let services = file
        .items
        .iter()
        .find_map(|i| match i {
            Item::Struct(s) if s.ident == "Services" => Some(s),
            _ => None,
        })
        .expect("struct Services");
    let mut out = BTreeMap::new();
    for f in &services.fields {
        let Type::Path(arc) = &f.ty else { continue };
        let Some(Type::TraitObject(t)) = type_args(arc).into_iter().next() else {
            continue;
        };
        // Not a service of the host.
        if f.ident
            .as_ref()
            .is_some_and(|i| i == "machines" || i == "this_machine")
        {
            continue;
        }
        out.insert(
            t.bounds.to_token_stream().to_string(),
            f.ident.clone().expect("named"),
        );
    }
    out
}

fn service(
    file: &syn::File,
    fields: &BTreeMap<String, Ident>,
    scopes: &mut BTreeMap<String, (Scope, Option<Route>)>,
) -> Option<Service> {
    let item = file.items.iter().find_map(|i| match i {
        Item::Trait(t) if fields.contains_key(&t.ident.to_string()) => Some(t),
        _ => None,
    })?;
    let field = fields[&item.ident.to_string()].clone();
    let uses = file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Use(u) => Some(rewrite_use(u)),
            _ => None,
        })
        .collect();
    let methods = item
        .items
        .iter()
        .filter_map(|i| match i {
            TraitItem::Fn(f) => Some(method(&field, &f.sig, scopes)),
            _ => None,
        })
        .collect();
    Some(Service {
        field,
        trait_name: item.ident.clone(),
        uses,
        methods,
    })
}

fn method(
    field: &Ident,
    sig: &syn::Signature,
    scopes: &mut BTreeMap<String, (Scope, Option<Route>)>,
) -> Method {
    let wire = format!("{field}.{}", sig.ident);
    let (scope, route) = scopes.remove(&wire).unwrap_or_else(|| {
        panic!("{wire} has no device scope: add it to crates/remote/methods.txt")
    });
    let ReturnType::Type(_, ret) = &sig.output else {
        panic!("{wire} returns nothing")
    };
    let Type::Path(ret) = &**ret else {
        panic!("{wire} does not return a Result")
    };
    let mut results = type_args(ret).into_iter().map(outside);
    let args = sig
        .inputs
        .iter()
        .filter_map(|a| match a {
            FnArg::Receiver(_) => None,
            FnArg::Typed(t) => Some(t),
        })
        .map(|t| {
            let Pat::Ident(name) = &*t.pat else {
                panic!("{wire}: unnamed argument")
            };
            let ty = outside((*t.ty).clone());
            let (owned, by_ref) = owned(&ty);
            Arg {
                name: name.ident.clone(),
                ty,
                owned,
                by_ref,
            }
        })
        .collect();
    Method {
        name: sig.ident.clone(),
        wire,
        args,
        ret: results.next().expect("Result<T>"),
        err: results
            .next()
            .unwrap_or_else(|| syn::parse_quote!(recur_services::Error)),
        scope,
        route,
    }
}

fn owned(ty: &Type) -> (Type, bool) {
    let Type::Reference(r) = ty else {
        return (ty.clone(), false);
    };
    let inner = &*r.elem;
    let owned = match inner {
        Type::Slice(s) => {
            let elem = &s.elem;
            syn::parse_quote!(Vec<#elem>)
        }
        Type::Path(p) if p.path.is_ident("str") => syn::parse_quote!(String),
        other => other.clone(),
    };
    (owned, true)
}

pub fn type_args(ty: &syn::TypePath) -> Vec<Type> {
    let last = ty.path.segments.last().expect("a path");
    let PathArguments::AngleBracketed(args) = &last.arguments else {
        return Vec::new();
    };
    args.args
        .iter()
        .filter_map(|a| match a {
            GenericArgument::Type(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

struct Outside;

impl VisitMut for Outside {
    fn visit_path_mut(&mut self, p: &mut syn::Path) {
        if p.segments.len() > 1 {
            match p.segments[0].ident.to_string().as_str() {
                "crate" => p.segments[0] = syn::parse_quote!(recur_services),
                "super" => {
                    let rest = p.segments.iter().skip(1);
                    *p = syn::parse_quote!(recur_services::api::#(#rest)::*);
                }
                _ => {}
            }
        }
        syn::visit_mut::visit_path_mut(self, p);
    }
}

/// `ty` with `crate::` and `super::` paths naming `recur_services` instead.
fn outside(mut ty: Type) -> Type {
    Outside.visit_type_mut(&mut ty);
    ty
}

fn rewrite_use(u: &ItemUse) -> ItemUse {
    let mut u = u.clone();
    u.vis = syn::Visibility::Inherited;
    u.attrs.clear();
    if let syn::UseTree::Path(p) = &u.tree {
        let rest = &p.tree;
        if p.ident == "crate" {
            u.tree = syn::parse_quote!(recur_services::#rest);
        } else if p.ident == "super" {
            u.tree = syn::parse_quote!(recur_services::api::#rest);
        }
    }
    u
}
