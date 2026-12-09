//! Workspace ids. One minted today is `<project>.<kitchen>_<unique>`
//! (`recur.toasty-bagel_k7mq2xf9`): no other machine mints it and it goes where the workspace
//! goes, so it needs no machine prefix. Older ids lack the unique part and are unique on their
//! machine only. People see the part before it.

use crate::ids::SHORT_ID_LENGTH;
use crate::shortid;

/// The id of a new workspace named `kitchen` in `project_id`.
pub fn new_workspace_id(project_id: &str, kitchen: &str) -> Result<String, shortid::Error> {
    let unique = shortid::suffix(SHORT_ID_LENGTH)?;
    Ok(format!("{project_id}.{kitchen}_{unique}"))
}

/// Whether `id` is unique across machines.
pub fn is_permanent(id: &str) -> bool {
    split(id).is_some()
}

/// `id` without the unique part: what people read, and what names the branch and the folder.
pub fn readable_workspace_id(id: &str) -> &str {
    let id = crate::bare_id(id);
    split(id).unwrap_or(id)
}

/// The permanent id `s` starts with, when what follows it is `-` (an agent's id).
pub fn permanent_head(s: &str) -> Option<&str> {
    s.match_indices('-')
        .rev()
        .map(|(i, _)| &s[..i])
        .find(|head| is_permanent(head))
}

/// What comes before the unique part of a permanent id.
fn split(id: &str) -> Option<&str> {
    let (readable, unique) = id.rsplit_once('_')?;
    let (project, kitchen) = readable.rsplit_once('.')?;
    let mut words = kitchen.split('-');
    let word = |w: Option<&str>| {
        w.is_some_and(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase()))
    };
    let named = word(words.next()) && word(words.next());
    let number = words
        .next()
        .is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    (named
        && number
        && words.next().is_none()
        && !project.is_empty()
        && project.bytes().all(plain)
        && unique.len() == SHORT_ID_LENGTH as usize
        && shortid::is_suffix(unique))
    .then_some(readable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_ids_are_permanent() {
        for kitchen in ["toasty-bagel", "toasty-bagel-12"] {
            let id = new_workspace_id("recur", kitchen).unwrap();
            assert!(is_permanent(&id), "{id}");
            assert_eq!(readable_workspace_id(&id), format!("recur.{kitchen}"));
            assert_ne!(id, new_workspace_id("recur", kitchen).unwrap());
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "{id}: safe in paths, URLs and refs"
            );
        }
    }

    #[test]
    fn no_other_id_is_permanent() {
        for id in [
            "",
            "recur.toasty-bagel",
            "recur.toasty-bagel-2",
            "toasty-bagel",
            "LOOP-2231",
            "W1",
            "recur",
            "my-app",
            "files",
            "find_k7mq2xf9",
            "gh-recur-12",
            "482",
            "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
            "recur.toasty-bagel-PA",
            "recur.toasty-bagel_k7mq2xf9-PA",
            "chat:recur.toasty-bagel_k7mq2xf9",
            "ib-chat-recur.toasty-bagel_k7mq2xf9-PA",
            "esc-recur.toasty-bagel_k7mq2xf9-17",
            "perm-1700000000000000000-1",
            "app-APP2",
            "_global-terminals",
            "m0123456789ab~recur.toasty-bagel_k7mq2xf9",
            "recur.toasty-bagel_k7mq2xf",
            "recur.toasty-bagel_k7mq2xf99",
            "recur.toasty-bagel_27mq2xf9",
            "recur.toasty-bagel_k7mq2xi0",
            "recur.toasty_k7mq2xf9",
            "recur.toasty-bagel-x_k7mq2xf9",
            ".toasty-bagel_k7mq2xf9",
            "a/b.toasty-bagel_k7mq2xf9",
        ] {
            assert!(!is_permanent(id), "{id}");
        }
    }

    #[test]
    fn readable_drops_machine_and_unique_part() {
        for (id, want) in [
            ("recur.toasty-bagel_k7mq2xf9", "recur.toasty-bagel"),
            ("recur.toasty-bagel", "recur.toasty-bagel"),
            ("m0123456789ab~recur.toasty-bagel", "recur.toasty-bagel"),
            ("LOOP-1", "LOOP-1"),
        ] {
            assert_eq!(readable_workspace_id(id), want);
        }
        assert_eq!(
            permanent_head("recur.toasty-bagel_k7mq2xf9-PA"),
            Some("recur.toasty-bagel_k7mq2xf9")
        );
        assert_eq!(permanent_head("recur.toasty-bagel-PA"), None);
    }
}
