//! Generated agent name prefixes and the rules for roles and channel names.
//! The store calls it when registering an agent. The HTTP router and `setup`
//! call `is_valid_channel_name` before using a channel name. It calls only
//! the `rand` crate.

use rand::seq::IndexedRandom;

/// First words of a generated prefix. All lowercase ASCII letters, so a prefix
/// is a valid part of an agent name.
pub const ADJECTIVES: &[&str] = &[
    "amber", "bold", "brisk", "calm", "clever", "crisp", "deft", "eager", "fair", "fleet",
    "gentle", "glad", "hardy", "jolly", "keen", "kind", "lively", "lucid", "merry", "mild", "neat",
    "nimble", "plain", "proud", "quick", "quiet", "rapid", "sharp", "silent", "sleek", "smart",
    "snug", "steady", "still", "stout", "sunny", "swift", "tidy", "vivid", "warm",
];

/// Second words of a generated prefix. All lowercase ASCII letters, like
/// `ADJECTIVES`.
pub const NOUNS: &[&str] = &[
    "badger", "beacon", "birch", "brook", "cedar", "comet", "crane", "delta", "ember", "falcon",
    "fjord", "harbor", "heron", "island", "jasper", "kestrel", "lagoon", "lantern", "linnet",
    "maple", "meadow", "orchid", "osprey", "otter", "pebble", "pine", "plover", "quartz", "raven",
    "reef", "ridge", "river", "robin", "saffron", "sparrow", "summit", "thistle", "trout",
    "willow", "wren",
];

/// A random `adjective-noun` pair, such as `calm-otter`. The store joins it to
/// the role as `<prefix>--<role>` and retries with a new prefix when the name
/// is already taken in the channel.
pub fn random_prefix() -> String {
    let mut rng = rand::rng();
    #[expect(
        clippy::expect_used,
        reason = "ADJECTIVES is a non-empty constant, so choose always returns a word"
    )]
    let adjective = ADJECTIVES.choose(&mut rng).expect("non-empty list");
    #[expect(
        clippy::expect_used,
        reason = "NOUNS is a non-empty constant, so choose always returns a word"
    )]
    let noun = NOUNS.choose(&mut rng).expect("non-empty list");
    format!("{adjective}-{noun}")
}

/// Whether `role` matches `^[a-z0-9]+(-[a-z0-9]+)*$` and is not `human`.
/// Hyphens separate non-empty groups, so a role never contains `--` and the
/// first `--` in an agent name always marks where the prefix ends. `human` is
/// reserved because messages typed in the TUI are shown as sent by `human`.
pub fn is_valid_role(role: &str) -> bool {
    if role == "human" || role.is_empty() {
        return false;
    }
    role.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// Whether `name` matches `^[A-Za-z0-9._-]+$`: non-empty, and only ASCII
/// letters, digits, `.`, `_` and `-`. A channel name is a URL path segment and a
/// CLI argument, so anything that would need escaping in either is rejected.
pub fn is_valid_channel_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Tests for the name rules.
#[cfg(test)]
mod tests {
    use super::*;

    /// Case: accepted and rejected channel names. Fixture: literal strings,
    /// including an empty name, a space, a slash and a non-ASCII letter.
    #[test]
    fn channel_name_pattern() {
        assert!(is_valid_channel_name("repo"));
        assert!(is_valid_channel_name("my.repo_2-x"));
        assert!(!is_valid_channel_name(""));
        assert!(!is_valid_channel_name("bad name"));
        assert!(!is_valid_channel_name("a/b"));
        assert!(!is_valid_channel_name("caf\u{e9}"));
    }

    /// Case: a generated prefix has two words from the lists. Fixture: one
    /// call to `random_prefix`.
    #[test]
    fn prefix_is_two_kebab_words() {
        let p = random_prefix();
        let parts: Vec<_> = p.split('-').collect();
        assert_eq!(parts.len(), 2, "{p}");
        assert!(ADJECTIVES.contains(&parts[0]));
        assert!(NOUNS.contains(&parts[1]));
    }

    /// Case: accepted and rejected roles. Fixture: literal strings, including
    /// uppercase, leading and doubled hyphens, an empty role and `human`.
    #[test]
    fn role_pattern() {
        assert!(is_valid_role("backend"));
        assert!(is_valid_role("ui-tests-2"));
        assert!(!is_valid_role("Backend"));
        assert!(!is_valid_role("-x"));
        assert!(!is_valid_role("x--y"));
        assert!(!is_valid_role(""));
        assert!(!is_valid_role("human"));
    }
}
