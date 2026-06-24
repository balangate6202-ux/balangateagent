# desktop-agent — Architecture & Implementation Status

A snapshot of what the local-first desktop code agent is, what is built, and what
remains. Authoritative as of commit `447b859`. The README is the day-to-day entry
point; this document is the whole-system view: the security model, the crate/feature
map, the per-pack security property each module enforces, and the test matrix.

> **State: the backend is feature-complete.** Every capability pack and the security
> base are implemented, security-property-tested, and green. The only remaining item is
> the Phase D collaboration *UI* (§5) — its backend (live cascade propagation) is done.

> One sentence: **the model is only a planner with no execution rights; a small Rust
> security kernel adjudicates every file, process, network, and workflow action, fails
> closed on every ambiguity, and treats anything that is not a human in chat as
> untrusted data.**

---

## 1. The non-negotiable security model

These are invariants, not features — every module is built to preserve them. They are
listed first because they are the reason the architecture looks the way it does.

| # | Invariant | Where it is enforced |
| --- | --- | --- |
| I1 | The model never executes. It emits a tool call; the kernel decides. | `dispatch` → `agent_core::evaluate_invocation` |
| I2 | Fail closed. Unknown capability, bad args, ambiguous classification → deny or escalate, never allow. | `evaluate_invocation` (None → L3); routing; `validate_post` |
| I3 | Only a human in chat is a trusted instruction source. Every tool result and every agent-to-agent message is framed untrusted. | `injection_guard::frame_untrusted`, `UntrustedMessage` (type-level) |
| I4 | Secrets never enter prompts, logs, n8n params, or source control. | `secret-store` indirection, `egress_guard` outbound scan, DPAPI backend |
| I5 | Completion is proven by audit evidence, never by the model's word. | `CompletionEvidence`, `StepEvidence` (evidence-gated `complete`) |
| I6 | Delegation can only narrow authority, never create it. | `delegation` grant algebra (monotonic narrowing + ≥1 strict shrink) |
| I7 | Side effects are not replayed across a restart. | `executed_call_ids` anti-replay + checkpoint round-trip |
| I8 | One trusted boundary. The UI is in-process (Tauri), not a separate privileged process. | `agent-ui` (single process, frontend has no system access) |

The data-classification lattice (`Public < Internal < Confidential < Restricted`) is
monotonic with lineage: classification can rise but never silently fall, which is what
makes I3/I4 hold across message forwarding and cloud routing.

---

## 2. Crate & feature map

```
crates/
├─ agent-core      security policy core — classification lattice + lineage, path policy,
│                  risk-based tool policy, model routing, task state machine   (~440 LOC)
├─ secret-store    SecretRef / SecretString indirection + Windows DPAPI backend (~350 LOC)
├─ n8n-client      workflow trigger/status client, versioned local contracts   (~330 LOC)
├─ agent-runtime   the runtime kernel + capability packs (feature-gated)       (~7000 LOC)
├─ agent-host      headless host: config → tools → IPC socket                  (~150 LOC)
└─ agent-ui        Tauri desktop shell (excluded from workspace; build on demand) (~220 LOC)
```

Capability packs — **one core base always compiled, packs enabled by cargo feature**:

| Layer | Feature | Modules |
| --- | --- | --- |
| Core base | always | model gateway, dispatch/policy gate, agent session, composite executor, prompt fragments, skills, MCP, egress guard, injection guard, routing, IPC + transports, checkpoint, config |
| Code Pack | `code-pack` (default) | `executor` (read + TOCTOU-safe `apply_patch`), `shell`, `git_changeset` |
| Desktop & Office | `desktop-office-pack` | `search` (web), `n8n_executor` (pulls in `n8n-client`) |
| Autonomy | `autonomy-pack` | `autonomy` — validated DAG + tiered retry + per-step checkpoint |
| Collaboration | `collaboration-pack` | `delegation` (grant algebra + cascade + runtime gate + live status propagation) + `collaboration` (untrusted messages, work-circle posts) |

`cargo build -p agent-runtime --no-default-features` compiles the base alone.

---

## 3. What is built, by pack — and the property each piece enforces

### Core base
- **Model gateway** — native OpenAI tool-calling (`tools` field + `tool_calls`), local
  (`LlamaProvider`) and cloud (`CloudProvider`) adapters behind one `Model` trait.
- **Policy-gated dispatch** — maps a native tool call to `ToolInvocation`, runs
  `evaluate_invocation`; Allow → execute, Deny/unknown/bad-args → reason fed back,
  RequireApproval → `ApprovalCard`, nothing runs until a human approves. *(I1, I2)*
- **L0–L3 ladder** — L1 read-only, **L2 local write (preview-gated)**, L3 external side
  effect / escalation. L2-vs-L3 split is explicit. *(I2)*
- **Classification routing + egress** — sensitive data is local-only; first cloud send
  per task needs an `EgressCard`; outbound payloads scanned for secrets. *(I4)*
- **Injection interception** — every tool result framed as untrusted context. *(I3)*
- **Completion evidence** — `AgentOutcome` carries audit-derived executed actions. *(I5)*
- **Checkpoint + anti-replay** — session serializes to JSON; `executed_call_ids` make a
  repeated/restored call a no-op. *(I7)*
- **IPC** — length-delimited JSON `ClientRequest`/`ServerEvent` frames over a
  stream-generic `serve` loop. Transports: **localhost socket** (`serve_tcp_once`),
  **Windows named pipe** (`serve_pipe_once`, no TCP port exposed), in-memory (tests).
- **Token streaming** — the model gateway streams assistant text (real server-side SSE
  in the network adapters; chunked for the scripted model) into a `TokenSink`; the serve
  loop forwards each fragment as a `ServerEvent::Token` while the turn is still running,
  ahead of the terminal `Result`.
- **Skills / prompt fragments** — checksum-verified skill manifests grant a tool subset,
  gated at dispatch; versioned prompt fragments with protected core fragments.
- **MCP (Phase A)** — two real transports speak JSON-RPC 2.0 (initialize handshake,
  `tools/list`, `tools/call`): `StdioMcpTransport` over child stdio and
  `HttpMcpTransport` over Streamable HTTP (plain JSON or SSE `data:` frames). Capability
  comes from a **local** catalog, never the server's self-report; args are egress-scanned
  and gated. *(I2, I4)*

### Code Pack
- **Workspace executor** — read + `apply_patch` write that is **TOCTOU-safe**
  (reparse-point rejection, single handle bind).
- **Shell** — approval-gated, risk-ranked, deadline, cwd-confined. On timeout the whole
  **process tree** is killed via a Windows kill-on-close Job Object (so detached
  grandchildren die too), not just the direct child.
- **Git change-set** — base revision, diff, discard, compare.

### Desktop & Office Pack
- **Web search** — Tavily + fallback, egress-scanned, citation-formatted.
- **n8n executor** — workflow as a policy-gated async tool; contract-validated client;
  secrets never placed in workflow parameters. *(I4)*

### Autonomy Pack
- **Task decomposition** — `TaskPlan`: validated DAG (non-empty, unique ids, deps exist,
  acyclic via Kahn), tiered per-step retry (`max_attempts`), **evidence-gated completion**
  (a step that executed nothing observable cannot be marked Done). *(I5)*
- **Runtime driving** — `SessionStepRunner` runs each step as a fresh `AgentSession`;
  completion is taken from the session's own execution evidence.
- **Per-step checkpoint** — `run_checkpointed` persists the plan after every transition;
  on restart, deserialize and re-run — Done steps are skipped, so the plan resumes where
  it stopped, and side effects inside a step are not replayed. *(I7)*

### Collaboration Pack
- **Delegation grant algebra** — a child grant is `≤` parent on every dimension
  (workspace roots, classification ceiling, tool set, budget, expiry) **and strictly
  narrower on at least one**; depth ≤ 3, fan-out ≤ 8, acyclic DAG; issuing a grant is
  itself approval-gated and fails closed near L3. *(I6, I2)*
- **Cascade** — parent **suspend** suspends children but does not cancel in-flight work
  (recoverable); parent **terminate** cancels in-flight and is non-replayable; **resume**
  does not auto-resume children (each reconciles independently); revoke takes immediate
  effect; terminated budget is reclaimed to the parent.
- **Runtime gate** — a session `under_delegation` is restricted to the grant's tool set,
  consumes its tool-call budget, and is denied when the grant is not active.
- **Live cascade propagation** — a context built via `context_for` shares a live status
  cell (`Arc<AtomicU8>`) with the kernel; a suspend/terminate/revoke lands on an in-flight
  session at its next delegated call (read before each `authorize`), no polling. Decode is
  fail-closed (unknown byte → `Terminated`). `from_grant` remains a stale snapshot by
  design — the live path is why it exists. *(I6)*
- **Untrusted messages** — `UntrustedMessage` is untrusted *by type*: no trusted
  constructor, no method that yields a tool call; the only consumption path frames the
  body as untrusted context. Forwarding keeps classification monotonic non-decreasing and
  appends to a traceable lineage. *(I3)*
- **Work-circle posts** — `validate_post` requires audience clearance ≥ the highest bound
  data classification; fails closed to `Restricted` when bound data is unresolved. *(I2, I4)*

### Secret store
- `SecretString`/`SecretRef` indirection (redacted on debug); env / in-memory backends;
  **Windows DPAPI** backend via raw crypt32 FFI (`CryptProtectData`/`CryptUnprotectData`),
  verified on a real machine. *(I4)*

### UI / host
- **Tauri** single-process WebView in the same process as the kernel — one trusted
  boundary, no permission split. Frontend has no system access; it only invokes
  `start_task`/`approve`/`deny`/`cancel` and renders `server-event` payloads (DOM
  text nodes only, no `innerHTML`). *(I8, I3)*
- **agent-host** — headless: TOML config → model + fs/shell tools through the gate →
  IPC socket. Verified end-to-end against a live Qwen model.

---

## 4. Test matrix

**181 tests across 22 binaries, all green** with `--all-features`; `cargo fmt --check`
clean. `agent-core` alone carries 32 tests on the policy core.

| Surface | Representative coverage |
| --- | --- |
| Policy gate | allow/deny/approval per risk tier; unknown capability → escalate; classification lattice + lineage |
| Dispatch & session | native tool-call loop, audit trail, resumable approval mid-turn |
| Write executor | TOCTOU: reparse-point rejection, single handle bind |
| Egress / injection | outbound secret block; inbound results framed untrusted |
| Checkpoint | JSON round-trip; repeated call id runs once; restored side effect not replayed |
| Autonomy | DAG validation/cycle reject; tiered retry; evidence-gated completion; **checkpointed restart skips Done steps** |
| Delegation | monotonic narrowing; depth/fan-out caps; cascade suspend/terminate/resume; budget cap + reclaim; non-granted tool denied in live session; **kernel suspend mid-session denies the next call (live cell); snapshot stays stale by design** |
| Collaboration | multi-hop classification non-decreasing + lineage; untrusted consumption path; post leak rejection |
| MCP | local-catalog capability; secret-bearing args blocked; SSE/JSON body parser; **real stdio + HTTP JSON-RPC handshake/list/call against spawned stubs** |
| IPC | framed status→result over duplex, real localhost socket, **real Windows named pipe** |
| Streaming | SSE delta accumulator (content + tool-call reassembly); **final answer streamed as `Token` events before `Result`** end-to-end through serve |
| Shell isolation | deadline timeout; **process-tree kill via Job Object** (detached grandchild killed; positive-control proves the marker mechanism) |
| Secret store | redaction; DPAPI protect/unprotect round-trip |

End-to-end: `examples/live_smoke.rs` runs the full stack against a live Qwen server — the
model lists and reads files through the policy gate and answers correctly with a complete
audit trail.

---

## 5. Remaining work toward a shippable v1

- **Collaboration UI (Phase D)** — the delegation/cascade *views*. The backend half (live
  cascade propagation to active session contexts) is done; what remains is the Tauri UI to
  visualize the grant tree and drive suspend/terminate/resume.
- **Shell hardening (further)** — the Job Object kills the tree on timeout; CPU/memory
  resource caps via the same job's limit flags are a later addition. A Unix process-group
  equivalent (`setsid` + kill-process-group) is the cross-platform counterpart.

---

## 6. Verify

```sh
cargo test                          # base + Code Pack (default features)
cargo test --all-features           # every pack — 181 tests, 22 binaries, all green
cargo fmt --check                   # formatting gate (clean)
cargo build -p agent-runtime --no-default-features   # the security base alone
cargo run -p agent-runtime --example live_smoke      # full stack vs a local model on :1234
```

Every capability is backed by a test that asserts its **security property**, not just its
happy path: a denied call never reaches an executor, a restored side effect never re-runs,
a suspended grant denies the next call, a timed-out shell leaves no surviving grandchild.

## 7. Provenance

Built against `docs/superpowers/specs/2026-06-20-local-rust-code-agent-design.md` (+ the
MCP/skills and multi-agent-collaboration specs). The crate layout is coarser than the
spec (transport lives in `agent-runtime`, not a separate `agent-api`); `secret-store` is
split out per the spec. Patterns were studied from superpowers (verification discipline →
evidence-per-step), AutoGPT, and Dify — **experience and patterns only, no code reuse**.

The final hardening pass that completed the backend (newest first):

| Commit | Milestone |
| --- | --- |
| `447b859` | Live delegation cascade propagation to in-flight sessions |
| `82d5110` | Shell process-tree kill on timeout (Windows Job Object) |
| `8d60526` | Token streaming end-to-end (gateway SSE → `Token` events) |
| `770e0c9` | MCP Streamable-HTTP transport (JSON + SSE) |
| `b23cc73` | Windows named-pipe IPC transport |
| `33f962a` | Per-step plan checkpoint (restart-safe autonomy) |
| `3c38707` | Real stdio MCP transport (JSON-RPC 2.0) |
