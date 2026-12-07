//! Credentials only their end gives away: the `@` after a URL's user info, or
//! the last part of a JWT. A bounded scan can stop before that end.

use url::form_urlencoded;

const JWT_OPENING: &str = "eyJ";
const AUTHORITY_END: [char; 4] = ['/', '\\', '?', '#'];

/// Whether `word`, cut off at its end, may open such a credential. The URL pass
/// also reads the decoded values of a URL's fields, so those are checked too.
pub(crate) fn may_open_credential(word: &str) -> bool {
    word.contains(JWT_OPENING)
        || opens_authority(word)
        || form_urlencoded::parse(word.as_bytes())
            .any(|(name, value)| opens_authority(&name) || opens_authority(&value))
}

/// Whether nothing after the last `:` and its slashes ends a URL's authority,
/// so an `@` further on could still make it user info.
fn opens_authority(text: &str) -> bool {
    text.rsplit_once(':').is_some_and(|(_, rest)| {
        let authority = rest.trim_start_matches(&AUTHORITY_END[..2]);
        !authority.contains(&AUTHORITY_END[..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_word_may_open_a_credential_until_its_authority_ends() {
        let open = [
            "https://user:secret",
            "https://secret",
            "custom://user:secret",
            r"https:\\user:secret",
            "https:user:secret",
            "https://a.test/?next=https%3A%2F%2Fuser:secret",
            "https://a.test/?next=https://secret",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIi",
        ];
        for word in open {
            assert!(may_open_credential(word), "{}", word);
        }
        let closed = [
            "kkkkkkkk",
            "elicitation/create",
            "https://a.test/a/long/path",
            "https://a.test?query",
            "https://a.test#fragment",
        ];
        for word in closed {
            assert!(!may_open_credential(word), "{}", word);
        }
    }
}
