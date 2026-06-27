//! Data envelopes, trust, taint and provenance — spec §2.2, plan §A3/§A7.
//!
//! Every value flowing between nodes is wrapped in a `DataEnvelope` carrying its
//! trust level, taint labels and provenance, so information-flow rules survive
//! across the whole graph. Trust merge is monotone: any untrusted input forces
//! the result untrusted; taint unions. Constructor helpers (`trusted/user/secret/
//! derive`) are used by the binder (plan §A3) and `merge_trust` by downstream
//! envelope composition.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::hash::canonical_hash;

/// Coarse trust level. Merge is monotone toward `Untrusted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustLevel {
    Trusted,
    Untrusted,
}

/// Taint labels — a controlled enum (not free strings) so tools can handle
/// information flow uniformly. Plan §A7 adds `SkillSupplied`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TaintLabel {
    UntrustedText,
    PromptInjectionSuspected,
    Sensitive,
    PersonallyIdentifiable,
    Secret,
    ExternalNetwork,
    UserSupplied,
    /// Value originates from a Skill program (constant/default). Combined with
    /// program provenance trust per plan §A7 — a marketplace Skill's constants
    /// are NOT auto-trusted.
    SkillSupplied,
}

/// What kind of actor produced a value (for taint merge + audit traceability).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProvenanceKind {
    Tool,
    Model,
    SubAgent,
    User,
    Skill,
    Secret,
}

/// A single provenance record — who produced a value and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub source_kind: ProvenanceKind,
    pub source_id: String,
    pub produced_at: DateTime<Utc>,
    pub content_hash: String,
}

/// A value wrapped with trust/taint/provenance so the information-flow chain is
/// never broken.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataEnvelope {
    pub value: serde_json::Value,
    /// May combine several upstreams → `Vec`.
    pub provenance: Vec<Provenance>,
    pub trust: TrustLevel,
    pub taint: Vec<TaintLabel>,
    pub content_hash: String,
    pub schema_id: Option<String>,
}

impl DataEnvelope {
    /// Internal constructor that computes `content_hash` over the value.
    fn build(
        value: serde_json::Value,
        provenance: Vec<Provenance>,
        trust: TrustLevel,
        taint: Vec<TaintLabel>,
    ) -> Self {
        // Fall back to a stable empty-string hash sentinel if the value somehow
        // cannot be canonicalized (e.g. embedded float); callers pass
        // integer/string/decimal-object values per the canonical-JSON contract.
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

    /// A trusted value (e.g. a `SignedTrusted` program constant). Caller supplies
    /// the taint labels (typically `SkillSupplied`).
    pub fn trusted(
        value: serde_json::Value,
        provenance: Vec<Provenance>,
        taint: Vec<TaintLabel>,
    ) -> Self {
        DataEnvelope::build(value, provenance, TrustLevel::Trusted, taint)
    }

    /// A user-supplied value — `Untrusted + UserSupplied` (Task source, plan §A3).
    pub fn user(value: serde_json::Value, provenance: Vec<Provenance>) -> Self {
        DataEnvelope::build(
            value,
            provenance,
            TrustLevel::Untrusted,
            vec![TaintLabel::UserSupplied],
        )
    }

    /// A secret reference value `{secret_ref, version, digest}` — never plaintext.
    /// Carries the `Secret` taint and `Untrusted` (a reference, not a vetted value).
    pub fn secret(value: serde_json::Value, provenance: Vec<Provenance>) -> Self {
        DataEnvelope::build(
            value,
            provenance,
            TrustLevel::Untrusted,
            vec![TaintLabel::Secret],
        )
    }

    /// Derive a new envelope from an upstream node's envelope, replacing the value
    /// but inheriting the upstream trust + taint (plan §A3: `Node` source derives
    /// trust from the upstream envelope).
    pub fn derive(value: serde_json::Value, upstream: &DataEnvelope) -> Self {
        DataEnvelope::build(
            value,
            upstream.provenance.clone(),
            upstream.trust,
            upstream.taint.clone(),
        )
    }

    /// Monotone trust + taint merge across two envelopes: any `Untrusted` input
    /// makes the result `Untrusted`; taint is the (deduplicated) union. Used when
    /// composing several upstream envelopes into one output.
    pub fn merge_trust(&self, other: &DataEnvelope) -> (TrustLevel, Vec<TaintLabel>) {
        let trust = merge_trust(self.trust, other.trust);
        let mut taint = self.taint.clone();
        for label in &other.taint {
            if !taint.contains(label) {
                taint.push(*label);
            }
        }
        (trust, taint)
    }
}

/// Monotone trust merge: `Untrusted` dominates.
pub fn merge_trust(a: TrustLevel, b: TrustLevel) -> TrustLevel {
    match (a, b) {
        (TrustLevel::Trusted, TrustLevel::Trusted) => TrustLevel::Trusted,
        _ => TrustLevel::Untrusted,
    }
}

/// Per-parameter execution context for a node. Inputs are keyed by parameter so
/// taint can be localised to a specific argument (not "the whole envelope from
/// some source is untrusted").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCtx {
    pub inputs: BTreeMap<String, DataEnvelope>,
    /// Schema-retry error fed back to the model for correction.
    pub last_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prov(kind: ProvenanceKind, id: &str) -> Provenance {
        Provenance {
            source_kind: kind,
            source_id: id.into(),
            produced_at: Utc::now(),
            content_hash: "h".into(),
        }
    }

    #[test]
    fn any_untrusted_makes_untrusted() {
        let trusted = DataEnvelope::trusted(json!(1), vec![prov(ProvenanceKind::Skill, "s")], vec![]);
        let untrusted = DataEnvelope::user(json!(2), vec![prov(ProvenanceKind::User, "u")]);
        let (trust, _) = trusted.merge_trust(&untrusted);
        assert_eq!(trust, TrustLevel::Untrusted);
        // symmetric
        let (trust2, _) = untrusted.merge_trust(&trusted);
        assert_eq!(trust2, TrustLevel::Untrusted);
    }

    #[test]
    fn both_trusted_stays_trusted() {
        let a = DataEnvelope::trusted(json!(1), vec![], vec![TaintLabel::SkillSupplied]);
        let b = DataEnvelope::trusted(json!(2), vec![], vec![]);
        let (trust, _) = a.merge_trust(&b);
        assert_eq!(trust, TrustLevel::Trusted);
    }

    #[test]
    fn taint_unions_without_duplicates() {
        let a = DataEnvelope::trusted(
            json!(1),
            vec![],
            vec![TaintLabel::SkillSupplied, TaintLabel::Sensitive],
        );
        let b = DataEnvelope::trusted(
            json!(2),
            vec![],
            vec![TaintLabel::Sensitive, TaintLabel::ExternalNetwork],
        );
        let (_, taint) = a.merge_trust(&b);
        assert_eq!(taint.len(), 3);
        assert!(taint.contains(&TaintLabel::SkillSupplied));
        assert!(taint.contains(&TaintLabel::Sensitive));
        assert!(taint.contains(&TaintLabel::ExternalNetwork));
    }

    #[test]
    fn derive_inherits_upstream_trust_and_taint() {
        let upstream = DataEnvelope::user(json!("raw"), vec![prov(ProvenanceKind::User, "u")]);
        let derived = DataEnvelope::derive(json!("processed"), &upstream);
        assert_eq!(derived.trust, TrustLevel::Untrusted);
        assert_eq!(derived.taint, vec![TaintLabel::UserSupplied]);
    }

    #[test]
    fn envelope_round_trip_and_content_hash_set() {
        let env = DataEnvelope::user(json!({"x": 1}), vec![prov(ProvenanceKind::User, "u")]);
        assert_eq!(env.content_hash.len(), 64);
        let text = serde_json::to_string(&env).unwrap();
        let back: DataEnvelope = serde_json::from_str(&text).unwrap();
        assert_eq!(env, back);
    }
}
