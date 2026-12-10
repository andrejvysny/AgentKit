//! Names the host writes into the owner's repository (ADR 0050 §5,
//! "Keeping the host base alive"): host-derived, never guest-supplied.

use super::error::GitFlowError;

/// A session id usable as one ref component: `[a-z0-9-]{1,64}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionName(String);

impl SessionName {
    /// `text` when it is 1 to 64 of `a-z`, `0-9` and `-`.
    pub fn parse(text: &str) -> Result<Self, GitFlowError> {
        let ok = (1..=64).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok {
            return Err(GitFlowError::GitFailed {
                command: "session",
                detail: "a session name is 1 to 64 of a-z, 0-9 and -".to_owned(),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `refs/agentkit/sessions/<session>/base`, the pin of the session's
    /// current host base.
    pub fn base_ref(&self) -> String {
        format!("refs/agentkit/sessions/{}/base", self.0)
    }

    /// `refs/heads/agentkit/<session>/<n>`, an accepted branch result.
    pub fn branch_ref(&self, n: u32) -> String {
        format!("refs/heads/agentkit/{}/{n}", self.0)
    }
}

/// The file-name segment of an operation id: the id itself when it is 1 to
/// 128 of `A-Z a-z 0-9 _ -`, else the SHA-256 of it. Only this closed
/// alphabet is put into guest shell text or host paths.
pub fn operation_segment(operation_id: &str) -> String {
    let plain = (1..=128).contains(&operation_id.len())
        && operation_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if plain {
        operation_id.to_owned()
    } else {
        agentkit_kernel::sha256_hex(operation_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_name_is_one_ref_component() {
        assert!(SessionName::parse("s-1").is_ok());
        assert!(SessionName::parse(&"a".repeat(64)).is_ok());
        for bad in ["", "A", "a/b", "a.b", "..", "a b", "ä", &"a".repeat(65)] {
            assert!(SessionName::parse(bad).is_err(), "{bad:?}");
        }
        let name = SessionName::parse("s-1").unwrap();
        assert_eq!(name.base_ref(), "refs/agentkit/sessions/s-1/base");
        assert_eq!(name.branch_ref(3), "refs/heads/agentkit/s-1/3");
    }

    #[test]
    fn an_operation_segment_has_a_closed_alphabet() {
        assert_eq!(operation_segment("export_1-a"), "export_1-a");
        let hashed = operation_segment("export:abc");
        assert_eq!(hashed.len(), 64);
        assert!(hashed.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(operation_segment(""), agentkit_kernel::sha256_hex(""));
    }
}
