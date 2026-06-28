# SP-INT — Wire SP-A Spine into agent-host (single authority)

> **For agentic workers:** REQUIRED SUB-SKILL: superpowers:subagent-driven-development. Steps use `- [ ]`. This plan is the single authority for the integration; boundaries B1–B10 are non-negotiable contracts (user-reviewed 2026-06-28).

**Goal:** Let the real `agent-host` (local Llama model + fs/shell tool registry) drive a Skill through the **SP-A Spine**, with real backends. Two phases:
- **Phase A (this plan):** a shared `SpineService` + host-backed ToolHost/ModelHost/catalog + CLI subcommands (`interpret`/`resume`/`status`/`trace`) + 2 E2E samples. This is a **host-level real-backend integration test** — NOT yet "the normal Agent runs via Spine."
- **Phase B (follow-up, NOT this plan):** IPC `HostRequest::RunSkill`/`ResumeRun` call the SAME `SpineService` from the normal `AgentSession`/IPC path. Only after B does the normal Agent actually go through Spine. **No double control loop** — AgentSession must NOT execute a plan and then have Spine execute it again; skill execution is delegated to SpineService, period.

**Tech:** existing `agent-runtime` (LlamaProvider, CompositeExecutor, ToolRegistry, Config), `interpreter-protocol`/`interpreter-runtime` (the Spine), serde_json, tokio. Model selection: integration-core adapters → **opus**; CLI skeleton + samples → **sonnet**.

**Confirmed API facts (verify, don't assume):** the tool executor returns only `Result<Value, String>` (success or error — NO effect-state) → ambiguous write failures map to `Unknown` (B9). `LlamaProvider` has no native JSON-Schema constraint → generate → validate → SchemaViolation → budgeted retry (B8). `ToolSpec.capability: Option<ConnectorCapability>{declared_read_only, has_external_side_effect}` informs SideEffect mapping but is NOT trusted to mean "reversible" (B4).

---

## Architecture (B1)

`main.rs` only selects run mode (serve | interpret | resume | status | trace). All wiring lives in a `SpineService` shared by the CLI now and IPC later:

```
crates/agent-host/src/
├── main.rs            # arg parse → serve (existing) | spine::cli::run(...)
└── spine/
    ├── mod.rs
    ├── service.rs     # SpineService { interpreter: Spine, store: Arc<dyn RunStore> } + start_skill/resume/status/trace
    ├── catalog.rs     # SpineToolMetadata + six-scope ResolutionContext builder + ExecutorCatalog impl
    ├── tool_host.rs   # host-backed ToolHost over CompositeExecutor (conservative EffectState)
    ├── model_host.rs  # host-backed ModelHost over LlamaProvider (real identity + schema-validate-retry + health check)
    └── cli.rs         # interpret/resume/status/trace subcommands
```
`SpineService::{start_skill(skill, task)->QuiescentRunStatus, resume(run_id, ExternalEvent)->QuiescentRunStatus, status(run_id)->RunSnapshot}` — the one seam both CLI and future IPC call.

## Boundaries (contracts — each must hold)

- **B1 SpineService extracted** — no Spine wiring in main.rs; CLI and future IPC share `SpineService`.
- **B2 Two phases; no double loop** — Phase A = CLI only. Phase B (deferred) adds IPC `RunSkill`/`ResumeRun` → same service. AgentSession delegates skill execution to SpineService; it never re-executes the plan itself.
- **B3 Six scopes constructed SEPARATELY** (not all = registry):
  - `system_tools` = host compile-time/system-config allowed set
  - `tenant_tools` = system_tools (single-machine)
  - `user_tools` = `agent.toml` allowed_tools (find/add the field; if absent, document default = system_tools and add a TODO)
  - `skill_tools` = the SkillProgram's declared tool set
  - `delegated_tools` = ALL when no parent agent; else DelegationGrant
  - `environment_tools` = tools actually available on this platform/workspace now
  - effective = system ∩ tenant ∩ user ∩ skill ∩ delegation ∩ environment. **Models get the same six-scope treatment** (not "local model exists ⇒ authorized").
- **B4 SideEffect mapping is conservative:**
  - `list_files`/`read_file`/`search_text` → `ReadOnly`, sink `FilePath`(read), resource `file:{path}` SharedRead (or `workspace:{root}` for list/search).
  - `apply_patch` → **`Irreversible`** unless a reliable pre-op snapshot / reverse-patch / transactional workspace exists (the current CompositeExecutor has none) → so `Irreversible`; sink `FilePath`; resource `file:{path}` ExclusiveWrite; `approval_floor = RequireApproval`. (Do NOT mark Reversible just because git can usually revert.)
  - `run_shell` → `Irreversible`, sink `ShellCommand`, resource `workspace:{root}` ExclusiveWrite, `approval_floor = RequireApproval`, **excluded from the demo samples by default**.
- **B5 Catalog carries security metadata** — not just function_name:
  ```rust
  pub struct SpineToolMetadata {
      pub tool_id: String, pub version: String,
      pub side_effect: SideEffectClass, pub sink_classes: Vec<SinkClass>,
      pub resource_claims: Vec<ResourceClaimTemplate>, pub approval_floor: PolicyDecision,
      pub supports_status_query: bool, pub compensation_ref: Option<String>,
  }
  ```
  The catalog/ExecutorCatalog feeds these into the resolver/policy so SP-A sees REAL security semantics (else ToolHost is real but the security is faked).
- **B6 CLI completeness** — `interpret` alone is insufficient. Provide `resume --run-id <id> --approval <json>`, `status --run-id <id>`, `trace --run-id <id>`. Approving a suspended run MUST go through `resume` loading the SAME persisted PreparedInvocation — NOT re-running `interpret` (which would recompile / bump generation). NO default auto-approve; only an explicit `--unsafe-auto-approve-for-test` gated to a test/dev config.
- **B7 Two samples** (separate, not one complex):
  - `read_summary`: `read_file` → Semantic structured summary → `Completed` (no side effect). Validates fs ToolHost + ModelHost + DAG binding + DataEnvelope + JSON Schema + trace + clean completion.
  - `read_patch_apply`: `read_file` → Semantic produces a **strict structured patch** `{ "path": "...", "patch": "*** Begin Patch\n..." }` (NOT free text) → `apply_patch` (Irreversible → approval) → `WaitingForHuman` → `resume` → `Completed`. The Semantic output_schema enforces the {path,patch} shape.
- **B8 ModelHost real identity + schema discipline** — `ExecutorIdentity::Model` carries provider/model/endpoint+params hash/system-prompt hash, all read from `agent.toml` (NO hardcoded endpoint/port). Local API has no native JSON-Schema constraint → generate → local schema validate → on invalid `SchemaViolation` → budgeted retry. Don't assume schema satisfied just because the local model was called.
- **B9 ToolHost conservative EffectState** — executor returns only Ok/Err:
  - pre-call determinable failure → `None`; read-only tool failure → `None`;
  - `apply_patch` clear success → `Committed`; `apply_patch` IO error mid-op (can't tell if partially written) → `Unknown`;
  - `run_shell` start-then-timeout/lost/unknown → `Unknown`.
  - When the executor can't disambiguate a write failure → `Unknown` (never fake `None` + auto-retry).
- **B10 Health check, not hardcoding** — adapters build without the model running; at run time: read agent.toml → parse model endpoint → call health/models → clear error + stop if unavailable. Real Semantic E2E of course needs the local model up; the wiring does not block on it.

---

## Tasks

| # | Task | Model | Boundaries |
|---|---|---|---|
| INT-1 | `spine/catalog.rs`: `SpineToolMetadata` + map agent-host ToolRegistry → metadata (B4/B5 mapping table) + build six-scope `ResolutionContext` (B3) from system/agent.toml/skill/env + `ExecutorCatalog` impl over it | opus | B3/B4/B5 |
| INT-2 | `spine/tool_host.rs`: host-backed `ToolHost` routing `PreparedInvocation`→`CompositeExecutor.execute(tool,action,args)`; conservative `EffectState` (B9); `materialize_exact` no-op (no secrets in samples) | opus | B9 |
| INT-3 | `spine/model_host.rs`: host-backed `ModelHost` over `LlamaProvider`; real `ExecutorIdentity::Model` from agent.toml (B8); health check (B10); generate→validate→retry | opus | B8/B10 |
| INT-4 | `spine/service.rs`: `SpineService` composing compiler+validators+SqliteRunStore+executor(tool+model)+evaluator+recovery+RecoveryRunner+Spine; `start_skill`/`resume`/`status` | opus | B1/B2 |
| INT-5 | `spine/cli.rs` + `main.rs`: subcommand dispatch `interpret`/`resume`/`status`/`trace`; no auto-approve except gated `--unsafe-auto-approve-for-test`; health check before run | sonnet | B6/B10 |
| INT-6 | two sample skills + E2E: `read_summary`→Completed; `read_patch_apply`→WaitingForHuman→resume→Completed (strict {path,patch} schema) | sonnet | B7 |
| (B) | **DEFERRED:** IPC `HostRequest::RunSkill`/`ResumeRun` → SpineService (no double loop) | — | B2 |

**Acceptance (host-level integration test):** `cargo run -p agent-host -- interpret --skill examples/read_summary.skill.json --task ...` → `Completed` against the real local model + real fs tools; `read_patch_apply` → `WaitingForHuman`, then `agent-host resume --run-id <id> --approval <json>` loads the persisted PreparedInvocation and finishes `Completed`; `status`/`trace` show the run. Every commit `cargo check`-clean; workspace `cargo test` stays green. The USER runs these and confirms (post-merge real-task verification).
