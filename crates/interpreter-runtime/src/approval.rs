//! Approval authority — sign / verify / gate (contract A5).
//!
//! Approval is a signed *receipt* over an exact [`ApprovalSubject`] — there is NO
//! token and no hash-as-credential anywhere in this path. The trusted UI presents
//! the subject; a human signs an [`ApprovalReceipt`] (keyed-blake3 MAC + `key_id`
//! for rotation). At resume the runtime loads the persisted subject and calls
//! [`gate_admits`] = signature-valid ∧ `Approved` ∧ FULL subject equality ∧ not
//! expired. Any arg-value / grant / policy / generation change yields a different
//! subject and therefore invalidates a prior signed approval.

use chrono::Utc;

use interpreter_protocol::approval::{ApprovalDecision, ApprovalReceipt, ApprovalSubject};
use interpreter_protocol::hash::{canonical_hash, CanonicalizationError};
use interpreter_protocol::invocation::ExecutorIdentity;

/// The signature algorithm tag stamped on every receipt (keyed blake3 MAC).
pub const APPROVAL_SIGNATURE_ALGORITHM: &str = "blake3-keyed";

/// Holds the MAC key and its rotation id. The key never leaves this struct.
pub struct ApprovalAuthority {
    key_id: String,
    key: [u8; 32],
}

/// `= canonical_hash(ExecutorIdentity)` — the value bound into
/// [`ApprovalSubject::executor_fingerprint`]. Tool/Model/SubAgent share one
/// protocol so a single helper covers every executor kind.
pub fn executor_fingerprint(
    executor: &ExecutorIdentity,
) -> Result<String, CanonicalizationError> {
    canonical_hash(executor)
}

impl ApprovalAuthority {
    /// Build an authority from a rotation `key_id` and a 32-byte MAC key.
    pub fn new(key_id: impl Into<String>, key: [u8; 32]) -> Self {
        ApprovalAuthority {
            key_id: key_id.into(),
            key,
        }
    }

    /// The rotation id stamped onto receipts (used by `verify` to reject a receipt
    /// signed under a different key).
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Compute the keyed-blake3 MAC (lowercase hex) over the canonical hash of
    /// `(subject_hash, decision, approver, approved_at_rfc3339)`. The MAC binds the
    /// exact subject (via its canonical hash), the decision, the approver, and the
    /// approval timestamp; the `key_id` selects the key on the verify side.
    fn mac(
        &self,
        subject: &ApprovalSubject,
        decision: ApprovalDecision,
        approver: &str,
        approved_at_rfc3339: &str,
    ) -> Result<String, CanonicalizationError> {
        let subject_hash = canonical_hash(subject)?;
        let payload = canonical_hash(&(subject_hash, decision, approver, approved_at_rfc3339))?;
        let tag = blake3::keyed_hash(&self.key, payload.as_bytes());
        Ok(tag.to_hex().to_string())
    }

    /// Sign an approval decision over `subject`, producing a receipt. `approved_at`
    /// is stamped at call time (UTC).
    pub fn sign(
        &self,
        subject: ApprovalSubject,
        decision: ApprovalDecision,
        approver: &str,
    ) -> Result<ApprovalReceipt, CanonicalizationError> {
        let approved_at = Utc::now();
        let approved_at_rfc3339 = approved_at.to_rfc3339();
        let signature = self.mac(&subject, decision, approver, &approved_at_rfc3339)?;
        let approval_id = canonical_hash(&(&subject, approver, approved_at_rfc3339))?;
        Ok(ApprovalReceipt {
            approval_id,
            subject,
            decision,
            approver_id: approver.to_string(),
            approved_at,
            signature,
            signature_algorithm: APPROVAL_SIGNATURE_ALGORITHM.to_string(),
            key_id: self.key_id.clone(),
        })
    }

    /// Verify a receipt's signature. Rejects (returns `false`) if the `key_id` does
    /// not match this authority, the algorithm is not `blake3-keyed`, or the
    /// recomputed MAC does not match (constant-time comparison). A canonicalization
    /// error also fails verification (cannot recompute the MAC ⇒ untrusted).
    pub fn verify(&self, receipt: &ApprovalReceipt) -> bool {
        if receipt.key_id != self.key_id {
            return false;
        }
        if receipt.signature_algorithm != APPROVAL_SIGNATURE_ALGORITHM {
            return false;
        }
        let expected = match self.mac(
            &receipt.subject,
            receipt.decision,
            &receipt.approver_id,
            &receipt.approved_at.to_rfc3339(),
        ) {
            Ok(mac) => mac,
            Err(_) => return false,
        };
        constant_time_eq(expected.as_bytes(), receipt.signature.as_bytes())
    }
}

/// Constant-time byte comparison (length-independent short-circuit only on the
/// length itself, which is not secret here). Avoids a timing oracle on the MAC.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (l, r) in left.iter().zip(right.iter()) {
        diff |= l ^ r;
    }
    diff == 0
}

/// Gate (contract A5; NO token): a receipt admits the current invocation iff its
/// signature verifies under `auth`, the decision is `Approved`, the receipt's
/// subject is FULLY equal to `current_subject` (every field — executor
/// fingerprint, args-value/idempotency/grant/policy hashes, generation, run/
/// revision/node, expiry), and the subject has not expired (`expires_at > now`).
pub fn gate_admits(
    auth: &ApprovalAuthority,
    receipt: &ApprovalReceipt,
    current_subject: &ApprovalSubject,
) -> bool {
    auth.verify(receipt)
        && receipt.decision == ApprovalDecision::Approved
        && receipt.subject == *current_subject
        && current_subject.expires_at > Utc::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    const KEY: [u8; 32] = [7u8; 32];

    fn authority() -> ApprovalAuthority {
        ApprovalAuthority::new("key-1", KEY)
    }

    fn subject() -> ApprovalSubject {
        ApprovalSubject {
            run_id: "run-1".into(),
            graph_revision: 2,
            node_id: "node-1".into(),
            invocation_generation: 0,
            executor_fingerprint: "ef-abc".into(),
            normalized_args_hash: "args-100".into(),
            idempotency_key_hash: Some("idem-1".into()),
            capability_grant_hash: "grant-1".into(),
            policy_hash: "policy-1".into(),
            // Far in the future so the gate's expiry check passes by default.
            expires_at: Utc::now() + Duration::hours(1),
        }
    }

    // ---- 5.2 sign / verify ----

    #[test]
    fn signed_receipt_verifies() {
        let auth = authority();
        let receipt = auth
            .sign(subject(), ApprovalDecision::Approved, "alice")
            .unwrap();
        assert!(auth.verify(&receipt));
        assert_eq!(receipt.signature_algorithm, "blake3-keyed");
        assert_eq!(receipt.key_id, "key-1");
    }

    #[test]
    fn tampering_subject_field_fails_verify() {
        let auth = authority();
        let mut receipt = auth
            .sign(subject(), ApprovalDecision::Approved, "alice")
            .unwrap();
        // Tamper ANY subject field — the MAC no longer matches.
        receipt.subject.normalized_args_hash = "args-999".into();
        assert!(!auth.verify(&receipt));
    }

    #[test]
    fn wrong_key_fails_verify() {
        let signer = ApprovalAuthority::new("key-1", [1u8; 32]);
        let receipt = signer
            .sign(subject(), ApprovalDecision::Approved, "alice")
            .unwrap();
        // Same key_id, different key bytes → MAC mismatch.
        let other = ApprovalAuthority::new("key-1", [2u8; 32]);
        assert!(!other.verify(&receipt));
    }

    #[test]
    fn wrong_key_id_fails_verify() {
        let auth = authority();
        let mut receipt = auth
            .sign(subject(), ApprovalDecision::Approved, "alice")
            .unwrap();
        receipt.key_id = "key-2".into();
        assert!(!auth.verify(&receipt));
    }

    #[test]
    fn wrong_algorithm_fails_verify() {
        let auth = authority();
        let mut receipt = auth
            .sign(subject(), ApprovalDecision::Approved, "alice")
            .unwrap();
        receipt.signature_algorithm = "hmac-sha256".into();
        assert!(!auth.verify(&receipt));
    }

    // ---- 5.3 gate_admits (NO token) ----

    #[test]
    fn genuine_approved_matching_unexpired_admits() {
        let auth = authority();
        let subj = subject();
        let receipt = auth
            .sign(subj.clone(), ApprovalDecision::Approved, "alice")
            .unwrap();
        assert!(gate_admits(&auth, &receipt, &subj));
    }

    #[test]
    fn denied_receipt_does_not_admit() {
        let auth = authority();
        let subj = subject();
        let receipt = auth
            .sign(subj.clone(), ApprovalDecision::Denied, "alice")
            .unwrap();
        assert!(!gate_admits(&auth, &receipt, &subj));
    }

    #[test]
    fn expired_subject_does_not_admit() {
        let auth = authority();
        let mut subj = subject();
        subj.expires_at = Utc::now() - Duration::seconds(1);
        let receipt = auth
            .sign(subj.clone(), ApprovalDecision::Approved, "alice")
            .unwrap();
        // Signature is valid and decision Approved, but the subject is expired.
        assert!(auth.verify(&receipt));
        assert!(!gate_admits(&auth, &receipt, &subj));
    }

    #[test]
    fn different_normalized_args_hash_does_not_admit() {
        let auth = authority();
        let approved_subject = subject();
        let receipt = auth
            .sign(approved_subject.clone(), ApprovalDecision::Approved, "alice")
            .unwrap();
        // The arg VALUE changed since approval → different normalized_args_hash.
        let mut current = approved_subject;
        current.normalized_args_hash = "args-CHANGED".into();
        assert!(!gate_admits(&auth, &receipt, &current));
    }

    #[test]
    fn different_capability_grant_hash_does_not_admit() {
        let auth = authority();
        let approved_subject = subject();
        let receipt = auth
            .sign(approved_subject.clone(), ApprovalDecision::Approved, "alice")
            .unwrap();
        let mut current = approved_subject;
        current.capability_grant_hash = "grant-CHANGED".into();
        assert!(!gate_admits(&auth, &receipt, &current));
    }

    #[test]
    fn different_invocation_generation_does_not_admit() {
        let auth = authority();
        let approved_subject = subject();
        let receipt = auth
            .sign(approved_subject.clone(), ApprovalDecision::Approved, "alice")
            .unwrap();
        let mut current = approved_subject;
        current.invocation_generation += 1;
        assert!(!gate_admits(&auth, &receipt, &current));
    }

    #[test]
    fn executor_fingerprint_hashes_identity() {
        let identity = ExecutorIdentity::Tool {
            id: "market.quote".into(),
            version: "1.0.0".into(),
        };
        let fingerprint = executor_fingerprint(&identity).unwrap();
        assert_eq!(fingerprint, canonical_hash(&identity).unwrap());
        assert_eq!(fingerprint.len(), 64);
    }
}
