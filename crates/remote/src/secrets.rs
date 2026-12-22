//! Credentials can be written over the wire, never read back: a settings read carries
//! [`REDACTED`] where a value is set, and a write that still has it keeps the stored value.

pub use recur_domain::REDACTED;
use recur_domain::{CompatibleProvider, Secrets, Settings};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

fn map<T: Serialize + DeserializeOwned + Default>(v: T, f: impl FnOnce(&mut Value)) -> T {
    let mut json = serde_json::to_value(&v).unwrap_or_default();
    f(&mut json);
    serde_json::from_value(json).unwrap_or_default()
}

fn redact_leaves(v: &mut Value) {
    match v {
        Value::String(s) if !s.is_empty() => *s = REDACTED.to_owned(),
        Value::Object(m) => m.values_mut().for_each(redact_leaves),
        _ => {}
    }
}

fn restore_leaves(v: &mut Value, stored: Option<&Value>) {
    match v {
        Value::String(s) if s == REDACTED => {
            *s = stored
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
        Value::Object(m) => m
            .iter_mut()
            .for_each(|(k, v)| restore_leaves(v, stored.and_then(|s| s.get(k)))),
        _ => {}
    }
}

/// `set` with every credential replaced by [`REDACTED`].
pub(crate) fn redact(mut set: Settings) -> Settings {
    let secrets = set.take_secrets();
    set.put_secrets(map(secrets, redact_leaves));
    set
}

/// `set` with every [`REDACTED`] replaced by `stored`'s value.
pub(crate) fn restore(mut set: Settings, stored: &Settings) -> Settings {
    let stored = serde_json::to_value(stored.clone().take_secrets()).unwrap_or_default();
    let secrets: Secrets = set.take_secrets();
    set.put_secrets(map(secrets, |v| restore_leaves(v, Some(&stored))));
    set
}

pub(crate) fn restore_provider(p: CompatibleProvider, stored: &Settings) -> CompatibleProvider {
    let set = Settings {
        compatible_providers: vec![p.clone()],
        ..Settings::default()
    };
    restore(set, stored).compatible_providers.pop().unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_never_read_and_kept_when_untouched() {
        let mut stored = Settings {
            codex_api_key: "sk-codex".into(),
            model_agent: "claude-code/x".into(),
            compatible_providers: vec![CompatibleProvider {
                id: "p".into(),
                api_key: "sk-p".into(),
                extra_headers: [("Authorization".to_owned(), "Bearer t".to_owned())].into(),
                ..Default::default()
            }],
            ..Settings::default()
        };
        stored.bundle_values.insert("linear".into(), "lin".into());
        let sent = redact(stored.clone());
        let wire = serde_json::to_string(&sent).unwrap();
        for secret in ["sk-codex", "sk-p", "Bearer t", "\"lin\""] {
            assert!(!wire.contains(secret), "{secret}");
        }
        assert_eq!(sent.model_agent, stored.model_agent);
        assert_eq!(sent.cursor_api_key, "", "an unset credential reads unset");
        assert_eq!(restore(sent.clone(), &stored), stored);

        let mut edited = sent;
        edited.codex_api_key = "sk-new".into();
        edited.bundle_values.clear();
        let saved = restore(edited.clone(), &stored);
        assert_eq!(saved.codex_api_key, "sk-new");
        assert!(saved.bundle_values.is_empty(), "cleared");
        assert_eq!(saved.compatible_providers[0].api_key, "sk-p");
        assert_eq!(
            restore_provider(edited.compatible_providers[0].clone(), &stored),
            stored.compatible_providers[0]
        );
    }
}
