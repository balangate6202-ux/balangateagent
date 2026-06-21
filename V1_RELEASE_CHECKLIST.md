# V1 Security Core Release Checklist

All items verified by `cargo test` (28 passing) and `cargo fmt --check` (clean) on 2026-06-21.

- [x] Path policy validates every declared path parameter against an authorized workspace.
      (`evaluate_invocation` checks `path`/`src`/`dest`/`cwd`/`output`; covered by
      `path_escape_is_denied_before_policy_evaluation`,
      `declared_destination_path_cannot_escape_workspace`.)
- [x] Nonexistent targets use lexical normalization; execution-layer TOCTOU controls are
      documented. (`lexical_join` + `nonexistent_nested_target_inside_workspace_is_allowed`;
      see `SECURITY_EXECUTION_NOTES.md`.)
- [x] Classification upgrades emit audit events.
      (`reclassify_with_audit` + `classification_upgrade_emits_an_audit_event`.)
- [x] L3 actions cannot be downgraded by capability or session authority.
      (`external_side_effect_remains_l3_even_if_capability_claims_read_only`.)
- [x] Empty-parent derivation fails closed to `Restricted`.
      (`parentless_derived_data_fails_closed_to_restricted`.)
- [x] Multi-hop derivation preserves maximum classification and lineage.
      (`multi_hop_derivation_preserves_highest_classification_and_lineage`.)
- [x] Path adversarial tests cover absolute, UNC, encoded, and symlink cases.
      (`absolute_path_is_denied_without_an_authorized_workspace_context`, `unc_path_is_denied`,
      `encoded_parent_marker_is_treated_as_literal_filename_not_path_escape`,
      `symlinked_parent_outside_workspace_is_denied`.)
- [x] Recovery rejects pending side effects and lifecycle regression tests pass.
      (`resume_after_reconcile` + `suspended_task_requires_reconciliation_before_resuming`,
      `transition` lifecycle tests.)
- [x] `cargo fmt --check` and complete security-core tests pass.

## Not yet built (post-V1)

The security core is policy/logic only. The following are required before any tool can
actually touch the filesystem or network, and are explicitly out of V1 scope:

- Native execution layer that binds path validation and use to the same filesystem object
  (TOCTOU-safe), per `SECURITY_EXECUTION_NOTES.md`.
- `model-gateway` crate wiring the validated native tool-calling loop (proven in the
  Phase 0 benchmark: 100% tool-call parse rate, gate PASS) into this workspace.
- `n8n-client`, `search-provider`, `secret-store`, and the WPF/IPC surface from the design.
