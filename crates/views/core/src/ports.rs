//! Ports of workspaces on other machines: `localhost` there is not `localhost` here. A port is
//! forwarded only when a person asked: by opening a link or the app, from the list, or for a
//! project's workspaces (`forwarded`).

use gpui_kit::{AppContext as _, Context, Task};
use recur_services::api::WorkspacePort;
use recur_services::machines::Forward;
use recur_ui::widgets::ToastKind;
use url::{Host, Url};

use crate::{AppState, ViewName, toast};

/// An http(s) address of the computer it is opened on, and its port.
pub fn local_url(href: &str) -> Option<(Url, u16)> {
    let url = Url::parse(href.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let local = match url.host()? {
        Host::Domain(d) => {
            let d = d.strip_suffix('.').unwrap_or(d);
            d == "localhost" || d.ends_with(".localhost")
        }
        Host::Ipv4(ip) => ip.is_loopback() || ip.is_unspecified(),
        Host::Ipv6(ip) => {
            let ip = ip.to_canonical();
            ip.is_loopback() || ip.is_unspecified()
        }
    };
    let port = url.port_or_known_default()?;
    local.then_some((url, port))
}

/// `url` at the port it has here. Nothing of a machine's address but its path is used.
fn here(url: &Url, local: u16) -> String {
    let mut out = url.clone();
    let host = match url.host() {
        Some(Host::Domain(d)) => d.strip_suffix('.').unwrap_or(d),
        _ => "localhost",
    };
    let _ = out.set_host(Some(host));
    let _ = out.set_port(Some(local));
    let _ = out.set_username("");
    let _ = out.set_password(None);
    out.into()
}

impl AppState {
    /// Opens a link of a workspace's chat or terminal in the browser. One to `localhost` that is
    /// on another machine is forwarded first, or says why it is not.
    pub fn open_link(&mut self, href: &str, workspace: &str, cx: &mut Context<Self>) {
        let open = match self.view {
            ViewName::Detail => self.selected_workspace_id.clone(),
            _ => String::new(),
        };
        let workspace = match workspace {
            "" => &open,
            w => w,
        };
        let elsewhere = self.place(workspace).is_some();
        match local_url(href) {
            Some((url, port)) if elsewhere => {
                let port = self.port_key(workspace, port);
                self.open_port(workspace, port, Some(url), cx);
            }
            _ => cx.open_url(href.trim()),
        }
    }

    /// What `port` of a workspace is forwarded as ([`forward_key`]).
    fn port_key(&self, workspace: &str, port: u16) -> u16 {
        match self.workspace(workspace).map(|w| w.port) == Some(i64::from(port)) {
            true => 0,
            false => port,
        }
    }

    /// `url` as this machine reaches it: a `localhost` address of a workspace on another machine
    /// is forwarded first, unless it is a forward's address here already.
    pub fn url_from_here(
        &self,
        workspace: &str,
        url: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let there = local_url(url).filter(|(_, port)| {
            let forwards = self.services().machines.forwards();
            self.place(workspace).is_some()
                && !forwards
                    .iter()
                    .any(|f| f.workspace_id == workspace && f.local == *port)
        });
        let Some((there, port)) = there else {
            return Task::ready(Ok(url.to_owned()));
        };
        let forward = self.forward(workspace, self.port_key(workspace, port), false, cx);
        cx.background_spawn(async move { Ok(here(&there, forward.await?.local)) })
    }

    /// Opens a port of a workspace on another machine.
    pub fn open_port(
        &mut self,
        workspace: &str,
        port: u16,
        url: Option<Url>,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_offline(workspace, cx) {
            return;
        }
        let name = self.machine_name(workspace).unwrap_or_default().to_owned();
        let known = self.forward_of(workspace, port).is_some();
        let forward = self.forward(workspace, port, false, cx);
        cx.spawn(async move |this, cx| {
            let forwarded = forward.await;
            let _ = this.update(cx, |_, cx| match forwarded {
                Ok(f) => {
                    let url = url.or_else(|| Url::parse("http://localhost/").ok());
                    if let Some(url) = url {
                        cx.open_url(&here(&url, f.local));
                    }
                    let there = match port {
                        0 => f.local,
                        n => n,
                    };
                    if !known {
                        let said = match there == f.local {
                            true => format!("localhost:{there} is {name}'s now"),
                            false => {
                                format!("{name}'s localhost:{there} is localhost:{} here", f.local)
                            }
                        };
                        toast(ToastKind::Info, said, cx);
                    }
                }
                Err(e) => {
                    let what = match port {
                        0 => "Its port".to_owned(),
                        n => format!("localhost:{n}"),
                    };
                    let said = format!("{what} is on {name}, not here. {e}");
                    toast(ToastKind::Error, said, cx);
                }
            });
        })
        .detach();
    }

    /// Has a port of a workspace on another machine at `localhost` here: for a person who asked
    /// for it, or `by_itself`.
    pub fn forward(
        &self,
        workspace: &str,
        port: u16,
        by_itself: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Forward, String>> {
        let machines = self.services().machines.clone();
        let workspace = workspace.to_owned();
        cx.spawn(async move |this, cx| {
            let f = match by_itself {
                true => machines.forward_by_itself(&workspace, port).await,
                false => machines.forward(&workspace, port).await,
            };
            let _ = this.update(cx, |_, cx| cx.notify());
            f.map_err(|e| e.message)
        })
    }

    pub fn forward_of(&self, workspace: &str, port: u16) -> Option<Forward> {
        let all = self.services().machines.forwards().into_iter();
        all.into_iter()
            .find(|f| f.workspace_id == workspace && f.port == port)
    }

    pub fn stop_forward(&mut self, workspace: &str, port: u16, cx: &mut Context<Self>) {
        self.services().machines.stop_forward(workspace, port);
        cx.notify();
    }

    /// Whether the ports of a project's workspaces elsewhere are forwarded by themselves.
    pub fn forwards_project(&self, project: &str) -> bool {
        self.forwarded.contains(project)
    }

    pub fn set_forwards_project(&mut self, project: &str, on: bool, cx: &mut Context<Self>) {
        match on {
            true => self.forwarded.insert(project.to_owned()),
            false => self.forwarded.remove(project),
        };
        cx.notify();
        let (services, project) = (self.services().clone(), project.to_owned());
        cx.background_spawn(async move {
            let set = services.shell.set_forwarded_project(&project, on);
            if let Err(e) = set.await {
                tracing::warn!("ports: {e}");
            }
        })
        .detach();
    }
}

/// What a port is forwarded as: the workspace's own follows it.
pub fn forward_key(p: &WorkspacePort) -> u16 {
    match p.own {
        true => 0,
        false => p.port,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_on_this_computer() {
        for (href, port) in [
            ("http://localhost:5173/a?b#c", 5173),
            (" http://127.0.0.1:3000", 3000),
            ("http://[::1]:8080/", 8080),
            ("http://0.0.0.0:4000", 4000),
            ("https://localhost/", 443),
            ("http://app.localhost", 80),
            ("http://localhost.:5173/", 5173),
            ("http://app.localhost.:5173", 5173),
            ("http://[::ffff:127.0.0.1]:8000", 8000),
            ("http://[::ffff:0.0.0.0]:8000", 8000),
        ] {
            assert_eq!(local_url(href).unwrap().1, port, "{href}");
        }
        for href in [
            "https://example.com",
            "http://localhost.evil.com:5173",
            "http://localhost..:5173",
            "http://[::ffff:192.168.1.4]:3000",
            "http://192.168.1.4:3000",
            "file:///localhost",
            "localhost:3000",
            "",
        ] {
            assert!(local_url(href).is_none(), "{href}");
        }
    }

    #[test]
    fn an_address_gets_the_port_it_has_here() {
        let h = |href: &str| here(&local_url(href).unwrap().0, 49152);
        assert_eq!(
            h("http://0.0.0.0:5173/a?b#c"),
            "http://localhost:49152/a?b#c"
        );
        assert_eq!(
            h("http://app.localhost:5173/"),
            "http://app.localhost:49152/"
        );
        assert_eq!(
            h("http://[::ffff:127.0.0.1]:5173/a"),
            "http://localhost:49152/a"
        );
        assert_eq!(h("http://localhost.:5173/"), "http://localhost:49152/");
        assert_eq!(
            h("http://app.localhost.:5173/"),
            "http://app.localhost:49152/"
        );
        assert_eq!(h("https://me:pw@localhost/x"), "https://localhost:49152/x");
    }
}
