//! The user bundle Settings keeps `[[policy]]` entries in. A user policy wins
//! on id, so editing a shipped policy saves a copy here and Reset removes it.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;

use toml::{Table, Value};

use crate::loops::{FindingsThreshold, Policy, SEVERITY_LEVELS};
use crate::manifest::parse_manifest_full;
use crate::{Error, err};

/// The bundle's directory under the user bundles root. It loads last.
pub const USER_POLICIES_DIR: &str = "Policies";

/// Saves `p` over the user policy with its id, or adds it.
pub fn save_user_policy(user_dir: &str, p: &Policy) -> Result<(), Error> {
    let entry = policy_table(p);
    edit(user_dir, |list| {
        list.retain(|v| id_of(v) != p.id);
        list.push(Value::Table(entry));
    })
}

/// Removes the user policy `id`. A shipped one with that id shows again.
pub fn remove_user_policy(user_dir: &str, id: &str) -> Result<(), Error> {
    edit(user_dir, |list| list.retain(|v| id_of(v) != id))
}

/// What the ids of policies made in Settings start with.
pub const USER_POLICY_PREFIX: &str = "user.policies.";

/// A free id for a new policy named `name`, from its ASCII letters and digits.
pub fn new_policy_id(name: &str, taken: &[String]) -> String {
    let mut slug = String::new();
    for c in name.trim().to_lowercase().chars() {
        match c.is_ascii_alphanumeric() {
            true => slug.push(c),
            false if !slug.ends_with('-') => slug.push('-'),
            false => {}
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(48).collect();
    let base = format!(
        "{USER_POLICY_PREFIX}{}",
        if slug.is_empty() { "policy" } else { &slug }
    );
    let mut id = base.clone();
    let mut n = 2;
    while taken.contains(&id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// The lowest severity a threshold makes a run fix ("" when it has no bar).
pub fn fix_from(t: &FindingsThreshold) -> &'static str {
    if t.all_zero {
        return SEVERITY_LEVELS[0];
    }
    SEVERITY_LEVELS
        .into_iter()
        .find(|l| t.levels.contains_key(*l))
        .unwrap_or("")
}

/// Every severity from `level` up must reach zero.
// simplify: per-severity caps above zero are not editable in Settings; saving replaces them with
// this floor. Hand-edit the bundle for caps.
pub fn threshold_from(level: &str) -> FindingsThreshold {
    let at = SEVERITY_LEVELS.iter().position(|l| *l == level);
    FindingsThreshold {
        all_zero: false,
        levels: at.map_or_else(BTreeMap::new, |at| {
            SEVERITY_LEVELS[at..]
                .iter()
                .map(|l| (l.to_string(), 0))
                .collect()
        }),
    }
}

fn id_of(v: &Value) -> &str {
    v.get("id").and_then(Value::as_str).unwrap_or_default()
}

fn policy_table(p: &Policy) -> Table {
    let mut t = Table::new();
    let mut s = |k: &str, v: &str| {
        if !v.is_empty() {
            t.insert(k.into(), Value::String(v.into()));
        }
    };
    s("id", &p.id);
    s("name", &p.name);
    s("hint", &p.hint);
    s("on_max_rounds", &p.on_max_rounds);
    s("plan_approval", &p.plan_approval);
    s("timeout", &p.timeout);
    s("on_fail", &p.on_fail);
    t.insert("max_rounds".into(), Value::Integer(p.max_rounds));
    t.insert("retries".into(), Value::Integer(p.retries));
    t.insert("extend_rounds".into(), Value::Integer(p.extend_rounds));
    let th = &p.findings_threshold;
    if th.all_zero {
        t.insert("findings_threshold".into(), Value::Integer(0));
    } else if !th.levels.is_empty() {
        let levels = th
            .levels
            .iter()
            .map(|(k, v)| (k.clone(), Value::Integer(*v)))
            .collect();
        t.insert("findings_threshold".into(), Value::Table(levels));
    }
    t
}

/// Rewrites the bundle's `[[policy]]` list, refusing a result the bundle
/// loader would skip.
fn edit(user_dir: &str, f: impl FnOnce(&mut Vec<Value>)) -> Result<(), Error> {
    let dir = Path::new(user_dir).join(USER_POLICIES_DIR);
    let file = dir.join("bundle.toml");
    let mut doc: Table = match std::fs::read_to_string(&file) {
        Ok(s) => s.parse().map_err(|e| err!("{}: {e}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let meta = [
                ("name", "Policies"),
                ("id", "user.policies"),
                ("version", "1.0.0"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), Value::String(v.to_owned())))
            .collect();
            Table::from_iter([("bundle".to_owned(), Value::Table(meta))])
        }
        Err(e) => return Err(err!("{}: {e}", file.display())),
    };
    let mut list = match doc.remove("policy") {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    f(&mut list);
    if !list.is_empty() {
        doc.insert("policy".into(), Value::Array(list));
    }
    let out = toml::to_string(&doc).map_err(|e| err!("policies: {e}"))?;
    let dir_s = dir.to_string_lossy();
    parse_manifest_full(&dir_s, out.as_bytes())?;
    std::fs::create_dir_all(&dir).map_err(|e| err!("{}: {e}", dir.display()))?;
    let mut tmp =
        tempfile::NamedTempFile::new_in(&dir).map_err(|e| err!("{}: {e}", dir.display()))?;
    tmp.write_all(out.as_bytes())
        .map_err(|e| err!("{}: {e}", file.display()))?;
    tmp.persist(&file)
        .map_err(|e| err!("{}: {e}", file.display()))?;
    Ok(())
}
