# desktop-agent

A local-first desktop code agent. A local model (Qwen via llama.cpp / LM Studio)
drives a tool-calling loop; every tool call is gated by a security policy core before
it can touch the filesystem, the network, or a workflow. Cloud models and n8n
workflows are opt-in and approval-gated. The design favours a small, auditable Rust
core with a thin UI on top.

For the whole-system view — the security invariants, the per-pack security properties,
and the full test matrix — see [`ARCHITECTURE_STATUS.md`](ARCHITECTURE_STATUS.md).

## Workspace layout

```
crates/
├─ agent-core      security policy core: classification lattice + lineage, path
│                  policy, risk-based tool policy, model routing, task state machine
├─ secret-store    SecretRef / SecretString indirection (redacted; DPAPI backend TBD)
├─ n8n-client      workflow trigger/status client with versioned local contracts
├─ agent-runtime   the runtime kernel + capability packs (feature-gated, below)
├─ agent-host      headless host: config → tools → IPC socket
└─ agent-ui        Tauri desktop shell (excluded from the workspace; build on demand)
```

### Capability packs (one core base + packs, compiled on demand)

`agent-runtime` is organised as the architecture prescribes — a core kernel always
compiled, plus capability packs enabled by cargo features:

| Layer | Cargo feature | Modules |
| --- | --- | --- |
| Core base | always | model gateway, dispatch/policy gate, agent session, composite executor, prompt fragments, skills, MCP, egress guard, routing, IPC, config |
| Code Pack | `code-pack` (default) | `executor` (read + TOCTOU-safe `apply_patch`), `shell`, `git_changeset` |
| Desktop & Office Pack | `desktop-office-pack` | `search` (web), `n8n_executor` |
| Autonomy Pack | `autonomy-pack` | `autonomy` — task decomposition (validated DAG + tiered retry + per-step checkpoint); checkpoint/anti-replay is in the base |
| Collaboration Pack | `collaboration-pack` | `delegation` (grant algebra + cascade + runtime gate) + `collaboration` (untrusted messages, work-circle posts) |

`cargo build -p agent-runtime --no-default-features` compiles the base alone; the
`desktop-office-pack` pulls in `n8n-client` only when enabled.

## Status

| Capability | State |
| --- | --- |
| Security policy core (`agent-core`) | ✅ complete, 31 tests |
| Native tool-calling model gateway (local + cloud adapters) | ✅ |
| Policy-gated agent loop, audit trail | ✅ |
| Read executor (TOCTOU-aware) | ✅ |
| Write executor `apply_patch` (TOCTOU-safe, reparse-point rejecting) | ✅ |
| Resumable approval (grant/deny, mid-turn) | ✅ |
| Classification-based routing + cloud egress approval | ✅ |
| Content-level egress secret scanning (outbound payloads) | ✅ |
| Inbound prompt-injection interception (tool results framed untrusted) | ✅ |
| Objective completion evidence (audit-derived, not the model's word) | ✅ |
| L0–L3 ladder: L1 read / L2 local-write preview / L3 external·escalation | ✅ |
| Secret-store indirection + Windows DPAPI backend | ✅ |
| Checkpoint persistence + restart anti-replay (executed-call set) | ✅ |
| Per-step plan checkpoint (`run_checkpointed`); restart resumes, skips done steps | ✅ |
| Git change-set (base revision, diff, discard, compare) | ✅ |
| Web search tool (Tavily + fallback, egress-scanned, citations) | ✅ |
| Shell tool (approval-gated, risk-ranked, deadline + cwd confinement) | ✅ |
| Composite executor (route fs/web/shell/n8n/MCP in one session) | ✅ |
| MCP read-only tools (Phase A: capability from local catalog, gated) | ✅ |
| Prompt fragment system (versioned, core fragments protected) | ✅ |
| Skills (manifest checksum, tool-subset grants, gated at dispatch) | ✅ |
| TOML configuration (endpoints/policy/MCP/search as config) | ✅ |
| Headless host binary (config → tools → IPC socket) | ✅ |
| n8n workflow client (contract-validated, transport-abstracted) | ✅ |
| IPC protocol + length-delimited JSON codec | ✅ |
| IPC transport binding (localhost socket + generic streams) | ✅ |
| Windows named-pipe transport (`serve_pipe_once`, no TCP port exposed) | ✅ |
| Async `ToolExecutor`; n8n as a policy-gated async tool | ✅ |
| Tauri desktop UI (three-column; in-process commands/events) | ✅ builds & launches |

> Phase alignment: built against `docs/superpowers/specs/2026-06-20-local-rust-code-agent-design.md`.
> The IPC transport was implemented ahead of the spec's Phase 2 ADR (named pipe vs
> localhost socket); it is stream-generic so the ADR can still choose the binding.
> Crate layout is coarser than the spec (transport lives in `agent-runtime`, not a
> separate `agent-api`); `secret-store` is split out per the spec.

Verified end to end: `examples/live_smoke.rs` runs the full stack against a live Qwen
server — the model lists and reads files through the policy gate and answers correctly
with a complete audit trail.

## How the security gate works

The model can never reach a tool executor for a call the policy denies:

1. The model emits a native OpenAI tool call.
2. `dispatch` maps it to an `agent_core::ToolInvocation` and runs `evaluate_invocation`.
3. **Allow** → execute and feed the result back. **Deny / unknown / bad args** → feed
   the reason back so the model can adapt. **RequireApproval** (writes, external side
   effects, unknown capability) → return an `ApprovalCard`; nothing executes until a
   human calls `approve`.
4. Cloud routing is separate: sensitive data is local-only, and the first cloud send
   for a task requires an `EgressCard` approval naming the provider, model, and data
   categories.

`SECURITY_EXECUTION_NOTES.md` records the execution-layer TOCTOU requirements that the
write executor implements; `V1_RELEASE_CHECKLIST.md` tracks the security core.

## Build and test

```sh
cargo test                          # base + Code Pack (default features)
cargo test -p agent-runtime --all-features   # also Desktop & Office Pack
cargo fmt --check                   # formatting gate
cargo run -p agent-runtime --example live_smoke   # needs a local model on :1234
```

## Desktop UI (Tauri)

Per the architecture, the UI is a **Tauri** WebView in the **same process** as the Rust
kernel (not a separate WPF/Electron process) — one trusted boundary, no permission
split. The frontend has no system access; it only invokes Tauri commands
(`start_task`/`approve`/`deny`/`cancel`) and renders streamed `server-event` payloads
that reuse the IPC `ServerEvent` shapes. The socket transport (`ipc_server` +
`agent-host`) is retained as an optional headless/CLI surface.

```sh
cargo run --manifest-path crates/agent-ui/Cargo.toml    # needs a local model on :1234
```

Three columns: tasks/history · execution log · approval card + status. Approval-gated
calls (writes, shell, external) surface a card with Approve/Deny before running.

## Running the headless host

`agent-host` loads a TOML config, wires the model gateway and the fs/shell tools through
the policy gate, and serves sessions over the IPC socket — no GUI needed. A UI or any
socket client connects and exchanges `ClientRequest`/`ServerEvent` length-delimited JSON
frames.

```sh
cargo run -p agent-host -- agent.toml 127.0.0.1:8771    # needs a local model on :1234
```

A client sends `{"type":"start_task","task":"..."}` and receives streamed `tool_status`
events and a final `result`. Verified end to end against a live Qwen model: the model
listed and read workspace files through the policy gate and answered correctly.

## Remaining work toward a shippable v1

- **WPF UI**: the three-column workspace (history/queue, conversation/plan, approvals/
  diff/status) consuming the `ServerEvent` stream and sending `ClientRequest`s over the
  IPC transport. Not built in this environment (no .NET toolchain); the contract in
  `agent-runtime::ipc` plus the `ipc_server::serve` loop is its complete interface.
- **Token streaming**: `ServerEvent::Token` is defined but not emitted — the model
  gateway returns whole turns. A streaming gateway slots into the existing serve loop.
- **MCP transport**: a real `StdioMcpTransport` connects to an MCP server over
  newline-delimited JSON-RPC 2.0 (initialize handshake, `tools/list`, `tools/call`);
  an HTTP/SSE transport is the remaining variant. Side-effecting MCP tools work through
  the approval path (catalogue them with a side-effect capability).
- **DPAPI secret backend**: `SecretStore` is implemented for env/in-memory; the Windows
  DPAPI/Credential Manager backend is the production store.
- **OS-level shell isolation**: the shell tool enforces a deadline and kill-on-timeout;
  process-group/job-object resource limits are a later hardening milestone.
