/// Local credentials a mail client uses to reach the gateway.
///
/// These are **not** the account password or the mailbox token: just a secret
/// the user configures in Rusty Teams. The gateway checks them, then sends
/// through the app's own token.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Credentials {
            username: username.into(),
            password: password.into(),
        }
    }

    /// Whether a client's `username`/`password` match. The comparison does not
    /// short-circuit on content (only on length), so it does not leak where the
    /// first difference is.
    pub fn matches(&self, username: &str, password: &str) -> bool {
        // `&` (not `&&`) so both comparisons always run.
        constant_time_eq(self.username.as_bytes(), username.as_bytes())
            & constant_time_eq(self.password.as_bytes(), password.as_bytes())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::Credentials;

    #[test]
    fn matches_only_the_exact_pair() {
        let creds = Credentials::new("user", "s3cret");
        assert!(creds.matches("user", "s3cret"));
        assert!(!creds.matches("user", "wrong"));
        assert!(!creds.matches("other", "s3cret"));
        assert!(!creds.matches("user", "s3cre")); // different length
        assert!(!creds.matches("", ""));
    }
}
