//! Reads a place's ids as this client's in what its host sends, and back in what is sent to the
//! host ([`Place`] says how). Where the ids are is generated from the types (`build/ids.rs`,
//! `ids.txt`).

use recur_domain::{MACHINE_SEP, bare_text, is_permanent, machine_of, permanent_head};
use serde_json::{Map, Value};

use crate::place::{Place, Seats};
use crate::protocol::{Args, CallError};

/// The ids inside one JSON value.
#[derive(Debug)]
pub(crate) enum Rule {
    Plain,
    /// A string, or a list of them. The same goes for the next three.
    Id,
    Workspace,
    Project,
    Pr,
    /// A map keyed by ids.
    Keys(&'static Rule, &'static Rule),
    Map(&'static Rule),
    List(&'static Rule),
    Struct(&'static [(&'static str, &'static Rule)]),
    /// A route target: `loop:<id>`, `chat:<id>:<code>`, `view:<name>`.
    Target,
    /// An asset URL, or a path under `workspaces/<id>`.
    Url,
    /// An agent's id: `<workspace>-<code>`, or `app-<code>` for an Ask Recur tab.
    Agent,
    /// An id when its struct's `surface` is `app`.
    App,
    /// A feed card's JSON.
    Card,
    /// Prose a client may have put ids in.
    Text,
}

#[derive(Debug)]
pub(crate) struct CallRule {
    pub args: &'static [(&'static str, &'static Rule)],
    pub ret: &'static Rule,
}

include!(concat!(env!("OUT_DIR"), "/ids.rs"));

/// The query parameter that says which machine serves an asset URL with no id in it.
const MACHINE_PARAM: &str = "machine";

type Each<'a> = &'a mut dyn FnMut(&Rule, &str) -> Result<String, CallError>;

/// Replaces every string in `v` that its rule says holds an id by what `f` makes of it.
pub(crate) fn walk(rule: &Rule, v: &mut Value, f: Each<'_>) -> Result<(), CallError> {
    match (rule, v) {
        (Rule::Keys(key, inner), Value::Object(m)) => {
            let mut out = Map::new();
            for (k, mut v) in std::mem::take(m) {
                walk(inner, &mut v, f)?;
                out.insert(f(key, &k)?, v);
            }
            *m = out;
        }
        (Rule::Map(inner), Value::Object(m)) => {
            for v in m.values_mut() {
                walk(inner, v, f)?;
            }
        }
        (Rule::Struct(fields), Value::Object(m)) => {
            // The Ask Recur events say so themselves.
            let app = m.get("surface").and_then(Value::as_str) == Some("app");
            for (key, rule) in *fields {
                let rule = match rule {
                    Rule::App if !app => continue,
                    Rule::App => &Rule::Id,
                    rule => *rule,
                };
                if let Some(v) = m.get_mut(*key) {
                    walk(rule, v, f)?;
                }
            }
        }
        // serde reads a struct from an array too, whose ids would stay as they are.
        (Rule::Struct(_), v @ Value::Array(_)) => *v = Value::Null,
        (Rule::List(inner), Value::Array(list)) => {
            for v in list {
                walk(inner, v, f)?;
            }
        }
        (Rule::Card, Value::String(s)) => {
            if let Ok(mut card) = serde_json::from_str::<Value>(s)
                && let Some(Value::Array(children)) = card.get_mut("children")
            {
                for id in children.iter_mut().filter_map(|c| c.get_mut("id")) {
                    walk(&Rule::Workspace, id, f)?;
                }
                *s = card.to_string();
            }
        }
        (Rule::Plain, _) => {}
        (rule, Value::String(s)) => *s = f(rule, s)?,
        (
            Rule::Id | Rule::Workspace | Rule::Project | Rule::Pr | Rule::Text,
            Value::Array(list),
        ) => {
            for v in list {
                walk(rule, v, f)?;
            }
        }
        (Rule::Text, Value::Object(m)) => {
            for v in m.values_mut() {
                walk(rule, v, f)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Makes the ids in a host's JSON `place`'s.
pub(crate) fn qualify(place: &Place, rule: &Rule, v: &mut Value) {
    let _ = walk(rule, v, &mut |rule, s| Ok(place.shown(rule, s)));
}

/// [`qualify`] for an event, or false for one that is not the place's to send: about a workspace
/// another place owns.
pub(crate) fn qualify_event(place: &Place, rule: &Rule, v: &mut Value) -> bool {
    if anothers(place, rule, v) {
        // Its totals are the place's whatever it is about.
        let (Rule::Struct(fields), Value::Object(m)) = (rule, &mut *v) else {
            return false;
        };
        if !fields.iter().any(|(key, _)| *key == "byWorkspace") {
            return false;
        }
        for about in ["workspaceId", "code", "tabUnseen"] {
            m.remove(about);
        }
    }
    qualify(place, rule, v);
    true
}

/// Whether an event, its lists apart, names a workspace that another place owns: what this client
/// knows elsewhere has a new id there, not here.
fn anothers(place: &Place, rule: &Rule, v: &Value) -> bool {
    let id = match (rule, v) {
        (Rule::Struct(fields), Value::Object(m)) => {
            let named = |(key, rule): &(&str, &'static Rule)| {
                m.get(*key).is_some_and(|v| anothers(place, rule, v))
            };
            return fields.iter().any(named);
        }
        (Rule::Workspace, Value::String(s)) => s,
        (Rule::Target, Value::String(s)) => target_id(s),
        (Rule::Agent, Value::String(s)) => permanent_head(s).unwrap_or_default(),
        _ => return false,
    };
    place.seats.elsewhere(Some(&place.key), id)
}

/// The id in a route target.
pub(crate) fn target_id(target: &str) -> &str {
    let rest = target.split_once(':').map_or("", |(_, rest)| rest);
    rest.split(':').next().unwrap_or_default()
}

/// Makes the ids in a call's arguments the place's own. An id of another machine is an error:
/// the call belongs somewhere else.
pub(crate) fn strip_args(place: &Place, rule: &CallRule, args: &mut Args) -> Result<(), CallError> {
    for (name, rule) in rule.args {
        if let Some(v) = args.0.get_mut(*name) {
            walk(rule, v, &mut |rule, s| place.own(rule, s))?;
        }
    }
    Ok(())
}

const WORKSPACES: &str = "workspaces/";

/// The id in a path under `workspaces/`, and what is before and after it.
fn workspaces_path(s: &str) -> Option<(&str, &str, &str)> {
    let at = match s.find(WORKSPACES) {
        Some(0) => 0,
        _ => s.find("/workspaces/")? + 1,
    };
    let (before, rest) = s.split_at(at + WORKSPACES.len());
    let (id, after) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    Some((before, id, after))
}

impl Place {
    /// What this client calls what the place's host calls `s`.
    pub fn shown(&self, rule: &Rule, s: &str) -> String {
        match rule {
            Rule::Id | Rule::App => self.id(s),
            Rule::Workspace => self.workspace(s),
            Rule::Project => self.project(s),
            Rule::Pr => self.pr(s),
            Rule::Target => self.target(s),
            Rule::Url => self.url(s),
            Rule::Agent => match (s.strip_prefix("app-"), permanent_head(s)) {
                (Some(code), _) => format!("app-{}", self.id(code)),
                (_, Some(_)) => s.to_owned(),
                _ => self.id(s),
            },
            _ => s.to_owned(),
        }
    }

    fn target(&self, target: &str) -> String {
        let Some((kind, rest)) = target.split_once(':') else {
            return target.to_owned();
        };
        let (id, after) = rest.split_at(rest.find(':').unwrap_or(rest.len()));
        let id = match kind {
            "view" => return target.to_owned(),
            "pr" => self.pr(id),
            "chat" | "loop" | "workspace" => self.workspace(id),
            _ => self.id(id),
        };
        format!("{kind}:{id}{after}")
    }

    /// GitHub's images are the same from anywhere; they stay as they are.
    fn url(&self, url: &str) -> String {
        if let Some((path, _)) = url.split_once('?') {
            if matches!(path, "/workspace-file" | "/chat-image" | "/external-file") {
                // The first one counts, and the place names no other.
                return url.replacen('?', &format!("?{MACHINE_PARAM}={}&", self.key), 1);
            }
            return url.to_owned();
        }
        match workspaces_path(url) {
            Some((before, id, after)) => format!("{before}{}{after}", self.workspace(id)),
            None => url.to_owned(),
        }
    }

    /// What the place's host calls what this client calls `s`.
    fn own(&self, rule: &Rule, s: &str) -> Result<String, CallError> {
        match rule {
            Rule::Id | Rule::App => self.own_id(s),
            Rule::Workspace => self.own_workspace(s),
            Rule::Project => self.own_project(s),
            Rule::Pr => self.own_pr(s),
            Rule::Url => self.own_url(s),
            Rule::Agent | Rule::Target | Rule::Text if s.contains(MACHINE_SEP) => Ok(bare_text(s)),
            _ => Ok(s.to_owned()),
        }
    }

    fn own_url(&self, url: &str) -> Result<String, CallError> {
        let Some((path, query)) = url.split_once('?') else {
            return Ok(bare_text(&url.replace("%7E", "~")));
        };
        let params = || url::form_urlencoded::parse(query.as_bytes());
        // The host made it, so what it names is the host's own.
        let hosted = params().any(|(k, _)| k == MACHINE_PARAM);
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in params().filter(|(k, _)| k != MACHINE_PARAM) {
            let own = match &*k {
                "workspace" if !hosted => self.own_workspace(&v)?,
                "project" if !hosted => self.own_project(&v)?,
                _ => v.into_owned(),
            };
            out.append_pair(&k, &own);
        }
        Ok(format!("{path}?{}", out.finish()))
    }
}

/// The workspace an asset URL names.
pub(crate) fn url_workspace(url: &str) -> Option<String> {
    if let Some((_, query)) = url.split_once('?') {
        let mut all = url::form_urlencoded::parse(query.as_bytes());
        let (_, id) = all.find(|(k, _)| k == "workspace")?;
        return Some(id.into_owned());
    }
    Some(workspaces_path(url)?.1.to_owned())
}

/// The machine that serves an asset URL; `None` is this one.
pub(crate) fn url_machine(seats: &Seats, url: &str) -> Option<String> {
    let at = |id: &str| match machine_of(id) {
        Some(key) => Some(key.to_owned()),
        None if is_permanent(id) => seats.owner(id),
        None => None,
    };
    if let Some((_, query)) = url.split_once('?') {
        let param = |name: &str| {
            let mut all = url::form_urlencoded::parse(query.as_bytes());
            let (_, v) = all.find(|(k, v)| k == name && !v.is_empty())?;
            Some(v.into_owned())
        };
        if let Some(key) = param(MACHINE_PARAM).filter(|k| recur_domain::is_machine_key(k)) {
            return Some(key);
        }
        return at(&param("workspace").or_else(|| param("project"))?);
    }
    at(workspaces_path(&url.replace("%7E", "~"))?.1)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::place::{Names, TwoWay};
    use crate::protocol::ErrorCode;
    use serde_json::json;

    const M: &str = "m0123456789ab";
    const FAR: &str = "mffffffffffff";
    const W: &str = "recur.toasty-bagel_k7mq2xf9";

    fn place() -> Place {
        Place::new(M.into(), Arc::default())
    }

    fn shown(place: &Place, rule: Rule, s: &str) -> String {
        let mut v = json!(s);
        qualify(place, &rule, &mut v);
        v.as_str().unwrap().to_owned()
    }

    fn own(rule: Rule, s: &str) -> Result<String, CallError> {
        place().own(&rule, s)
    }

    #[test]
    fn targets_urls_agents_and_cards() {
        for (rule, from, to) in [
            (Rule::Target, "loop:W1", "loop:m0123456789ab~W1"),
            (Rule::Target, "chat:W1:PA2", "chat:m0123456789ab~W1:PA2"),
            (Rule::Target, "pr:482", "pr:m0123456789ab~482"),
            (Rule::Target, "view:pr", "view:pr"),
            (
                Rule::Url,
                "/workspaces/W1/a.png",
                "/workspaces/m0123456789ab~W1/a.png",
            ),
            (
                Rule::Url,
                "workspaces/W1/a.md",
                "workspaces/m0123456789ab~W1/a.md",
            ),
            (
                Rule::Url,
                "/x/workspaces/W1/a.png",
                "/x/workspaces/m0123456789ab~W1/a.png",
            ),
            (
                Rule::Url,
                "/chat-image?path=a",
                "/chat-image?machine=m0123456789ab&path=a",
            ),
            (
                Rule::Url,
                "/gh-image?url=https%3A%2F%2Fx",
                "/gh-image?url=https%3A%2F%2Fx",
            ),
            (Rule::Agent, "W1-PA", "m0123456789ab~W1-PA"),
            (Rule::Agent, "app-APP", "app-m0123456789ab~APP"),
            (Rule::Id, "", ""),
            (Rule::Workspace, "", ""),
        ] {
            assert_eq!(shown(&place(), rule, from), to);
        }
        let card = r#"{"children":[{"id":"W2"},{"id":"recur.toasty-bagel_k7mq2xf9"}]}"#;
        let card: Value = serde_json::from_str(&shown(&place(), Rule::Card, card)).unwrap();
        let want = json!({"children": [{"id": "m0123456789ab~W2"}, {"id": W}]});
        assert_eq!(card, want);
        assert_eq!(shown(&place(), Rule::Card, "not json"), "not json");
    }

    #[test]
    fn a_permanent_workspace_is_bare_everywhere() {
        let place = place();
        for (rule, s) in [
            (Rule::Workspace, W.to_owned()),
            (Rule::Target, format!("chat:{W}:PA2")),
            (Rule::Target, format!("workspace:{W}")),
            (Rule::Url, format!("/workspaces/{W}/a.png")),
            (Rule::Agent, format!("{W}-PA")),
        ] {
            assert_eq!(shown(&place, rule, &s), s);
        }
        assert_eq!(place.seats.owner(W).as_deref(), Some(M), "heard of there");
        let url = format!("/workspaces/{W}/a.png");
        assert_eq!(url_machine(&place.seats, &url).as_deref(), Some(M));
        let url = format!("/workspace-file?project=p&workspace={W}&path=a");
        assert_eq!(url_machine(&place.seats, &url).as_deref(), Some(M));
        assert_eq!(own(Rule::Workspace, W).unwrap(), W);

        // An inbox row's id is made of one, and belongs to its machine.
        let inbox = format!("ib-retry-{W}");
        let there = format!("{M}~{inbox}");
        assert_eq!(shown(&place, Rule::Id, &inbox), there);
        assert!(own(Rule::Id, &inbox).is_err());
    }

    #[test]
    fn an_id_of_another_place_is_the_places_own_to_say() {
        for rule in [
            || Rule::Id,
            || Rule::Workspace,
            || Rule::Project,
            || Rule::Pr,
        ] {
            let place = place();
            let far = format!("{FAR}~x");
            assert_eq!(shown(&place, rule(), &far), format!("{M}~{far}"));
            assert_eq!(own(rule(), &format!("{M}~{far}")).unwrap(), far);
            let once = shown(&place, rule(), "x");
            assert_eq!(once, format!("{M}~x"));
            assert_eq!(shown(&place, rule(), &once), once, "never nested");
        }
        let far = format!("chat:{FAR}~W1:PA");
        let there = format!("chat:{M}~{FAR}~W1:PA");
        assert_eq!(shown(&place(), Rule::Target, &far), there);
        let url = format!("/workspaces/{FAR}~W1/a");
        let there = format!("/workspaces/{M}~{FAR}~W1/a");
        assert_eq!(shown(&place(), Rule::Url, &url), there);
        let url = format!("/chat-image?path=a&machine={FAR}");
        let there = shown(&place(), Rule::Url, &url);
        let seats = Seats::default();
        assert_eq!(url_machine(&seats, &there).as_deref(), Some(M));
    }

    #[test]
    fn events_about_anothers_workspace_are_not_heard() {
        let event = |id: &str| json!({ "workspaceId": id });
        let rule = Rule::Struct(&[
            ("workspaceId", &Rule::Workspace),
            ("fromWorkspaceId", &Rule::Workspace),
            ("target", &Rule::Target),
            ("agentId", &Rule::Agent),
            (
                "question",
                &Rule::Struct(&[("workspaceId", &Rule::Workspace)]),
            ),
        ]);
        let place = place();
        let sends = |mut v: Value| qualify_event(&place, &rule, &mut v);
        assert!(sends(event("W1")) && sends(event(W)));
        let at = |place: Option<&str>, generation| {
            let seat = crate::place::Seat {
                lost: false,
                since: 0,
                id: W,
                generation,
                released: None,
            };
            (place.map(str::to_owned), seat)
        };
        // Another place has it, and listed it first.
        let (far, seat) = at(Some(FAR), 1);
        place.seats.listed(far.as_deref(), 0, [seat].into_iter());
        assert!(!sends(event(W)));
        assert!(!sends(json!({"workspaceId": "W1", "fromWorkspaceId": W})));
        assert!(!sends(json!({"target": format!("chat:{W}:PA")})));
        assert!(sends(json!({"target": "chat:W1:PA"})));
        assert!(!sends(json!({"workspaceId": W, "byWorkspace": {}})));
        assert!(!sends(
            json!({"workspaceId": "W1", "question": {"workspaceId": W}})
        ));
        assert!(!sends(
            json!({"workspaceId": "W1", "agentId": format!("{W}-PA")})
        ));
        let totals = Rule::Struct(&[
            ("workspaceId", &Rule::Workspace),
            ("byWorkspace", &Rule::Keys(&Rule::Workspace, &Rule::Plain)),
        ]);
        let mut about = json!({"workspaceId": W, "code": "PA", "tabUnseen": true, "unseen": 3});
        assert!(qualify_event(&place, &totals, &mut about));
        assert_eq!(about, json!({"unseen": 3}), "the totals are its own");
        // It moved here.
        let (here, seat) = at(None, 2);
        place.seats.listed(here.as_deref(), 0, [seat].into_iter());
        assert!(!sends(event(W)), "the old place is not the one to tell");
    }

    #[test]
    fn asset_urls_route_and_come_back_bare() {
        let seats = Seats::default();
        for (url, bare) in [
            ("/workspaces/m0123456789ab~W1/a.png", "/workspaces/W1/a.png"),
            (
                "/chat-image?path=%2Fa&machine=m0123456789ab",
                "/chat-image?path=%2Fa",
            ),
            (
                "/workspace-file?project=m0123456789ab%7Ep&workspace=m0123456789ab%7EW1&path=a~b",
                "/workspace-file?project=p&workspace=W1&path=a%7Eb",
            ),
            (
                "/workspace-file?project=p&workspace=W1&path=a&machine=m0123456789ab",
                "/workspace-file?project=p&workspace=W1&path=a",
            ),
        ] {
            assert_eq!(url_machine(&seats, url).as_deref(), Some(M), "{url}");
            assert_eq!(own(Rule::Url, url).unwrap(), bare);
        }
        for local in [
            "/workspaces/W1/a.png",
            "/workspaces/recur.toasty-bagel_k7mq2xf9/a.png",
            "/workspace-file?project=p&path=a",
            "/gh-image?url=x",
        ] {
            assert_eq!(url_machine(&seats, local), None, "{local}");
        }
    }

    #[test]
    fn an_id_of_another_machine_is_refused() {
        for rule in [
            || Rule::Id,
            || Rule::Workspace,
            || Rule::Project,
            || Rule::Pr,
        ] {
            assert_eq!(own(rule(), "m0123456789ab~W1").unwrap(), "W1");
            assert!(own(rule(), "mffffffffffff~W1").is_err());
            assert!(own(rule(), "W1").is_err());
        }
        let e = own(Rule::Project, "p").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotThere);
    }

    #[test]
    fn joined_projects_and_prs_go_by_one_id() {
        let place = place();
        let two = |own: &str, shown: &str| {
            let mut t = TwoWay::default();
            t.insert(own.into(), shown.into());
            t
        };
        place.set_names(Names {
            projects: two("theirs", "mine"),
            prs: two("gh-theirs-7", "gh-mine-7"),
        });
        assert_eq!(shown(&place, Rule::Project, "theirs"), "mine");
        assert_eq!(shown(&place, Rule::Project, "mine"), format!("{M}~mine"));
        assert_eq!(place.own(&Rule::Project, "mine").unwrap(), "theirs");
        let other = format!("{M}~mine");
        assert_eq!(place.own(&Rule::Project, &other).unwrap(), "mine");
        assert_eq!(shown(&place, Rule::Pr, "gh-theirs-7"), "gh-mine-7");
        assert_eq!(
            shown(&place, Rule::Target, "pr:gh-theirs-7"),
            "pr:gh-mine-7"
        );
        assert_eq!(place.own(&Rule::Pr, "gh-mine-7").unwrap(), "gh-theirs-7");
        // What the view builds names the project as shown; what the host made, as its own.
        let url = format!("/workspace-file?project=mine&workspace={W}&path=a");
        let want = format!("/workspace-file?project=theirs&workspace={W}&path=a");
        assert_eq!(place.own(&Rule::Url, &url).unwrap(), want);
        let hosted = format!("/workspace-file?project=mine&path=a&machine={M}");
        let want = "/workspace-file?project=mine&path=a";
        assert_eq!(place.own(&Rule::Url, &hosted).unwrap(), want);
        // Names that only look alike stay what they are.
        assert_eq!(shown(&place, Rule::Id, "theirs"), format!("{M}~theirs"));
    }
}
