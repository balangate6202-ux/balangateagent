//! Secret indirection for provider and local-service credentials. Per the design
//! spec, secrets are referenced by identifier from configuration and resolved late at
//! the trust boundary; the secret value is never placed in prompts, n8n parameters,
//! source control, or rendered logs.
//!
//! `SecretString` enforces the "never logged" property at the type level: its `Debug`
//! is redacted and it has no `Display` or serde impl, so it cannot accidentally end up
//! in a formatted string. Call `expose()` only where the value is actually sent.
//!
//! The bundled stores are `EnvSecretStore` (resolve an id from an environment
//! variable) and `MapSecretStore` (in-memory, for tests). A Windows DPAPI /
//! Credential Manager store implements the same `SecretStore` trait and is the
//! production backend; it is the remaining platform-specific piece.

use std::collections::HashMap;
use std::fmt;

/// An identifier for a secret. The id itself is not sensitive and may appear in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretRef(String);

impl SecretRef {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
    pub fn id(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretRef({})", self.0)
    }
}

/// A secret value whose `Debug` is redacted and which has no `Display`/serde impl, so
/// it cannot leak through formatting. Read the value only via `expose()`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    /// Reveal the secret. Call only at the boundary where it is transmitted.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(***)")
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SecretError {
    #[error("secret {0:?} is not available")]
    NotFound(String),
    #[error("failed to decrypt secret {0:?}")]
    DecryptFailed(String),
}

#[cfg(windows)]
pub mod dpapi;

/// Resolves a `SecretRef` to its value at the point of use.
pub trait SecretStore {
    fn resolve(&self, secret: &SecretRef) -> Result<SecretString, SecretError>;
}

/// Resolves each secret id from the environment variable of the same name.
pub struct EnvSecretStore;

impl SecretStore for EnvSecretStore {
    fn resolve(&self, secret: &SecretRef) -> Result<SecretString, SecretError> {
        std::env::var(secret.id())
            .map(SecretString::new)
            .map_err(|_| SecretError::NotFound(secret.id().to_owned()))
    }
}

/// An in-memory store, primarily for tests and fixtures.
#[derive(Default)]
pub struct MapSecretStore {
    secrets: HashMap<String, String>,
}

impl MapSecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, id: impl Into<String>, value: impl Into<String>) -> Self {
        self.secrets.insert(id.into(), value.into());
        self
    }
}

impl SecretStore for MapSecretStore {
    fn resolve(&self, secret: &SecretRef) -> Result<SecretString, SecretError> {
        self.secrets
            .get(secret.id())
            .map(SecretString::new)
            .ok_or_else(|| SecretError::NotFound(secret.id().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_debug_is_redacted_but_value_is_exposable() {
        let secret = SecretString::new("sk-live-123");
        assert_eq!(format!("{secret:?}"), "SecretString(***)");
        assert_eq!(secret.expose(), "sk-live-123");
    }

    #[test]
    fn secret_ref_debug_shows_the_non_secret_id() {
        assert_eq!(
            format!("{:?}", SecretRef::new("OPENAI_API_KEY")),
            "SecretRef(OPENAI_API_KEY)"
        );
    }

    #[test]
    fn map_store_resolves_and_reports_missing() {
        let store = MapSecretStore::new().with("OPENAI_API_KEY", "sk-1");
        assert_eq!(
            store
                .resolve(&SecretRef::new("OPENAI_API_KEY"))
                .unwrap()
                .expose(),
            "sk-1"
        );
        assert_eq!(
            store.resolve(&SecretRef::new("MISSING")),
            Err(SecretError::NotFound("MISSING".into()))
        );
    }

    #[test]
    fn env_store_resolves_from_the_environment() {
        // SAFETY: single-threaded test setting a process-unique variable.
        unsafe { std::env::set_var("SECRET_STORE_TEST_KEY", "from-env") };
        let resolved = EnvSecretStore
            .resolve(&SecretRef::new("SECRET_STORE_TEST_KEY"))
            .unwrap();
        assert_eq!(resolved.expose(), "from-env");
        unsafe { std::env::remove_var("SECRET_STORE_TEST_KEY") };
    }
}
