//! `session.delta` and `session.thinking` carry the whole block so far. A connection that was
//! sent a block's text is sent only what was added to it (`more`), or a reply would cost the
//! square of its length.

use std::collections::HashMap;

use serde_json::Value;

/// Blocks a client keeps, and how long one gets: a host is not trusted with its memory.
const MAX_BLOCKS: usize = 256;
const MAX_TEXT: usize = crate::protocol::MAX_EVENT;

/// The block a payload is about, and whether more can follow. `None` carries no block's text.
pub(crate) fn block(name: &str, data: &Value) -> Option<(String, bool)> {
    if !matches!(name, "session.delta" | "session.thinking") || !data["text"].is_string() {
        return None;
    }
    let mut key = name.to_owned();
    for k in ["workspaceId", "code", "surface", "ownerCode", "parentId"] {
        key.push('\n');
        key.push_str(data[k].as_str().unwrap_or_default());
    }
    Some((key, data["replace"] == true && data["done"] != true))
}

/// The text of a connection's open blocks, on the client, by machine.
#[derive(Default)]
pub(crate) struct Blocks(HashMap<String, String>);

impl Blocks {
    /// Makes `data` whole. False when what it adds to never came, or is too much.
    pub fn complete(&mut self, place: &str, name: &str, data: &mut Value, more: bool) -> bool {
        let Some((key, open)) = block(name, data) else {
            return !more;
        };
        let key = format!("{place}\n{key}");
        let mut text = self.0.remove(&key).unwrap_or_default();
        if more && text.is_empty() {
            return false;
        }
        let part = data["text"].as_str().unwrap_or_default();
        if more {
            text.push_str(part);
            data["text"] = Value::String(text.clone());
        } else {
            part.clone_into(&mut text);
        }
        if text.len() > MAX_TEXT {
            return false;
        }
        if open {
            if self.0.len() >= MAX_BLOCKS {
                self.0.clear();
            }
            self.0.insert(key, text);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_block_is_put_together() {
        let mut b = Blocks::default();
        let delta = |code: &str, text: &str, done: bool| json!({"workspaceId": "w", "code": code, "text": text, "replace": true, "done": done});
        let mut put = |mut d: Value, more| {
            b.complete("", "session.delta", &mut d, more)
                .then(|| d["text"].as_str().unwrap().to_owned())
        };
        assert_eq!(put(delta("PA", "never came", false), true), None);
        assert_eq!(put(delta("PA", "One", false), false).unwrap(), "One");
        assert_eq!(put(delta("PB", "Other", false), false).unwrap(), "Other");
        assert_eq!(put(delta("PA", " two", false), true).unwrap(), "One two");
        assert_eq!(put(delta("PB", "!", false), true).unwrap(), "Other!");
        assert_eq!(
            put(delta("PA", "One two.", true), false).unwrap(),
            "One two."
        );
        assert_eq!(put(delta("PA", " three", false), true), None);
        let mut tokens = json!({"workspaceId": "w", "code": "PB", "tokens": 5});
        assert!(b.complete("", "session.thinking", &mut tokens, false));
        let mut other = json!({"text": "x"});
        assert!(!b.complete("", "session.user", &mut other, true));
    }
}
