//! What is written from the method table.

use proc_macro2::TokenStream;
use quote::{ToTokens, quote};

use crate::ids::{Ids, Kind, const_name, event_samples};
use crate::table::{Method, Route, Scope, Service, Table};

/// `pub mod <service> { <its imports> <body> }`.
fn module(s: &Service, body: TokenStream) -> TokenStream {
    let (name, uses) = (&s.field, &s.uses);
    quote! {
        pub mod #name {
            #![allow(unused_imports, unused_mut, unused_variables, clippy::all)]
            use recur_services::api::*;
            #(#uses)*
            use super::*;
            #body
        }
    }
}

/// The method's arguments as the trait declares them, and how to pass owned ones.
fn signature(m: &Method) -> (Vec<TokenStream>, Vec<TokenStream>) {
    let params = m.args.iter().map(|a| {
        let (n, t) = (&a.name, &a.ty);
        quote!(#n: #t)
    });
    let pass = m.args.iter().map(|a| {
        let n = &a.name;
        if a.by_ref { quote!(&#n) } else { quote!(#n) }
    });
    (params.collect(), pass.collect())
}

fn put(m: &Method, by_ref: bool) -> TokenStream {
    let puts = m.args.iter().map(|a| {
        let (n, key) = (&a.name, a.name.to_string());
        if a.by_ref && by_ref {
            quote!(__args.put(#key, #n)?;)
        } else {
            quote!(__args.put(#key, &#n)?;)
        }
    });
    quote! {
        let mut __args = Args::default();
        #(#puts)*
    }
}

/// `dispatch(services, "workspaces.list_workspaces", args)`: the call as a future, or `None`
/// for a method no service has.
pub fn dispatch(t: &Table) -> TokenStream {
    let mods = t.services.iter().map(|s| {
        let field = &s.field;
        let arms = s.methods.iter().map(|m| {
            let (name, key) = (&m.name, m.name.to_string());
            let take = m.args.iter().map(|a| {
                let (n, ty, key) = (&a.name, &a.owned, a.name.to_string());
                quote!(let #n: #ty = __args.take(#key)?;)
            });
            let (_, pass) = signature(m);
            quote! {
                #key => Box::pin(async move {
                    #(#take)*
                    encode(__s.#name(#(#pass),*).await)
                }),
            }
        });
        module(
            s,
            quote! {
                pub(super) fn call(__s: &Services, __m: &str, mut __args: Args) -> Option<Call> {
                    let __s = __s.#field.clone();
                    Some(match __m {
                        #(#arms)*
                        _ => return None,
                    })
                }
            },
        )
    });
    let arms = t.services.iter().map(|s| {
        let (field, key) = (&s.field, s.field.to_string());
        quote!(#key => #field::call(services, name, args),)
    });
    quote! {
        #(#mods)*
        /// The call `method` names, or `None` when no service has it.
        pub fn dispatch(services: &Services, method: &str, args: Args) -> Option<Call> {
            let (service, name) = method.split_once('.')?;
            match service {
                #(#arms)*
                _ => None,
            }
        }
    }
}

/// Every service trait on `RemoteClient`, by sending the call.
pub fn client(t: &Table) -> TokenStream {
    t.services
        .iter()
        .map(|s| {
            let trait_name = &s.trait_name;
            let methods = s.methods.iter().map(|m| {
                let (name, wire, ret, err) = (&m.name, &m.wire, &m.ret, &m.err);
                let (params, _) = signature(m);
                let put = put(m, true);
                let rule = const_name(wire);
                quote! {
                    async fn #name(&self #(, #params)*) -> std::result::Result<#ret, #err> {
                        #put
                        self.call(#wire, &ids::#rule, __args).await.map_err(Into::into)
                    }
                }
            });
            module(
                s,
                quote! {
                    #[async_trait::async_trait]
                    impl recur_services::api::#trait_name for RemoteClient {
                        #(#methods)*
                    }
                },
            )
        })
        .collect()
}

/// Every service trait on `Router`: the local services, or the machine its ids name.
pub fn router(t: &Table, ids: &Ids) -> TokenStream {
    t.services
        .iter()
        .map(|s| {
            let (trait_name, field) = (&s.trait_name, &s.field);
            let methods = s.methods.iter().map(|m| {
                let (name, ret, err) = (&m.name, &m.ret, &m.err);
                let (params, _) = signature(m);
                let pass: Vec<_> = m.args.iter().map(|a| &a.name).collect();
                let local = quote!(self.local.#field.#name(#(#pass),*).await);
                let by = match &m.route {
                    Some(Route::Local) => None,
                    Some(Route::By(by)) => Some(ids.ids_in(m, by)),
                    _ => Some(ids.id_args(m)),
                };
                let by = by.map(|ids| {
                    let one = |(id, kind)| match kind {
                        Kind::Project => quote!(Named::Project(#id)),
                        Kind::Pr => quote!(Named::Pr(#id)),
                        _ => quote!(Named::Id(#id)),
                    };
                    ids.into_iter().map(one).collect::<Vec<_>>()
                });
                let body = match (&m.route, by) {
                    (Some(Route::Custom), _) => {
                        let custom = quote::format_ident!("{}_{}", field, name);
                        // On the runtime: a view polls this on its own executor, and these
                        // reach tokio (blocking writes, timers, processes).
                        let own = m.args.iter().map(|a| {
                            let (n, ty) = (&a.name, &a.owned);
                            if a.by_ref {
                                quote!(let #n: #ty = #n.to_owned();)
                            } else {
                                quote!(let #n: #ty = #n;)
                            }
                        });
                        let give = m.args.iter().map(|a| {
                            let n = &a.name;
                            if a.by_ref { quote!(&#n) } else { quote!(#n) }
                        });
                        quote! {
                            let Some(__me) = self.me.upgrade() else {
                                return self.#custom(#(#pass),*).await;
                            };
                            #(#own)*
                            match self.handle.spawn(async move { __me.#custom(#(#give),*).await }).await {
                                Ok(r) => r,
                                Err(e) => std::panic::resume_unwind(e.into_panic()),
                            }
                        }
                    }
                    (Some(Route::Here), Some(by)) => quote! {
                        self.here(&[#(#by),*])?;
                        #local
                    },
                    (_, None) => local,
                    (_, Some(by)) => {
                        assert!(
                            !by.is_empty(),
                            "{} has no id to route by: give it a route in crates/remote/methods.txt",
                            m.wire
                        );
                        let texts = ids.text_args(m);
                        let mut call = quote!(__m.#field.#name(#(#pass),*).await);
                        // No event says these lists changed, or it comes after the reply.
                        let wrote = match field.to_string().as_str() {
                            "projects" => Some(quote!(Lists::PROJECT_ROWS)),
                            "inbox" => Some(quote!(Lists::INBOX.and(Lists::ATTENTION))),
                            "briefing" if name.to_string().starts_with("mark_workspace") => {
                                Some(quote!(Lists::BRIEFING))
                            }
                            _ => None,
                        };
                        let reads = ["list_", "get_", "preview_"];
                        if let Some(lists) = wrote
                            && !reads.iter().any(|r| name.to_string().starts_with(r))
                        {
                            call = quote! {{
                                let __out = #call;
                                self.wrote(&[#(#by),*], #lists).await;
                                __out
                            }};
                        }
                        quote! {
                            match self.route(&[#(#by),*])? {
                                Some(__m) => #call,
                                None => {
                                    #(let #texts = &*bare(#texts);)*
                                    #local
                                }
                            }
                        }
                    }
                };
                quote! {
                    async fn #name(&self #(, #params)*) -> std::result::Result<#ret, #err> {
                        #body
                    }
                }
            });
            module(
                s,
                quote! {
                    #[async_trait::async_trait]
                    impl recur_services::api::#trait_name for Router {
                        #(#methods)*
                    }
                },
            )
        })
        .collect()
}

pub fn methods(t: &Table) -> TokenStream {
    let rows = t.services.iter().flat_map(|s| &s.methods).map(|m| {
        let (wire, ret) = (&m.wire, text(&m.ret));
        let scope = match m.scope {
            Scope::None => quote!(Scope::None),
            Scope::Desktop => quote!(Scope::Desktop),
            Scope::Phone => quote!(Scope::Phone),
        };
        let args = m.args.iter().map(|a| {
            let (n, ty) = (a.name.to_string(), text(&a.owned));
            quote!((#n, #ty))
        });
        quote!(Method { name: #wire, args: &[#(#args),*], ret: #ret, scope: #scope })
    });
    quote! {
        /// Every service method, in trait order.
        pub static METHODS: &[Method] = &[#(#rows),*];
    }
}

fn text(t: &impl ToTokens) -> String {
    t.to_token_stream().to_string().replace(' ', "")
}

/// Tests: a backend that records every call and answers samples, and a driver that calls every
/// method of a `Services` with samples.
pub fn probe(t: &Table) -> TokenStream {
    let mods = t.services.iter().map(|s| {
        let (trait_name, field) = (&s.trait_name, &s.field);
        let impls = s.methods.iter().map(|m| {
            let (name, wire, ret, err) = (&m.name, &m.wire, &m.ret, &m.err);
            let (params, _) = signature(m);
            let put = put(m, true);
            quote! {
                async fn #name(&self #(, #params)*) -> std::result::Result<#ret, #err> {
                    #put
                    self.record(#wire, __args);
                    Ok(self.answer::<#ret>(#wire))
                }
            }
        });
        let calls = s.methods.iter().map(|m| {
            let (name, wire, ret) = (&m.name, &m.wire, &m.ret);
            let samples = m.args.iter().map(|a| {
                let (n, ty, name) = (&a.name, &a.owned, a.name.to_string());
                quote!(let #n = sample_arg::<#ty>(__machine, #wire, #name);)
            });
            let (_, pass) = signature(m);
            let put = put(m, false);
            quote! {
                out.push(Driven {
                    method: #wire,
                    want: json(&sample_return::<#ret>(__machine, #wire)),
                    run: {
                        let __s = services.#field.clone();
                        Box::pin(async move {
                            #(#samples)*
                            #put
                            let got = __s.#name(#(#pass),*).await.map_err(CallError::from)?;
                            Ok((__args, json(&got)))
                        })
                    },
                });
            }
        });
        module(
            s,
            quote! {
                #[async_trait::async_trait]
                impl recur_services::api::#trait_name for Probe {
                    #(#impls)*
                }
                pub(super) fn drive(services: &Services, __machine: &'static str, out: &mut Vec<Driven>) {
                    #(#calls)*
                }
            },
        )
    });
    let drives = t.services.iter().map(|s| {
        let f = &s.field;
        quote!(#f::drive(services, machine, &mut out);)
    });
    let events = event_samples();
    quote! {
        #(#mods)*
        #events
        /// Every call, its ids `machine`'s unless that is empty.
        pub fn drive_all(services: &Services, machine: &'static str) -> Vec<Driven> {
            let mut out = Vec::new();
            #(#drives)*
            out
        }
    }
}
