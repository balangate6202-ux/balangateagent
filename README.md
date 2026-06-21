# desktop-agent

A local-first desktop code agent. A local model (Qwen via llama.cpp / LM Studio)
drives a tool-calling loop; every tool call is gated by a security policy core before
it can touch the filesystem, the network, or a workflow. Cloud models and n8n
workflows are opt-in and approval-gated. The design favours a small, auditable Rust
core with a thin UI on top.

## Workspace layout

```
crates/
├─ agent-core      security policy core: classification lattice + lineage, path
│                  policy, risk-based tool policy, model routing, task state machine
├─ agent-runtime   model gateway + policy-gated tool loop + executors + routing + IPC
└─ n8n-client      workflow trigger/status client with versioned local contracts
```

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
| n8n workflow client (contract-validated, transport-abstracted) | ✅ |
| IPC protocol + length-delimited JSON codec | ✅ |
| IPC transport binding (named pipe / localhost socket) | ⏳ not yet wired |
| n8n executor integration (needs an async `ToolExecutor`) | ⏳ |
| WPF desktop UI | ⏳ not built here (no .NET toolchain in this environment) |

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
cargo test            # all crates
cargo fmt --check     # formatting gate
cargo run -p agent-runtime --example live_smoke   # needs a local model on :1234
```

## Remaining work toward a shippable v1

- **IPC transport**: bind the `ipc` codec to a concrete transport. The codec is
  transport-agnostic on purpose; the leading candidate is a localhost socket with SSE-
  style streaming (simpler to test and debug than a custom named-pipe protocol), with a
  named pipe as a hardening option.
- **Async tool executor**: the current `ToolExecutor` is synchronous (fine for fs). An
  async variant lets the n8n client run as a gated tool (workflow start = L3 approval).
- **WPF UI**: the three-column workspace (history/queue, conversation/plan, approvals/
  diff/status) consuming the `ServerEvent` stream and sending `ClientRequest`s. Not
  built in this environment; the IPC contract in `agent-runtime::ipc` is its interface.
