# SP-A §7 fault-injection coverage map (honest)

**Release gate.** This is the auditable, single-place mapping from every row of
the spec §7 fault-injection matrix
(`docs/superpowers/specs/2026-06-27-agent-interpreter-spine-design.md`, "## §7
故障注入测试矩阵") to a real test. The dedicated suite is
`crates/interpreter-runtime/tests/fault_injection.rs` (run:
`cargo test -p interpreter-runtime --test fault_injection`). Each `✅ real` row is
a genuine end-to-end / store-level / approval-gate test that asserts the actual
outcome (a `QuiescentRunStatus`, a `recover_effect_state`, a `gate_admits`
verdict, a `GraphError`, a `RecoveryAction`, or a trace/invoke-count invariant) —
never that a type merely exists. `⛔ deferred` rows are documented, not faked.

The doubles are reused from `interpreter_runtime::test_support`, exposed to the
integration crate via the `testing` cargo feature
(`#[cfg(any(test, feature = "testing"))]` on the `test_support` module and on
`SqliteRunStore::count_trace`). The integration crate enables the feature on
itself via a dev-dependency self-reference (`interpreter-runtime = { path = ".",
features = ["testing"] }`), so the doubles never enter the normal library build
surface.

## Coverage table

| # | §7 row (spec) | Test name | File | Status |
|---|---|---|---|---|
| 1 | 写库成功后网络超时 → `EffectState=Unknown`, 不自动重试 | `row01_write_then_crash_recovers_unknown` | tests/fault_injection.rs | ✅ real |
| 2 | 纯计算/只读节点执行中崩溃 → Pure/ReadOnly → 受预算重试 (None) | `row02_pure_readonly_crash_is_retryable_none` | tests/fault_injection.rs | ✅ real |
| 3 | 写节点工具完成、写回执前崩溃 → Reversible/Irreversible → Unknown | `row03_receipt_lost_write_node_recovers_unknown` | tests/fault_injection.rs | ✅ real |
| 4 | 重试携带幂等键 / 技术重试 (世代不变) 复用同一 `idempotency_key` | `row04_technical_retry_reuses_idempotency_key` | tests/fault_injection.rs | ✅ real |
| 5 | 审批后参数被改 → 审批失效, 重申 | `row05_approval_invalidated_when_args_change` | tests/fault_injection.rs | ✅ real |
| 6 | 审批挂起后恢复 → 复用持久化的同一 PreparedInvocation, 不重 prepare | `row06_resume_runs_persisted_prepared_no_reprepare` | tests/fault_injection.rs | ✅ real |
| 7 | prepare 与 execute 间撤权/策略 epoch 变 → revalidate 拒绝 (世代+1 重 prepare) | `row07_epoch_drift_revalidate_rejects` | tests/fault_injection.rs | ✅ real |
| 8 | 审批过期 → 不执行 | `row08_expired_approval_does_not_admit` | tests/fault_injection.rs | ✅ real |
| 9 | Model 节点需审批 → executor_fingerprint 绑定 model | `row09_model_node_requiring_approval_binds_model_fingerprint` | tests/fault_injection.rs | ✅ real |
| 10 | 伪造/篡改的 ApprovalReceipt → 验签失败, 拒绝执行 | `row10_forged_or_tampered_receipt_rejected` | tests/fault_injection.rs | ✅ real |
| 11 | Semantic 节点声明非 Pure → `validate_structure` 拒绝 (`SemanticWithSideEffect`) | `row11_semantic_with_side_effect_rejected_at_validation` | tests/fault_injection.rs | ✅ real |
| 12 | 全部剩余 Suspended → 返回 WaitingForHuman, 不空转 | `row12_all_suspended_returns_waiting_for_human` | tests/fault_injection.rs | ✅ real |
| 13 | 审计/落盘不含原始参数/secret (只 hash/脱敏) | `row13_sealed_prepared_has_no_plaintext_secret_on_disk` | tests/fault_injection.rs | ✅ real |
| 14 | 多锁: 两 SharedRead 共存; ExclusiveWrite 冲突; 两节点同写串行 | `row14_multi_lock_shared_coexist_exclusive_conflicts` | tests/fault_injection.rs | ✅ real |
| 15 | 调用超时/取消: Unknown + 不可查状态工具 → 转人工 (不空转/不假重试) | `row15_unknown_non_queryable_tool_requests_human` | tests/fault_injection.rs | ✅ real |
| 16 | 补偿/恢复操作走 prepare→execute, 留独立回执 | `row16_recovery_op_runs_through_pipeline_with_own_receipt` | tests/fault_injection.rs | ✅ real |
| 17 | 注入嫌疑数据流向 Sql/危险 sink → 拒绝 (节点不执行) | `row17_untrusted_into_sql_sink_denies_and_does_not_execute` | tests/fault_injection.rs | ✅ real |
| 17b | 注入嫌疑数据流向 model system-instruction 参数 → 渲染为 DATA (非 system) | `e2e_untrusted_task_input_named_system_instruction_renders_as_data` | src/executor.rs | ✅ real (in-module) |
| 18 | postcondition 不达 → NeedsRecovery, 不误判成功 | `row18_failed_postcondition_routes_to_recovery_not_pass` | tests/fault_injection.rs | ✅ real |
| 19 | 下游节点消费上游输出 (真 DAG) 端到端 | `row19_downstream_consumes_upstream_output_real_dag` | tests/fault_injection.rs | ✅ real |
| 20 | Step 预算耗尽 → `Failed(StepExhausted)` | `row20_step_budget_exhausted_fails_step_exhausted` | tests/fault_injection.rs | ✅ real |
| 21 | 同 run_id 重启 → 不重复副作用 | `row21_restart_same_run_id_no_double_side_effects` | tests/fault_injection.rs | ✅ real |
| 22 | WAL-start 失败 → execute 不被调用 (RecoveryRunner `?` on WAL) | `row22_wal_start_failure_means_execute_not_called` | tests/fault_injection.rs | ✅ real |
| 23 | 崩溃后恢复: 从 snapshot 继续 (file-backed) | `row23_crash_then_resume_continues_from_snapshot` | tests/fault_injection.rs | ✅ real |

### SubAgent (deferred sub-execution; v1 reject IS tested)

| §7 row | Behavior | Test name | File | Status |
|---|---|---|---|---|
| Model/SubAgent 需审批 (the SubAgent arm) | SubAgent node 不进运行期 — 在 `validate_structure` 拒绝 (`UnsupportedNodeKind`) | `deferred_subagent_node_rejected_at_validation` | tests/fault_injection.rs | ✅ real (the v1 behavior) |
| 子 Agent 含 Unknown 子调用 → 父进入待恢复 | sub-call execution semantics | — | — | ⛔ DEFERRED |
| 子 Agent 异常退出 → 未确认预算不归还 (fail-closed) | sub-call settlement semantics | — | — | ⛔ DEFERRED |

**Why deferred:** per plan v3 §Scope + §9, `RuntimeFeatures` v1 =
{Deterministic, Semantic}. A `SubAgent` node is rejected at structure validation
(`GraphError::UnsupportedNodeKind`) BEFORE any run is created — no run / no budget
spent / no invocation persisted. There is therefore **no v1 runtime path** for a
SubAgent sub-call to be Unknown or to exit abnormally; those rows cannot be
tested end-to-end and are honestly deferred. The reject behavior that v1 *does*
implement is tested (`deferred_subagent_node_rejected_at_validation`), and the
same reject is independently covered in `src/validate.rs::subagent_node_is_unsupported_kind`
and `src/resolver.rs::subagent_node_is_unsupported_kind` (defense-in-depth at the resolver).

### TraceReplay / ReExecution (deferred)

| §7 row | Test name | File | Status |
|---|---|---|---|
| TraceReplay (状态/预算/结果 hash 完全一致) | `deferred_trace_replay_reexecution` (`#[ignore]`) | tests/fault_injection.rs | ⛔ DEFERRED |
| ReExecution (版本冻结, 不要求结果逐字相同) | (same — engine absent) | tests/fault_injection.rs | ⛔ DEFERRED |

**Why deferred:** per plan v3 §"§7 coverage map (honest)", the trace types exist
but the replay / re-execution **engine** is a v1 follow-up. The placeholder test
is `#[ignore]`-with-reason — no fake passing assertion.

### Contract / external-side row (out of spine scope)

| §7 row | Status / note |
|---|---|
| 工具尊重幂等键 (外部侧, 副作用只发生一次) | The spine *carries* a stable `idempotency_key` (row 4, `✅`); whether the **external tool** dedupes on it is a tool-integration/contract concern the spec itself marks "依赖工具支持, 非脊柱单独保证". Out of the spine release gate. |

## Mapping to the plan's "## 7 P0 acceptance tests"

The 7 P0 acceptance tests (plan v3) are subsumed by the rows above plus the
in-module suites: P0-1 (NodeKind dispatch) — `src/executor.rs` Semantic/Deterministic
prepare tests; P0-2 (canonical numbers) — `interpreter-protocol` hash vectors;
P0-3 (binding semantics) — `src/binder.rs`; P0-4 (six-scope grant) —
`src/resolver.rs`; P0-5 (policy strictness + binding) — `src/policy.rs` +
row 5; P0-6 (WAL ordering + locks) — rows 14, 22 + `src/store.rs`; P0-7 (atomic
recovery + crash continuity) — rows 16, 23 + `src/store.rs` recovery-transition tests.

## How to re-verify the gate

```
cargo test -p interpreter-runtime --test fault_injection   # the §7 gate (24 tests, 1 ignored=deferred)
cargo test -p interpreter-runtime                          # full crate (unit + integration)
cargo test                                                 # full workspace (SP1 + SP-A)
```
