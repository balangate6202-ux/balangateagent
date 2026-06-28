# Sample Skills — INT-6 Runnable Examples

Two runnable sample skills that exercise the full SP-A Spine integration
(`SpineService` + CLI from INT-1..5).

---

## Prerequisites

### agent.toml (required for all runs)

Both skills require an `agent.toml` with a local model provider.
The `capability_ref` in the Semantic nodes is `"qwen-local"` — this must match the
`id` of the `[[model.providers]]` entry whose `kind = "local"`.

Minimal `agent.toml` for the samples:

```toml
[workspace]
root = "."          # set to the repo root or any directory containing README.md

[model]
default = "qwen-local"

[[model.providers]]
id       = "qwen-local"
kind     = "local"
endpoint = "http://127.0.0.1:11434"   # adjust to your llama.cpp / LM Studio port
model    = "qwen/qwen3-4b"            # any locally-served model name
```

If you use a different provider id (e.g. `"llama-local"`), edit the
`capability_ref` field in the `.skill.json` files to match, or the skill scope
intersection will exclude the model and the run will fail at resolution.

### Workspace root

The `read` node reads `README.md` (for `read_summary`) and
`examples/workspace/notes.md` (for `read_patch_apply`) **relative to the
workspace root** specified in `agent.toml`.

- For `read_summary`: point `workspace.root` at the repo root
  (where the top-level `README.md` lives) or any directory that has a `README.md`.
- For `read_patch_apply`: point `workspace.root` at the repo root so that
  `examples/workspace/notes.md` resolves from
  `crates/agent-host/examples/workspace/notes.md`.
  Alternatively, copy `notes.md` to the desired workspace root and adjust the
  Constant path in the skill JSON.

---

## Sample 1 — `read_summary` (no side-effect → Completed)

**Flow**: `read` (read_file, ReadOnly) → `summarize` (Semantic, Pure) → `Completed`

**Note**: The Semantic node requires the local model to be running.
The Deterministic part alone completes without the model.

```sh
# Run the full skill (model must be up — health check runs first):
cargo run -p agent-host -- interpret \
  --skill  crates/agent-host/examples/skills/read_summary.skill.json \
  --task   crates/agent-host/examples/tasks/read_summary.task.json \
  --config agent.toml \
  --store  ./spine-runs.db

# Expected output:
#   run_id: run-sample_read_summary-<timestamp>
#   skill:  sample.read_summary
#   store:  ./spine-runs.db
#
#   status: Completed
#   trace (N events): ...
```

After the run, inspect the recorded run:

```sh
# Replace <run-id> with the printed run_id:
cargo run -p agent-host -- status \
  --run-id <run-id> \
  --store  ./spine-runs.db

cargo run -p agent-host -- trace \
  --run-id <run-id> \
  --store  ./spine-runs.db
```

---

## Sample 2 — `read_patch_apply` (approval + resume → Completed)

**Flow**:
1. `read` (read_file, ReadOnly, Constant path) — reads `examples/workspace/notes.md`
2. `make_patch` (Semantic, Pure) — model produces `{path: string, patch: string}`
   where `path` is the file to modify and `patch` is the replacement text.
   **Output schema is strictly `{path, patch}` — not free text (plan B7).**
3. `apply` (apply_patch, Irreversible) — writes the replacement; **requires human
   approval** before executing (suspends as `WaitingForHuman`).

**Note**: Step 2 requires the local model. Steps 1 and 3 (plus the approval gate)
run without the model — this is what the model-free E2E test exercises.

### Step 1 — interpret (suspends at `WaitingForHuman`)

```sh
cargo run -p agent-host -- interpret \
  --skill  crates/agent-host/examples/skills/read_patch_apply.skill.json \
  --task   crates/agent-host/examples/tasks/read_patch_apply.task.json \
  --config agent.toml \
  --store  ./spine-runs.db

# Expected output:
#   run_id: run-sample_read_patch_apply-<timestamp>
#   skill:  sample.read_patch_apply
#   store:  ./spine-runs.db
#
#   status: WaitingForHuman (1 pending requests)
#     approval_id: <approval-id>
#     node:        apply
#     expires_at:  <timestamp>
#
#   To approve, run:
#     agent-host resume --run-id run-sample_read_patch_apply-<ts> --store ./spine-runs.db --approve
```

Copy the printed `run_id`.

### Step 2 — check status

```sh
cargo run -p agent-host -- status \
  --run-id run-sample_read_patch_apply-<timestamp> \
  --store  ./spine-runs.db

# Shows: suspensions: ["apply"]
#        node_states:  read=Done  make_patch=Done  apply=Suspended
```

### Step 3 — approve and resume (→ Completed)

```sh
cargo run -p agent-host -- resume \
  --run-id run-sample_read_patch_apply-<timestamp> \
  --store  ./spine-runs.db \
  --approve

# Expected output:
#   status: Completed
#   trace (...): InvocationPrepared / InvocationFinished for all three nodes
```

After `Completed`, verify that `examples/workspace/notes.md` has been modified
in the workspace root.

### Inspect the full trace

```sh
cargo run -p agent-host -- trace \
  --run-id run-sample_read_patch_apply-<timestamp> \
  --store  ./spine-runs.db
```

---

## Model-free shortcut (test the approval gate without the model)

Use `--unsafe-auto-approve-for-test` on a Deterministic-only skill to confirm the
approval loop works end-to-end without a live model (the model-free E2E integration
test in `tests/sp_int_e2e.rs` covers this programmatically):

```sh
# This uses a Deterministic-only skill variant so no model is needed:
cargo test -p agent-host -- sp_int_e2e 2>&1
```

---

## Model-required live tests

The model-requiring tests are `#[ignore]`-gated. Run them when the local model is up:

```sh
cargo test -p agent-host -- --ignored sp_int_e2e 2>&1
```

---

## Configuration note: `capability_ref` for Semantic nodes

The `capability_ref` field of a Semantic node is the **model id** from
`agent.toml`'s `[[model.providers]]` (the `id` field). The sample files use
`"qwen-local"` — update this to match your actual provider id if different.

The `SpineService` builds the skill-scope model set from `config.model.default`
(which must be Local), so any provider id that matches the default local provider
will work.
