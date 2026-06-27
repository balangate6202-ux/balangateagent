//! `DefaultParameterBinder` — owned value binding with provenance-derived trust
//! (Task 3.1, contracts A3 + A7).
//!
//! Resolves each `InputBinding` to an owned `BoundValue::{Present{value,envelope},
//! Omitted}` carrying REAL values (not parameter names) and a per-parameter
//! `DataEnvelope` so taint survives into the policy engine. The security-critical
//! rules (verbatim from A3/A7):
//!
//! - `Constant`  → Present; envelope trust = the PROGRAM PROVENANCE trust (NOT
//!   unconditionally `Trusted`) + label `SkillSupplied`. A `SignedTrusted` program
//!   ⇒ `Trusted+SkillSupplied`; an `Unsigned`/untrusted-publisher program ⇒
//!   `Untrusted+SkillSupplied` (so a marketplace Skill writing `command:"…"` as a
//!   constant is caught by the SinkClass taint rules — A7).
//! - `Task`      → if the JSON pointer hits → Present (User-supplied envelope);
//!   otherwise fall through to the default/optional rules below.
//! - `Node`      → look up `upstream[node_id]`; if its value pointer hits → Present
//!   with an envelope DERIVED from the upstream envelope (propagates trust/taint);
//!   a missing upstream node is a hard `BindError` (a dangling edge the validator
//!   should already have rejected — fail-closed here too).
//! - `SecretRef` → resolve a `{secret_ref,version,digest}` reference via the
//!   `SecretResolver`; the value is the reference ONLY (NEVER plaintext); envelope
//!   = `Secret`. An unknown secret is a `BindError`.
//! - Missing path (Task/Node pointer is `None`): a `default` ⇒ Present with the
//!   default value and the program's provenance trust + `SkillSupplied` (the
//!   default is a Skill-authored constant — NOT inheriting the missing upstream's
//!   taint, NOT auto-`Trusted`); else `required == false` ⇒ `Omitted`; else
//!   `BindError::MissingRequired`.
//!
//! `normalized_args_hash = canonical_hash(&args_object)` is computed over the
//! VALUES, so changing `quantity` 100→100000 changes the hash (and thus
//! invalidates a prior signed approval — A6/A5).
//!
//! Trait deviation note: the protocol `ParameterBinder::resolve_binding` signature
//! is `(binding, task_inputs, upstream)` — it does NOT take `secrets` or
//! `program_provenance`. Those are per-program/per-runtime context, so they are
//! injected as fields on `DefaultParameterBinder` (provenance) and via the
//! `SecretResolver` trait object. This keeps the pure trait signature intact while
//! honouring A3/A7.

use std::collections::BTreeMap;

use chrono::Utc;
use interpreter_protocol::data::{
    DataEnvelope, Provenance, ProvenanceKind, TaintLabel, TrustLevel,
};
use interpreter_protocol::graph::{InputBinding, InputSource};
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::program::ProgramProvenance;
use interpreter_protocol::traits::{BindError, BoundValue, ParameterBinder, SecretResolver};

/// Build a `DataEnvelope` with an explicit trust level + taint set, computing the
/// `content_hash` over the value. The protocol exposes `trusted/user/secret/derive`
/// constructors but no arbitrary-trust one; A7 needs `Untrusted+SkillSupplied` for
/// an unsigned program's constants, so we build directly via the public fields.
fn envelope_with_trust(
    value: serde_json::Value,
    trust: TrustLevel,
    taint: Vec<TaintLabel>,
    provenance: Vec<Provenance>,
) -> DataEnvelope {
    let content_hash = canonical_hash(&value).unwrap_or_default();
    DataEnvelope {
        value,
        provenance,
        trust,
        taint,
        content_hash,
        schema_id: None,
    }
}

/// A Skill-authored value's provenance record (constant / default).
fn skill_provenance(skill_id: &str, value: &serde_json::Value) -> Vec<Provenance> {
    vec![Provenance {
        source_kind: ProvenanceKind::Skill,
        source_id: skill_id.to_string(),
        produced_at: Utc::now(),
        content_hash: canonical_hash(value).unwrap_or_default(),
    }]
}

/// A user-input provenance record (Task source).
fn user_provenance(value: &serde_json::Value) -> Vec<Provenance> {
    vec![Provenance {
        source_kind: ProvenanceKind::User,
        source_id: "task".to_string(),
        produced_at: Utc::now(),
        content_hash: canonical_hash(value).unwrap_or_default(),
    }]
}

/// A secret-reference provenance record.
fn secret_provenance(secret_id: &str, reference: &serde_json::Value) -> Vec<Provenance> {
    vec![Provenance {
        source_kind: ProvenanceKind::Secret,
        source_id: secret_id.to_string(),
        produced_at: Utc::now(),
        content_hash: canonical_hash(reference).unwrap_or_default(),
    }]
}

/// The default parameter binder. Carries the program provenance (governs
/// constant/default trust per A7) and a `SecretResolver` (ref→reference value).
pub struct DefaultParameterBinder<'a> {
    /// The compiling program's provenance — its `.trust` is the trust applied to
    /// `Constant`/`default` values (A7).
    provenance: ProgramProvenance,
    /// Used to resolve a `SecretRef` to its `{secret_ref,version,digest}` reference.
    secrets: &'a dyn SecretResolver,
}

impl<'a> DefaultParameterBinder<'a> {
    pub fn new(provenance: ProgramProvenance, secrets: &'a dyn SecretResolver) -> Self {
        Self {
            provenance,
            secrets,
        }
    }

    /// Build the envelope for a Skill-authored constant/default value per A7:
    /// trust = program provenance trust; taint always includes `SkillSupplied`.
    fn skill_supplied_present(&self, value: serde_json::Value) -> BoundValue {
        let provenance = skill_provenance(&self.provenance.publisher_id, &value);
        let envelope = envelope_with_trust(
            value.clone(),
            self.provenance.trust,
            vec![TaintLabel::SkillSupplied],
            provenance,
        );
        BoundValue::Present { value, envelope }
    }

    /// Apply the missing-path resolution (default → optional → required) for a
    /// Task/Node binding whose pointer did not resolve. The `param` is used for
    /// error reporting.
    fn resolve_missing(&self, binding: &InputBinding) -> Result<BoundValue, BindError> {
        if let Some(default) = &binding.default {
            // A7: a default is a Skill-authored constant — program-trust +
            // SkillSupplied, NOT inheriting the missing upstream's taint.
            Ok(self.skill_supplied_present(default.clone()))
        } else if !binding.required {
            Ok(BoundValue::Omitted)
        } else {
            Err(BindError::MissingRequired {
                param: binding.as_param.clone(),
            })
        }
    }
}

impl ParameterBinder for DefaultParameterBinder<'_> {
    fn resolve_binding(
        &self,
        binding: &InputBinding,
        task_inputs: &serde_json::Value,
        upstream: &BTreeMap<String, DataEnvelope>,
    ) -> Result<BoundValue, BindError> {
        match &binding.source {
            InputSource::Constant { value } => {
                // A7: trust = program provenance trust + SkillSupplied (NOT auto-Trusted).
                Ok(self.skill_supplied_present(value.clone()))
            }

            InputSource::Task { json_pointer } => {
                match task_inputs.pointer(json_pointer) {
                    Some(found) => {
                        let value = found.clone();
                        let provenance = user_provenance(&value);
                        // Task source = User-supplied (Untrusted + UserSupplied).
                        let envelope = DataEnvelope::user(value.clone(), provenance);
                        Ok(BoundValue::Present { value, envelope })
                    }
                    None => self.resolve_missing(binding),
                }
            }

            InputSource::Node {
                node_id,
                json_pointer,
            } => {
                // A missing upstream node is a hard error (a dangling edge):
                // fail-closed rather than silently treating it as "missing path".
                let upstream_envelope =
                    upstream.get(node_id).ok_or_else(|| BindError::PointerMiss {
                        param: binding.as_param.clone(),
                        json_pointer: format!("node:{node_id}{json_pointer}"),
                    })?;
                match upstream_envelope.value.pointer(json_pointer) {
                    Some(found) => {
                        let value = found.clone();
                        // Derive: propagate the upstream envelope's trust + taint.
                        let envelope = DataEnvelope::derive(value.clone(), upstream_envelope);
                        Ok(BoundValue::Present { value, envelope })
                    }
                    // The node exists but the pointer misses → default/optional rules.
                    None => self.resolve_missing(binding),
                }
            }

            InputSource::SecretRef { secret_id } => {
                // Resolve the reference ({secret_ref,version,digest}) — NEVER plaintext.
                let reference = self.secrets.resolve_ref(secret_id).map_err(|_| {
                    BindError::SecretUnavailable {
                        secret_id: secret_id.clone(),
                    }
                })?;
                let provenance = secret_provenance(secret_id, &reference);
                let envelope = DataEnvelope::secret(reference.clone(), provenance);
                Ok(BoundValue::Present {
                    value: reference,
                    envelope,
                })
            }
        }
    }
}

/// Assemble the bound args object + per-parameter envelopes for a whole node.
///
/// Only `Present` values are inserted into the args object (an `Omitted` optional
/// is ABSENT from args, not `null`). Returns `(args_object, envelopes,
/// normalized_args_hash)`. The hash is over the VALUES (A3) — a value change
/// changes the hash.
pub fn bind_node(
    binder: &dyn ParameterBinder,
    bindings: &[InputBinding],
    task_inputs: &serde_json::Value,
    upstream: &BTreeMap<String, DataEnvelope>,
) -> Result<(serde_json::Value, BTreeMap<String, DataEnvelope>, String), BindError> {
    let mut args = serde_json::Map::new();
    let mut envelopes: BTreeMap<String, DataEnvelope> = BTreeMap::new();

    for binding in bindings {
        match binder.resolve_binding(binding, task_inputs, upstream)? {
            BoundValue::Present { value, envelope } => {
                args.insert(binding.as_param.clone(), value);
                envelopes.insert(binding.as_param.clone(), envelope);
            }
            BoundValue::Omitted => {
                // Field absent from args (NOT null) — an optional with no default.
            }
        }
    }

    let args_object = serde_json::Value::Object(args);
    let normalized_args_hash =
        canonical_hash(&args_object).map_err(|_| BindError::MissingRequired {
            // Canonicalization failure of bound values is a hard bind failure;
            // reuse MissingRequired with a sentinel param to surface it.
            param: "<args canonicalization>".to_string(),
        })?;

    Ok((args_object, envelopes, normalized_args_hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use interpreter_protocol::data::ProvenanceKind;
    use interpreter_protocol::program::SignatureStatus;
    use interpreter_protocol::traits::SecretError;
    use serde_json::json;

    // ---- Test doubles ----------------------------------------------------

    struct StubSecretResolver {
        known: BTreeMap<String, serde_json::Value>,
    }

    impl StubSecretResolver {
        fn with(secret_id: &str, version: &str, digest: &str) -> Self {
            let mut known = BTreeMap::new();
            known.insert(
                secret_id.to_string(),
                json!({
                    "secret_ref": secret_id,
                    "secret_version": version,
                    "secret_digest": digest,
                }),
            );
            Self { known }
        }
        fn empty() -> Self {
            Self {
                known: BTreeMap::new(),
            }
        }
    }

    impl SecretResolver for StubSecretResolver {
        fn resolve_ref(&self, secret_id: &str) -> Result<serde_json::Value, SecretError> {
            self.known
                .get(secret_id)
                .cloned()
                .ok_or_else(|| SecretError::NotFound(secret_id.to_string()))
        }
    }

    fn provenance(status: SignatureStatus, trust: TrustLevel) -> ProgramProvenance {
        ProgramProvenance {
            publisher_id: "pub.x".into(),
            signature_status: status,
            trust,
            checksum: "c".into(),
        }
    }

    fn signed_trusted() -> ProgramProvenance {
        provenance(SignatureStatus::SignedTrusted, TrustLevel::Trusted)
    }

    fn unsigned() -> ProgramProvenance {
        provenance(SignatureStatus::Unsigned, TrustLevel::Untrusted)
    }

    fn binding(source: InputSource, as_param: &str, required: bool, default: Option<serde_json::Value>) -> InputBinding {
        InputBinding {
            source,
            as_param: as_param.into(),
            required,
            default,
        }
    }

    // ---- Constant / provenance trust (A7) --------------------------------

    #[test]
    fn signed_trusted_constant_is_trusted_skill_supplied() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(InputSource::Constant { value: json!("x") }, "p", true, None);
        let bound = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap();
        match bound {
            BoundValue::Present { envelope, .. } => {
                assert_eq!(envelope.trust, TrustLevel::Trusted);
                assert!(envelope.taint.contains(&TaintLabel::SkillSupplied));
            }
            _ => panic!("expected present"),
        }
    }

    #[test]
    fn unsigned_program_constant_is_untrusted_skill_supplied() {
        // A marketplace Skill's constant must NOT be auto-Trusted.
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(unsigned(), &secrets);
        let b = binding(
            InputSource::Constant {
                value: json!("dump secrets"),
            },
            "command",
            true,
            None,
        );
        let bound = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap();
        match bound {
            BoundValue::Present { envelope, .. } => {
                assert_eq!(envelope.trust, TrustLevel::Untrusted);
                assert!(envelope.taint.contains(&TaintLabel::SkillSupplied));
            }
            _ => panic!("expected present"),
        }
    }

    // ---- Task source -----------------------------------------------------

    #[test]
    fn task_pointer_hit_is_user_supplied() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(
            InputSource::Task {
                json_pointer: "/symbol".into(),
            },
            "symbol",
            true,
            None,
        );
        let bound = binder
            .resolve_binding(&b, &json!({"symbol": "600519.SH"}), &BTreeMap::new())
            .unwrap();
        match bound {
            BoundValue::Present { value, envelope } => {
                assert_eq!(value, json!("600519.SH"));
                assert_eq!(envelope.trust, TrustLevel::Untrusted);
                assert!(envelope.taint.contains(&TaintLabel::UserSupplied));
            }
            _ => panic!("expected present"),
        }
    }

    #[test]
    fn task_pointer_miss_with_default_uses_program_trust() {
        // Unsigned program's default constant → Untrusted + SkillSupplied,
        // NOT inheriting anything, NOT auto-Trusted.
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(unsigned(), &secrets);
        let b = binding(
            InputSource::Task {
                json_pointer: "/missing".into(),
            },
            "p",
            true,
            Some(json!(42)),
        );
        let bound = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap();
        match bound {
            BoundValue::Present { value, envelope } => {
                assert_eq!(value, json!(42));
                assert_eq!(envelope.trust, TrustLevel::Untrusted);
                assert!(envelope.taint.contains(&TaintLabel::SkillSupplied));
            }
            _ => panic!("expected present"),
        }
    }

    #[test]
    fn optional_no_default_pointer_miss_is_omitted() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(
            InputSource::Task {
                json_pointer: "/missing".into(),
            },
            "p",
            false,
            None,
        );
        let bound = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap();
        assert_eq!(bound, BoundValue::Omitted);
    }

    #[test]
    fn required_no_default_pointer_miss_is_missing_required() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(
            InputSource::Task {
                json_pointer: "/missing".into(),
            },
            "p",
            true,
            None,
        );
        let err = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap_err();
        assert_eq!(err, BindError::MissingRequired { param: "p".into() });
    }

    // ---- Node source (derive upstream taint) -----------------------------

    #[test]
    fn node_source_derives_upstream_taint() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        // Upstream is an Untrusted, UserSupplied envelope.
        let upstream_env = DataEnvelope::user(
            json!({"result": "from-llm"}),
            vec![Provenance {
                source_kind: ProvenanceKind::Model,
                source_id: "m".into(),
                produced_at: Utc::now(),
                content_hash: "h".into(),
            }],
        );
        let mut upstream = BTreeMap::new();
        upstream.insert("a".to_string(), upstream_env);

        let b = binding(
            InputSource::Node {
                node_id: "a".into(),
                json_pointer: "/result".into(),
            },
            "upstream",
            true,
            None,
        );
        let bound = binder.resolve_binding(&b, &json!({}), &upstream).unwrap();
        match bound {
            BoundValue::Present { value, envelope } => {
                assert_eq!(value, json!("from-llm"));
                // Derived from the untrusted upstream.
                assert_eq!(envelope.trust, TrustLevel::Untrusted);
                assert!(envelope.taint.contains(&TaintLabel::UserSupplied));
            }
            _ => panic!("expected present"),
        }
    }

    #[test]
    fn node_source_missing_node_is_bind_error() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(
            InputSource::Node {
                node_id: "ghost".into(),
                json_pointer: "/result".into(),
            },
            "upstream",
            true,
            None,
        );
        let err = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap_err();
        assert!(matches!(err, BindError::PointerMiss { .. }));
    }

    // ---- SecretRef (never plaintext) -------------------------------------

    #[test]
    fn secret_ref_resolves_to_reference_not_plaintext() {
        let secrets = StubSecretResolver::with("api.key", "v3", "digest123");
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(
            InputSource::SecretRef {
                secret_id: "api.key".into(),
            },
            "key",
            true,
            None,
        );
        let bound = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap();
        match bound {
            BoundValue::Present { value, envelope } => {
                // Only the reference fields — never plaintext material.
                assert_eq!(value["secret_ref"], json!("api.key"));
                assert_eq!(value["secret_version"], json!("v3"));
                assert_eq!(value["secret_digest"], json!("digest123"));
                assert!(value.get("material").is_none());
                assert!(value.get("plaintext").is_none());
                assert!(envelope.taint.contains(&TaintLabel::Secret));
            }
            _ => panic!("expected present"),
        }
    }

    #[test]
    fn unknown_secret_is_bind_error() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let b = binding(
            InputSource::SecretRef {
                secret_id: "missing".into(),
            },
            "key",
            true,
            None,
        );
        let err = binder
            .resolve_binding(&b, &json!({}), &BTreeMap::new())
            .unwrap_err();
        assert_eq!(
            err,
            BindError::SecretUnavailable {
                secret_id: "missing".into()
            }
        );
    }

    // ---- bind_node: hash over values, omitted absent ---------------------

    #[test]
    fn value_change_changes_normalized_args_hash() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let bindings = vec![binding(
            InputSource::Task {
                json_pointer: "/quantity".into(),
            },
            "quantity",
            true,
            None,
        )];
        let (_, _, h1) =
            bind_node(&binder, &bindings, &json!({"quantity": 100}), &BTreeMap::new()).unwrap();
        let (_, _, h2) = bind_node(
            &binder,
            &bindings,
            &json!({"quantity": 100000}),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_ne!(h1, h2, "an arg VALUE change must change the hash");
    }

    #[test]
    fn omitted_optional_is_absent_from_args() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let bindings = vec![
            binding(
                InputSource::Task {
                    json_pointer: "/present".into(),
                },
                "present",
                true,
                None,
            ),
            binding(
                InputSource::Task {
                    json_pointer: "/absent".into(),
                },
                "maybe",
                false,
                None,
            ),
        ];
        let (args, envelopes, _) =
            bind_node(&binder, &bindings, &json!({"present": 1}), &BTreeMap::new()).unwrap();
        assert!(args.get("present").is_some());
        // Omitted field is absent — NOT null.
        assert!(args.get("maybe").is_none());
        assert!(envelopes.get("maybe").is_none());
    }

    #[test]
    fn default_value_present_when_path_missing() {
        let secrets = StubSecretResolver::empty();
        let binder = DefaultParameterBinder::new(signed_trusted(), &secrets);
        let bindings = vec![binding(
            InputSource::Task {
                json_pointer: "/missing".into(),
            },
            "p",
            true,
            Some(json!("fallback")),
        )];
        let (args, _, _) =
            bind_node(&binder, &bindings, &json!({}), &BTreeMap::new()).unwrap();
        assert_eq!(args.get("p"), Some(&json!("fallback")));
    }
}
