//! Which machine an id belongs to. A client prefixes another machine's ids with `<machine>~`;
//! an id without a prefix is this machine's. Prefixed ids never reach a host (`docs/remote.md`).

/// Between the machine and the id. Not in any generated id, unreserved in URLs, and not the `:`
/// that separates the parts of route targets.
pub const MACHINE_SEP: char = '~';

const HEX: usize = 12;
/// `m` and the hex digits.
const KEY_LEN: usize = HEX + 1;

/// A host's permanent id as the prefix of its ids, or `None` for an id no host mints.
pub fn machine_key(machine_id: &str) -> Option<String> {
    let key = format!("m{}", machine_id.get(..HEX)?);
    is_machine_key(&key).then_some(key)
}

pub fn is_machine_key(s: &str) -> bool {
    s.len() == KEY_LEN
        && s.strip_prefix('m').is_some_and(|hex| {
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// The machine key and the machine's own id.
pub fn split_machine(id: &str) -> (Option<&str>, &str) {
    match id.split_once(MACHINE_SEP) {
        Some((key, rest)) if is_machine_key(key) => (Some(key), rest),
        _ => (None, id),
    }
}

/// The machine key of a prefixed id; `None` is this machine.
pub fn machine_of(id: &str) -> Option<&str> {
    split_machine(id).0
}

/// The id its own machine knows.
pub fn bare_id(id: &str) -> &str {
    split_machine(id).1
}

/// `id` as `key`'s; an empty id stays empty.
pub fn on_machine(key: &str, id: &str) -> String {
    if id.is_empty() {
        return String::new();
    }
    format!("{key}{MACHINE_SEP}{id}")
}

/// Text without the machine prefixes a client may have put in it.
pub fn bare_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(MACHINE_SEP) {
        let keep = match i.checked_sub(KEY_LEN) {
            Some(k) if rest.get(k..i).is_some_and(is_machine_key) => k,
            _ => i + MACHINE_SEP.len_utf8(),
        };
        out.push_str(&rest[..keep]);
        rest = &rest[i + MACHINE_SEP.len_utf8()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        let key = machine_key("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(key, "m0123456789ab");
        assert_eq!(machine_key("short"), None);
        assert_eq!(machine_key("ZZ23456789abcdef"), None);
        let id = on_machine(&key, "recur.zesty-quiche");
        assert_eq!(id, "m0123456789ab~recur.zesty-quiche");
        assert_eq!(
            split_machine(&id),
            (Some("m0123456789ab"), "recur.zesty-quiche")
        );
        assert_eq!(on_machine(&key, ""), "");
        for local in ["LOOP-1", "a~b", "_global-terminals", "", "m0123456789a~x"] {
            assert_eq!(split_machine(local), (None, local));
        }
    }

    #[test]
    fn text_loses_prefixes_only() {
        assert_eq!(
            bare_text("see @m0123456789ab~W1 and m0123456789ab~W2, ~/x ~ é~"),
            "see @W1 and W2, ~/x ~ é~"
        );
        assert_eq!(bare_text("plain"), "plain");
    }
}
