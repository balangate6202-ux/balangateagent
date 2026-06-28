//! `SqliteRunStore` — the single authoritative budget + crash-safe WAL store
//! (Phase 3, contracts A8 + A9).
//!
//! This is the crash-safety heart of the spine. Every state-changing operation
//! is ONE SQLite transaction over a WAL-mode database, so a crash leaves the run
//! either fully before or fully after the transition — never half-applied. The
//! invariants this module enforces (verbatim from contract A8/A9):
//!
//! - **Single budget authority.** The interpreter holds NO in-memory budget. The
//!   `budget` table row is the ONLY budget. `commit_invocation_start` reads
//!   `step`, returns [`StoreError::StepExhausted`] WITHOUT decrement when it is 0,
//!   else decrements by exactly one — inside the same tx that flips the node to
//!   Running, seals the prepared invocation, and appends `InvocationStarted`.
//! - **Decision lives in the SAME tx as the receipt.** `commit_invocation_result`
//!   appends `InvocationFinished(receipt)` AND `Decision(decision)`, sets the node
//!   state, and applies the budget delta in ONE tx (this closes the v1
//!   split-crash gap where a crash between "finished" and "decision" lost the
//!   decision).
//! - **Recovery transitions are atomic.** `commit_recovery_transition` applies the
//!   budget delta, upserts a `PendingRecovery{Planned}`, sets node state, optional
//!   `HumanRequest`, and appends a `Decision` in ONE tx. A crash after it leaves
//!   the `Planned` recovery in the snapshot so the caller re-dispatches it (no
//!   "budget spent but no recovery record").
//! - **Sealed payloads (A9).** A `PreparedInvocation` is sealed via a
//!   [`PayloadProtector`] before it touches disk; `normalized_args` (which may
//!   hold API keys / PII / account ids) is NEVER stored as plaintext.
//!
//! Persistence-path methods NEVER panic — every failure maps to a [`StoreError`].

use std::sync::Mutex;

use interpreter_protocol::approval::HumanRequest;
use interpreter_protocol::budget::{BudgetDelta, BudgetLedger};
use interpreter_protocol::graph::{NodeState, SideEffectClass};
use interpreter_protocol::invocation::{EffectState, ExecutionReceipt, PreparedInvocation};
use interpreter_protocol::recovery::{
    PendingRecovery, RecoveryAction, RecoveryDispatchState,
};
use interpreter_protocol::data::DataEnvelope;
use interpreter_protocol::graph::ExecGraph;
use interpreter_protocol::run::RunSnapshot;
use interpreter_protocol::trace::{DecisionKind, TraceEvent};
use interpreter_protocol::traits::{
    EncryptedPayload, PayloadProtector, RunStore, StoreError, TaskSpec,
};

use rusqlite::{Connection, OptionalExtension};

// ---------------------------------------------------------------------------
// Error mapping — the persistence path never panics (contract A8)
// ---------------------------------------------------------------------------

/// Map any rusqlite error to `StoreError::Io` (no panic on the persistence path).
fn sql_err(err: rusqlite::Error) -> StoreError {
    StoreError::Io(err.to_string())
}

/// Map a JSON (de)serialization error to `StoreError::Io`.
fn json_err(err: serde_json::Error) -> StoreError {
    StoreError::Io(format!("serde_json: {err}"))
}

// ---------------------------------------------------------------------------
// PayloadProtector — A9 local placeholder
// ---------------------------------------------------------------------------

/// A LOCAL, NON-PRODUCTION payload protector (contract A9 seam).
///
/// THIS IS A PLACEHOLDER, NOT REAL CRYPTOGRAPHY. It XORs the plaintext with a
/// blake3-derived keystream (`blake3(key || nonce)` extended via the XOF). This
/// provides the *seam* — payloads are not stored as plaintext, and the producing
/// side is the protocol [`PayloadProtector`] trait — so a real AEAD
/// (XChaCha20-Poly1305 etc.) drops in later with NO call-site changes. It does
/// NOT provide authenticated encryption: there is no MAC, so it is malleable.
/// Integrity is covered separately by `payload_hash = blake3(plaintext)`, stored
/// on the [`EncryptedPayload`] and asserted on `open`.
#[derive(Clone)]
pub struct LocalKeyProtector {
    key: [u8; 32],
    key_id: String,
}

impl LocalKeyProtector {
    /// Construct from a 32-byte key with a caller-chosen `key_id` (for rotation).
    pub fn new(key: [u8; 32], key_id: impl Into<String>) -> Self {
        Self {
            key,
            key_id: key_id.into(),
        }
    }

    /// A deterministic protector for tests/dev (fixed key + key_id).
    pub fn dev() -> Self {
        Self::new([0x5Au8; 32], "local-dev-key-v1")
    }

    /// Derive a keystream of `len` bytes from `blake3(key || nonce)` via the XOF.
    fn keystream(&self, nonce: &[u8], len: usize) -> Vec<u8> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.key);
        hasher.update(nonce);
        let mut reader = hasher.finalize_xof();
        let mut out = vec![0u8; len];
        reader.fill(&mut out);
        out
    }

    /// Generate a 24-byte nonce from a fresh blake3 of process-unique material.
    /// (Placeholder randomness; a real AEAD uses an RNG. Uniqueness here is best
    /// effort via time + a per-protector counter is unnecessary because the disk
    /// layout keys prepared rows by (run_id,node_id) — one seal per row.)
    fn fresh_nonce() -> Vec<u8> {
        let mut hasher = blake3::Hasher::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.update(&now.to_le_bytes());
        // Mix in a stack address for extra per-call variation.
        let local = 0u8;
        hasher.update(&(&local as *const u8 as usize).to_le_bytes());
        hasher.finalize().as_bytes()[..24].to_vec()
    }
}

impl PayloadProtector for LocalKeyProtector {
    fn seal(
        &self,
        plaintext: &[u8],
    ) -> Result<EncryptedPayload, interpreter_protocol::traits::ProtError> {
        let nonce = Self::fresh_nonce();
        let keystream = self.keystream(&nonce, plaintext.len());
        let ciphertext: Vec<u8> = plaintext
            .iter()
            .zip(keystream.iter())
            .map(|(p, k)| p ^ k)
            .collect();
        let payload_hash = blake3::hash(plaintext).to_hex().to_string();
        Ok(EncryptedPayload {
            ciphertext,
            key_id: self.key_id.clone(),
            nonce,
            payload_hash,
        })
    }

    fn open(
        &self,
        payload: &EncryptedPayload,
    ) -> Result<Vec<u8>, interpreter_protocol::traits::ProtError> {
        use interpreter_protocol::traits::ProtError;
        if payload.key_id != self.key_id {
            return Err(ProtError::KeyUnavailable(payload.key_id.clone()));
        }
        let keystream = self.keystream(&payload.nonce, payload.ciphertext.len());
        let plaintext: Vec<u8> = payload
            .ciphertext
            .iter()
            .zip(keystream.iter())
            .map(|(c, k)| c ^ k)
            .collect();
        // Integrity check (the placeholder is not authenticated; this catches
        // corruption / wrong-key decryption that produced garbage).
        let actual = blake3::hash(&plaintext).to_hex().to_string();
        if actual != payload.payload_hash {
            return Err(ProtError::Open("payload_hash mismatch".to_string()));
        }
        Ok(plaintext)
    }
}

// ---------------------------------------------------------------------------
// SqliteRunStore
// ---------------------------------------------------------------------------

/// Crash-safe WAL-backed store implementing [`RunStore`] (contract A8).
///
/// The `Connection` is wrapped in a `Mutex` so `&self` methods can take an
/// exclusive transaction; SQLite serializes writers anyway, and the spine drives
/// one transition at a time per run.
pub struct SqliteRunStore<P: PayloadProtector> {
    conn: Mutex<Connection>,
    protector: P,
}

impl<P: PayloadProtector> SqliteRunStore<P> {
    /// Wrap an existing connection (schema is created if absent).
    pub fn new(conn: Connection, protector: P) -> Result<Self, StoreError> {
        let store = Self {
            conn: Mutex::new(conn),
            protector,
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Open (or create) a file-backed store at `path` in WAL mode.
    pub fn open(path: &str, protector: P) -> Result<Self, StoreError> {
        let conn = Connection::open(path).map_err(sql_err)?;
        Self::new(conn, protector)
    }

    /// Open an in-memory store (logic tests only — NOT for crash semantics, which
    /// require a real on-disk WAL).
    pub fn open_in_memory(protector: P) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        Self::new(conn, protector)
    }

    /// Create the schema + set WAL. Idempotent (`IF NOT EXISTS`).
    fn init_schema(&self) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        // WAL gives durable, crash-consistent commits; a crash after COMMIT keeps
        // the committed transaction, a crash before it discards the whole tx.
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(sql_err)?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(sql_err)?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS run_meta (
                run_id           TEXT PRIMARY KEY,
                next_seq         INTEGER NOT NULL DEFAULT 0,
                graph_revision   INTEGER NOT NULL DEFAULT 0,
                task_spec_sealed BLOB,
                graph            TEXT,
                cancelled        INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS trace (
                run_id     TEXT NOT NULL,
                commit_seq INTEGER NOT NULL,
                at         TEXT NOT NULL,
                logical    TEXT,
                payload    TEXT NOT NULL,
                PRIMARY KEY (run_id, commit_seq)
            );
            CREATE TABLE IF NOT EXISTS node_state (
                run_id  TEXT NOT NULL,
                node_id TEXT NOT NULL,
                state   TEXT NOT NULL,
                PRIMARY KEY (run_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS budget (
                run_id    TEXT PRIMARY KEY,
                step      INTEGER NOT NULL,
                retrieval INTEGER NOT NULL,
                retry     INTEGER NOT NULL,
                replan    INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS prepared (
                run_id       TEXT NOT NULL,
                node_id      TEXT NOT NULL,
                sealed       BLOB NOT NULL,
                key_id       TEXT NOT NULL,
                nonce        BLOB NOT NULL,
                payload_hash TEXT NOT NULL,
                PRIMARY KEY (run_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS human_request (
                run_id  TEXT NOT NULL,
                node_id TEXT NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY (run_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS pending_recovery (
                run_id         TEXT NOT NULL,
                recovery_id    TEXT NOT NULL,
                parent_node_id TEXT NOT NULL,
                action         TEXT NOT NULL,
                state          TEXT NOT NULL,
                PRIMARY KEY (run_id, recovery_id)
            );
            CREATE TABLE IF NOT EXISTS output_envelope (
                run_id  TEXT NOT NULL,
                node_id TEXT NOT NULL,
                sealed       BLOB NOT NULL,
                key_id       TEXT NOT NULL,
                nonce        BLOB NOT NULL,
                payload_hash TEXT NOT NULL,
                PRIMARY KEY (run_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS node_generation (
                run_id     TEXT NOT NULL,
                node_id    TEXT NOT NULL,
                generation INTEGER NOT NULL,
                PRIMARY KEY (run_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS approved_node (
                run_id  TEXT NOT NULL,
                node_id TEXT NOT NULL,
                PRIMARY KEY (run_id, node_id)
            );
            ",
        )
        .map_err(sql_err)?;
        // Defensive migration for stores created before `cancelled` existed.
        let _ = conn.execute(
            "ALTER TABLE run_meta ADD COLUMN cancelled INTEGER NOT NULL DEFAULT 0",
            [],
        );
        Ok(())
    }

    /// Seed a run's authoritative budget (test/bootstrap helper). The spine seeds
    /// this at run start; the store is the single authority thereafter.
    pub fn seed_budget(&self, run_id: &str, budget: BudgetLedger) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO budget (run_id, step, retrieval, retry, replan)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(run_id) DO UPDATE SET
                step=excluded.step, retrieval=excluded.retrieval,
                retry=excluded.retry, replan=excluded.replan",
            rusqlite::params![
                run_id,
                budget.step,
                budget.retrieval,
                budget.retry,
                budget.replan
            ],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    /// Read the authoritative budget (test/inspection helper).
    pub fn read_budget(&self, run_id: &str) -> Result<BudgetLedger, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        read_budget_tx(&conn, run_id)
    }

    /// Count trace rows whose decoded event matches `pred` (test/inspection helper
    /// used by recovery-runner tests and the §7 fault-injection integration suite
    /// to assert a recovery op left its own receipt / a Decision was recorded).
    /// Gated to test builds + the `testing` feature so it never enters the normal
    /// library surface.
    #[cfg(any(test, feature = "testing"))]
    pub fn count_trace<F: Fn(&TraceEvent) -> bool>(&self, run_id: &str, pred: F) -> usize {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT payload FROM trace WHERE run_id = ?1 ORDER BY commit_seq")
            .expect("prepare trace scan");
        let rows = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))
            .expect("query trace");
        let mut n = 0;
        for row in rows {
            let event: TraceEvent =
                serde_json::from_str(&row.expect("trace row")).expect("decode trace event");
            if pred(&event) {
                n += 1;
            }
        }
        n
    }

    /// Read the full ordered trace for a run (every `TraceEvent` in `commit_seq`
    /// order). The production read seam for surfacing a run's decision/invocation
    /// log — used by the agent-host `SpineService::trace` (the CLI `trace`
    /// command). Unlike [`count_trace`](Self::count_trace) (test-only predicate
    /// counter) this is part of the normal library surface. Returns an empty Vec
    /// for an unknown run (no trace rows).
    pub fn read_trace(&self, run_id: &str) -> Result<Vec<TraceEvent>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT payload FROM trace WHERE run_id = ?1 ORDER BY commit_seq")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut events = Vec::new();
        for row in rows {
            let payload = row.map_err(sql_err)?;
            let event: TraceEvent = serde_json::from_str(&payload).map_err(json_err)?;
            events.push(event);
        }
        Ok(events)
    }

    // -----------------------------------------------------------------------
    // Spine-support methods (contract A14) — run seeding / reads / generation
    // tracking / output-envelope persistence. These are inherent (not part of
    // the `RunStore` trait) because they are the interpreter's setup/read seam,
    // not the atomic WAL/budget surface.
    // -----------------------------------------------------------------------

    /// Whether a run has already been seeded (`start` is idempotent: a second
    /// `start` with the same `run_id` must NOT re-seed or re-run side effects).
    pub fn run_exists(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM run_meta WHERE run_id = ?1 AND graph IS NOT NULL",
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(found.is_some())
    }

    /// Seed a fresh run in ONE tx: persist the compiled graph + sealed task spec +
    /// graph_revision, seed the authoritative budget, and set every node to
    /// `Pending`. Idempotent guard: if the run already has a graph this is a no-op
    /// (so a racing/repeat `start` never re-seeds).
    pub fn seed_run(
        &self,
        run_id: &str,
        graph: &ExecGraph,
        task: &TaskSpec,
        budget: BudgetLedger,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.unchecked_transaction().map_err(sql_err)?;
        // Idempotency: bail if already seeded.
        let already: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM run_meta WHERE run_id = ?1 AND graph IS NOT NULL",
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if already.is_some() {
            return Ok(());
        }
        let graph_text = serde_json::to_string(graph).map_err(json_err)?;
        let task_plaintext = serde_json::to_vec(task).map_err(json_err)?;
        let sealed = self
            .protector
            .seal(&task_plaintext)
            .map_err(|e| StoreError::Io(format!("seal task: {e:?}")))?;
        tx.execute(
            "INSERT INTO run_meta (run_id, next_seq, graph_revision, task_spec_sealed, graph, cancelled)
             VALUES (?1, 0, ?2, ?3, ?4, 0)
             ON CONFLICT(run_id) DO UPDATE SET
                graph_revision = excluded.graph_revision,
                task_spec_sealed = excluded.task_spec_sealed,
                graph = excluded.graph",
            rusqlite::params![run_id, graph.revision, sealed.ciphertext, graph_text],
        )
        .map_err(sql_err)?;
        // The sealed task key/nonce/hash ride alongside the prepared protector's
        // own scheme; we re-seal on read using the same protector, so store the
        // envelope fields in a side table keyed by run.
        tx.execute(
            "INSERT INTO output_envelope (run_id, node_id, sealed, key_id, nonce, payload_hash)
             VALUES (?1, '__task_spec__', ?2, ?3, ?4, ?5)
             ON CONFLICT(run_id, node_id) DO UPDATE SET
                sealed = excluded.sealed, key_id = excluded.key_id,
                nonce = excluded.nonce, payload_hash = excluded.payload_hash",
            rusqlite::params![
                run_id,
                sealed.ciphertext,
                sealed.key_id,
                sealed.nonce,
                sealed.payload_hash
            ],
        )
        .map_err(sql_err)?;
        // Seed budget.
        tx.execute(
            "INSERT INTO budget (run_id, step, retrieval, retry, replan)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(run_id) DO UPDATE SET
                step=excluded.step, retrieval=excluded.retrieval,
                retry=excluded.retry, replan=excluded.replan",
            rusqlite::params![
                run_id,
                budget.step,
                budget.retrieval,
                budget.retry,
                budget.replan
            ],
        )
        .map_err(sql_err)?;
        // Initial node states: all Pending.
        for node in &graph.nodes {
            set_node_state_tx(&tx, run_id, &node.id, NodeState::Pending)?;
        }
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Read the persisted compiled graph for a run.
    pub fn read_graph(&self, run_id: &str) -> Result<ExecGraph, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let text: Option<String> = conn
            .query_row(
                "SELECT graph FROM run_meta WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .flatten();
        let text = text.ok_or_else(|| StoreError::NotFound(format!("graph for run {run_id}")))?;
        serde_json::from_str(&text).map_err(json_err)
    }

    /// Read the (sealed) task spec for a run, opening it via the protector.
    pub fn read_task_spec(&self, run_id: &str) -> Result<TaskSpec, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let sealed = conn
            .query_row(
                "SELECT sealed, key_id, nonce, payload_hash FROM output_envelope
                 WHERE run_id = ?1 AND node_id = '__task_spec__'",
                [run_id],
                |row| {
                    Ok(EncryptedPayload {
                        ciphertext: row.get(0)?,
                        key_id: row.get(1)?,
                        nonce: row.get(2)?,
                        payload_hash: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(sql_err)?
            .ok_or_else(|| StoreError::NotFound(format!("task spec for run {run_id}")))?;
        let plaintext = self
            .protector
            .open(&sealed)
            .map_err(|e| StoreError::Io(format!("open task: {e:?}")))?;
        serde_json::from_slice(&plaintext).map_err(json_err)
    }

    /// Set a single node's state (spine helper; outside the atomic WAL methods).
    pub fn set_node_state(
        &self,
        run_id: &str,
        node_id: &str,
        state: NodeState,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        set_node_state_tx(&conn, run_id, node_id, state)
    }

    /// The store-tracked execution generation for a node (starts at 0).
    pub fn read_generation(&self, run_id: &str, node_id: &str) -> Result<u32, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let gen: Option<i64> = conn
            .query_row(
                "SELECT generation FROM node_generation WHERE run_id = ?1 AND node_id = ?2",
                rusqlite::params![run_id, node_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(gen.unwrap_or(0) as u32)
    }

    /// Bump a node's execution generation (re-prepare / alternative). Persisted so
    /// resume rebuilds the same generation from the snapshot.
    pub fn bump_generation(&self, run_id: &str, node_id: &str) -> Result<u32, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let current: i64 = conn
            .query_row(
                "SELECT generation FROM node_generation WHERE run_id = ?1 AND node_id = ?2",
                rusqlite::params![run_id, node_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or(0);
        let next = current + 1;
        conn.execute(
            "INSERT INTO node_generation (run_id, node_id, generation) VALUES (?1, ?2, ?3)
             ON CONFLICT(run_id, node_id) DO UPDATE SET generation = excluded.generation",
            rusqlite::params![run_id, node_id, next],
        )
        .map_err(sql_err)?;
        Ok(next as u32)
    }

    /// Persist a node's output `DataEnvelope` (sealed — A9) so downstream nodes can
    /// bind it on `Pass`. Stored under the node id; `__task_spec__` is reserved.
    pub fn store_output_envelope(
        &self,
        run_id: &str,
        node_id: &str,
        envelope: &DataEnvelope,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let plaintext = serde_json::to_vec(envelope).map_err(json_err)?;
        let sealed = self
            .protector
            .seal(&plaintext)
            .map_err(|e| StoreError::Io(format!("seal output: {e:?}")))?;
        conn.execute(
            "INSERT INTO output_envelope (run_id, node_id, sealed, key_id, nonce, payload_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(run_id, node_id) DO UPDATE SET
                sealed = excluded.sealed, key_id = excluded.key_id,
                nonce = excluded.nonce, payload_hash = excluded.payload_hash",
            rusqlite::params![
                run_id,
                node_id,
                sealed.ciphertext,
                sealed.key_id,
                sealed.nonce,
                sealed.payload_hash
            ],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    /// Load a node's persisted output `DataEnvelope` (for downstream binding).
    pub fn load_output_envelope(
        &self,
        run_id: &str,
        node_id: &str,
    ) -> Result<Option<DataEnvelope>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let sealed = conn
            .query_row(
                "SELECT sealed, key_id, nonce, payload_hash FROM output_envelope
                 WHERE run_id = ?1 AND node_id = ?2",
                rusqlite::params![run_id, node_id],
                |row| {
                    Ok(EncryptedPayload {
                        ciphertext: row.get(0)?,
                        key_id: row.get(1)?,
                        nonce: row.get(2)?,
                        payload_hash: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(sql_err)?;
        let Some(sealed) = sealed else {
            return Ok(None);
        };
        let plaintext = self
            .protector
            .open(&sealed)
            .map_err(|e| StoreError::Io(format!("open output: {e:?}")))?;
        let envelope: DataEnvelope = serde_json::from_slice(&plaintext).map_err(json_err)?;
        Ok(Some(envelope))
    }

    /// Seal + persist a `PreparedInvocation` WITHOUT consuming budget or flipping
    /// the node to Running (used to commit an approval suspension — the prepared is
    /// kept so resume runs the EXACT same prepared, A14). Plaintext never hits disk.
    pub fn persist_prepared(
        &self,
        run_id: &str,
        node_id: &str,
        prepared: &PreparedInvocation,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        seal_prepared_tx(&conn, &self.protector, run_id, node_id, prepared)
    }

    /// Persist a `HumanRequest` for a node (suspension surfacing) outside an atomic
    /// commit (the recovery path uses the in-tx variant instead).
    pub fn persist_human_request(
        &self,
        run_id: &str,
        node_id: &str,
        human: &HumanRequest,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        upsert_human_request_tx(&conn, run_id, node_id, human)
    }

    /// Read all persisted `HumanRequest`s for a run (for `WaitingForHuman`).
    pub fn read_human_requests(&self, run_id: &str) -> Result<Vec<HumanRequest>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT payload FROM human_request WHERE run_id = ?1 ORDER BY node_id")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(sql_err)?;
            out.push(serde_json::from_str(&payload).map_err(json_err)?);
        }
        Ok(out)
    }

    /// Clear a node's persisted `HumanRequest` (e.g. after an approval is admitted).
    pub fn clear_human_request(&self, run_id: &str, node_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "DELETE FROM human_request WHERE run_id = ?1 AND node_id = ?2",
            rusqlite::params![run_id, node_id],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    /// Mark a node as approval-admitted: on the next drive it executes its EXISTING
    /// persisted prepared (no re-prepare). Also clears its human request.
    pub fn mark_node_approved(&self, run_id: &str, node_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.unchecked_transaction().map_err(sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO approved_node (run_id, node_id) VALUES (?1, ?2)",
            rusqlite::params![run_id, node_id],
        )
        .map_err(sql_err)?;
        tx.execute(
            "DELETE FROM human_request WHERE run_id = ?1 AND node_id = ?2",
            rusqlite::params![run_id, node_id],
        )
        .map_err(sql_err)?;
        set_node_state_tx(&tx, run_id, node_id, NodeState::Pending)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Whether a node was approval-admitted (drive runs its persisted prepared).
    pub fn is_node_approved(&self, run_id: &str, node_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM approved_node WHERE run_id = ?1 AND node_id = ?2",
                rusqlite::params![run_id, node_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(found.is_some())
    }

    /// Clear a node's approval-admitted flag (after it executes once).
    pub fn clear_node_approved(&self, run_id: &str, node_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "DELETE FROM approved_node WHERE run_id = ?1 AND node_id = ?2",
            rusqlite::params![run_id, node_id],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    /// Mark a run cancelled (idempotent). Returns whether it was newly cancelled
    /// vs already terminal/cancelled.
    pub fn mark_cancelled(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let exists: Option<i64> = conn
            .query_row("SELECT cancelled FROM run_meta WHERE run_id = ?1", [run_id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(sql_err)?;
        match exists {
            None => Ok(false),
            Some(1) => Ok(false),
            Some(_) => {
                conn.execute(
                    "UPDATE run_meta SET cancelled = 1 WHERE run_id = ?1",
                    [run_id],
                )
                .map_err(sql_err)?;
                Ok(true)
            }
        }
    }

    /// Whether a run is cancelled.
    pub fn is_cancelled(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let cancelled: Option<i64> = conn
            .query_row("SELECT cancelled FROM run_meta WHERE run_id = ?1", [run_id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(sql_err)?;
        Ok(cancelled == Some(1))
    }
}

// ---------------------------------------------------------------------------
// Private tx helpers (used inside the atomic commits)
// ---------------------------------------------------------------------------

/// Read the four-pool budget for a run, or `NotFound` if it was never seeded.
fn read_budget_tx(conn: &Connection, run_id: &str) -> Result<BudgetLedger, StoreError> {
    conn.query_row(
        "SELECT step, retrieval, retry, replan FROM budget WHERE run_id = ?1",
        [run_id],
        |row| {
            Ok(BudgetLedger {
                step: row.get(0)?,
                retrieval: row.get(1)?,
                retry: row.get(2)?,
                replan: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(sql_err)?
    .ok_or_else(|| StoreError::NotFound(format!("budget for run {run_id}")))
}

/// Apply a `BudgetDelta` (consume amounts) to the authoritative budget. PRIVATE
/// helper — `consume_budget` is NOT a public trait method (contract A8). Returns
/// `StepExhausted` if the delta would drive `step` negative; other pools clamp at
/// zero (only Step is globally terminal — see `BudgetLedger::consume`).
fn consume_budget(
    conn: &Connection,
    run_id: &str,
    delta: &BudgetDelta,
) -> Result<(), StoreError> {
    let mut ledger = read_budget_tx(conn, run_id)?;
    if delta.step > ledger.step {
        return Err(StoreError::StepExhausted);
    }
    ledger.step -= delta.step;
    ledger.retrieval = ledger.retrieval.saturating_sub(delta.retrieval);
    ledger.retry = ledger.retry.saturating_sub(delta.retry);
    ledger.replan = ledger.replan.saturating_sub(delta.replan);
    write_budget_tx(conn, run_id, &ledger)
}

/// Overwrite the authoritative budget row inside the caller's tx.
fn write_budget_tx(
    conn: &Connection,
    run_id: &str,
    ledger: &BudgetLedger,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE budget SET step=?2, retrieval=?3, retry=?4, replan=?5 WHERE run_id=?1",
        rusqlite::params![
            run_id,
            ledger.step,
            ledger.retrieval,
            ledger.retry,
            ledger.replan
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

/// Allocate the next per-run monotone `commit_seq` inside the caller's tx.
/// `run_meta` is created on demand; the counter is read-then-incremented so two
/// runs keep independent sequences.
fn next_seq_tx(conn: &Connection, run_id: &str) -> Result<u64, StoreError> {
    conn.execute(
        "INSERT OR IGNORE INTO run_meta (run_id, next_seq) VALUES (?1, 0)",
        [run_id],
    )
    .map_err(sql_err)?;
    let seq: i64 = conn
        .query_row(
            "SELECT next_seq FROM run_meta WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .map_err(sql_err)?;
    conn.execute(
        "UPDATE run_meta SET next_seq = next_seq + 1 WHERE run_id = ?1",
        [run_id],
    )
    .map_err(sql_err)?;
    Ok(seq as u64)
}

/// Append a `TraceEvent` at a freshly-allocated `commit_seq` inside the tx.
fn append_trace_tx(
    conn: &Connection,
    run_id: &str,
    event: &TraceEvent,
) -> Result<u64, StoreError> {
    let seq = next_seq_tx(conn, run_id)?;
    let payload = serde_json::to_string(event).map_err(json_err)?;
    let at = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO trace (run_id, commit_seq, at, logical, payload)
         VALUES (?1, ?2, ?3, NULL, ?4)",
        rusqlite::params![run_id, seq as i64, at, payload],
    )
    .map_err(sql_err)?;
    Ok(seq)
}

/// Upsert a node state inside the tx.
fn set_node_state_tx(
    conn: &Connection,
    run_id: &str,
    node_id: &str,
    state: NodeState,
) -> Result<(), StoreError> {
    let state_text = serde_json::to_string(&state).map_err(json_err)?;
    conn.execute(
        "INSERT INTO node_state (run_id, node_id, state) VALUES (?1, ?2, ?3)
         ON CONFLICT(run_id, node_id) DO UPDATE SET state = excluded.state",
        rusqlite::params![run_id, node_id, state_text],
    )
    .map_err(sql_err)?;
    Ok(())
}

/// Upsert a `HumanRequest` (serialized) for a node inside the tx.
fn upsert_human_request_tx(
    conn: &Connection,
    run_id: &str,
    node_id: &str,
    human: &HumanRequest,
) -> Result<(), StoreError> {
    let payload = serde_json::to_string(human).map_err(json_err)?;
    conn.execute(
        "INSERT INTO human_request (run_id, node_id, payload) VALUES (?1, ?2, ?3)
         ON CONFLICT(run_id, node_id) DO UPDATE SET payload = excluded.payload",
        rusqlite::params![run_id, node_id, payload],
    )
    .map_err(sql_err)?;
    Ok(())
}

/// Upsert a `PendingRecovery` in the requested dispatch state inside the tx.
fn upsert_pending_recovery_tx(
    conn: &Connection,
    run_id: &str,
    recovery_id: &str,
    parent_node_id: &str,
    action: &RecoveryAction,
    state: RecoveryDispatchState,
) -> Result<(), StoreError> {
    let action_text = serde_json::to_string(action).map_err(json_err)?;
    let state_text = serde_json::to_string(&state).map_err(json_err)?;
    conn.execute(
        "INSERT INTO pending_recovery (run_id, recovery_id, parent_node_id, action, state)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(run_id, recovery_id) DO UPDATE SET
            parent_node_id = excluded.parent_node_id,
            action = excluded.action,
            state = excluded.state",
        rusqlite::params![run_id, recovery_id, parent_node_id, action_text, state_text],
    )
    .map_err(sql_err)?;
    Ok(())
}

/// Seal a `PreparedInvocation` via the protector and upsert it (BLOB, never
/// plaintext — contract A9) inside the tx.
fn seal_prepared_tx<P: PayloadProtector>(
    conn: &Connection,
    protector: &P,
    run_id: &str,
    node_id: &str,
    prepared: &PreparedInvocation,
) -> Result<(), StoreError> {
    let plaintext = serde_json::to_vec(prepared).map_err(json_err)?;
    let sealed = protector
        .seal(&plaintext)
        .map_err(|e| StoreError::Io(format!("seal: {e:?}")))?;
    conn.execute(
        "INSERT INTO prepared (run_id, node_id, sealed, key_id, nonce, payload_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(run_id, node_id) DO UPDATE SET
            sealed = excluded.sealed, key_id = excluded.key_id,
            nonce = excluded.nonce, payload_hash = excluded.payload_hash",
        rusqlite::params![
            run_id,
            node_id,
            sealed.ciphertext,
            sealed.key_id,
            sealed.nonce,
            sealed.payload_hash
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// RunStore impl — every state-changing method is ONE transaction (contract A8)
// ---------------------------------------------------------------------------

impl<P: PayloadProtector> RunStore for SqliteRunStore<P> {
    fn commit_invocation_start(
        &self,
        run_id: &str,
        prepared: &PreparedInvocation,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.unchecked_transaction().map_err(sql_err)?;
        // Single budget authority: read Step; refuse WITHOUT decrement at 0.
        let mut ledger = read_budget_tx(&tx, run_id)?;
        if ledger.step == 0 {
            return Err(StoreError::StepExhausted);
        }
        ledger.step -= 1;
        write_budget_tx(&tx, run_id, &ledger)?;
        // Node → Running.
        let node_id = &prepared.identity.node_id;
        set_node_state_tx(&tx, run_id, node_id, NodeState::Running)?;
        // Seal + persist the prepared invocation (A9 — never plaintext).
        seal_prepared_tx(&tx, &self.protector, run_id, node_id, prepared)?;
        // Write-ahead the Started event. `invocation_id` = canonical_hash(identity)
        // so it matches the receipt the executor will leave.
        let invocation_id = invocation_id_of(prepared)?;
        append_trace_tx(
            &tx,
            run_id,
            &TraceEvent::InvocationStarted { invocation_id },
        )?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn commit_invocation_result(
        &self,
        run_id: &str,
        node_id: &str,
        receipt: &ExecutionReceipt,
        decision: DecisionKind,
        new_state: NodeState,
        budget: &BudgetDelta,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.unchecked_transaction().map_err(sql_err)?;
        // Finished AND Decision in the SAME tx — closes the v1 split-crash gap.
        append_trace_tx(&tx, run_id, &TraceEvent::InvocationFinished(receipt.clone()))?;
        append_trace_tx(&tx, run_id, &TraceEvent::Decision(decision))?;
        set_node_state_tx(&tx, run_id, node_id, new_state)?;
        consume_budget(&tx, run_id, budget)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn commit_recovery_transition(
        &self,
        run_id: &str,
        node_id: &str,
        action: &RecoveryAction,
        budget: &BudgetDelta,
        new_state: NodeState,
        human: Option<&HumanRequest>,
        decision: DecisionKind,
        recovery_id: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.unchecked_transaction().map_err(sql_err)?;
        // Budget delta + Planned recovery + node state + optional human + Decision,
        // all atomic: a crash after this leaves a re-dispatchable Planned recovery
        // AND the matching budget spend (never one without the other).
        consume_budget(&tx, run_id, budget)?;
        upsert_pending_recovery_tx(
            &tx,
            run_id,
            recovery_id,
            node_id,
            action,
            RecoveryDispatchState::Planned,
        )?;
        set_node_state_tx(&tx, run_id, node_id, new_state)?;
        if let Some(req) = human {
            upsert_human_request_tx(&tx, run_id, node_id, req)?;
        }
        append_trace_tx(&tx, run_id, &TraceEvent::Decision(decision))?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn set_recovery_state(
        &self,
        run_id: &str,
        recovery_id: &str,
        state: RecoveryDispatchState,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let state_text = serde_json::to_string(&state).map_err(json_err)?;
        let affected = conn
            .execute(
                "UPDATE pending_recovery SET state = ?3 WHERE run_id = ?1 AND recovery_id = ?2",
                rusqlite::params![run_id, recovery_id, state_text],
            )
            .map_err(sql_err)?;
        if affected == 0 {
            return Err(StoreError::NotFound(format!(
                "pending_recovery {recovery_id} for run {run_id}"
            )));
        }
        Ok(())
    }

    fn load_prepared(
        &self,
        run_id: &str,
        node_id: &str,
    ) -> Result<Option<PreparedInvocation>, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let sealed = conn
            .query_row(
                "SELECT sealed, key_id, nonce, payload_hash FROM prepared
                 WHERE run_id = ?1 AND node_id = ?2",
                rusqlite::params![run_id, node_id],
                |row| {
                    Ok(EncryptedPayload {
                        ciphertext: row.get(0)?,
                        key_id: row.get(1)?,
                        nonce: row.get(2)?,
                        payload_hash: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(sql_err)?;
        let Some(sealed) = sealed else {
            return Ok(None);
        };
        let plaintext = self
            .protector
            .open(&sealed)
            .map_err(|e| StoreError::Io(format!("open: {e:?}")))?;
        let prepared: PreparedInvocation =
            serde_json::from_slice(&plaintext).map_err(json_err)?;
        Ok(Some(prepared))
    }

    fn snapshot(&self, run_id: &str) -> Result<RunSnapshot, StoreError> {
        let conn = self.conn.lock().expect("store mutex poisoned");

        // Node states.
        let mut node_states = std::collections::BTreeMap::new();
        {
            let mut stmt = conn
                .prepare("SELECT node_id, state FROM node_state WHERE run_id = ?1")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([run_id], |row| {
                    let node_id: String = row.get(0)?;
                    let state_text: String = row.get(1)?;
                    Ok((node_id, state_text))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (node_id, state_text) = row.map_err(sql_err)?;
                let state: NodeState =
                    serde_json::from_str(&state_text).map_err(json_err)?;
                node_states.insert(node_id, state);
            }
        }

        // Budget (default to empty ledger if never seeded — a fresh run snapshot).
        let budget = read_budget_tx(&conn, run_id).unwrap_or(BudgetLedger {
            step: 0,
            retrieval: 0,
            retry: 0,
            replan: 0,
        });

        // Suspensions = node ids with a persisted human request.
        let mut suspensions = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT node_id FROM human_request WHERE run_id = ?1 ORDER BY node_id")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([run_id], |row| row.get::<_, String>(0))
                .map_err(sql_err)?;
            for row in rows {
                suspensions.push(row.map_err(sql_err)?);
            }
        }

        // Pending recoveries.
        let mut pending_recoveries = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT recovery_id, parent_node_id, action, state FROM pending_recovery
                     WHERE run_id = ?1 ORDER BY recovery_id",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([run_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (recovery_id, parent_node_id, action_text, state_text) =
                    row.map_err(sql_err)?;
                let action: RecoveryAction =
                    serde_json::from_str(&action_text).map_err(json_err)?;
                let state: RecoveryDispatchState =
                    serde_json::from_str(&state_text).map_err(json_err)?;
                pending_recoveries.push(PendingRecovery {
                    recovery_id,
                    parent_node_id,
                    action,
                    state,
                });
            }
        }

        let graph_revision: i64 = conn
            .query_row(
                "SELECT graph_revision FROM run_meta WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or(0);

        Ok(RunSnapshot {
            run_id: run_id.to_string(),
            graph_revision: graph_revision as u32,
            node_states,
            budget,
            suspensions,
            pending_recoveries,
        })
    }

    fn recover_effect_state(
        &self,
        run_id: &str,
        invocation_id: &str,
        se: SideEffectClass,
    ) -> Result<EffectState, StoreError> {
        // Pure/ReadOnly never touch real money: a missing Finished is irrelevant.
        match se {
            SideEffectClass::Pure | SideEffectClass::ReadOnly => return Ok(EffectState::None),
            SideEffectClass::Reversible | SideEffectClass::Irreversible => {}
        }
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut started = false;
        let mut finished = false;
        {
            let mut stmt = conn
                .prepare("SELECT payload FROM trace WHERE run_id = ?1 ORDER BY commit_seq")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([run_id], |row| row.get::<_, String>(0))
                .map_err(sql_err)?;
            for row in rows {
                let payload = row.map_err(sql_err)?;
                let event: TraceEvent = serde_json::from_str(&payload).map_err(json_err)?;
                match event {
                    TraceEvent::InvocationStarted { invocation_id: id }
                        if id == invocation_id =>
                    {
                        started = true;
                    }
                    TraceEvent::InvocationFinished(receipt)
                        if receipt.invocation_id == invocation_id =>
                    {
                        finished = true;
                    }
                    _ => {}
                }
            }
        }
        // Started but never Finished on a write node = crash window → Unknown.
        if started && !finished {
            Ok(EffectState::Unknown)
        } else {
            Ok(EffectState::None)
        }
    }
}

/// `invocation_id = canonical_hash(&InvocationIdentity)` — delegates to the
/// single-source-of-truth method on `PreparedInvocation` so the store's
/// `InvocationStarted` event and every executor receipt use the SAME derivation.
fn invocation_id_of(prepared: &PreparedInvocation) -> Result<String, StoreError> {
    prepared
        .invocation_id()
        .map_err(|e| StoreError::Io(format!("canonical_hash: {e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use interpreter_protocol::approval::{
        EffectivePolicyDecision, HumanRequest, PolicyDecision, PolicySources,
    };
    use interpreter_protocol::budget::BudgetDelta;
    use interpreter_protocol::invocation::{
        ExecutionReceipt, ExecutorIdentity, ExecutorTarget, InvocationIdentity, NodeOutcome,
        PreparedInvocation, ToolIdentity,
    };
    use interpreter_protocol::traits::{CapabilityGrant, GrantEvidence};

    // ---- builders -------------------------------------------------------

    /// A unique temp-file DB path under the OS temp dir (closed file handles +
    /// WAL siblings are what the crash tests reopen). Uses nanos + a counter so
    /// parallel tests never collide.
    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!("sp_a_store_{tag}_{nanos}_{n}.sqlite"));
        dir
    }

    /// Remove a temp DB and its WAL/SHM siblings.
    fn cleanup(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    fn budget(step: u32) -> BudgetLedger {
        BudgetLedger {
            step,
            retrieval: 5,
            retry: 5,
            replan: 5,
        }
    }

    fn no_delta() -> BudgetDelta {
        BudgetDelta {
            step: 0,
            retrieval: 0,
            retry: 0,
            replan: 0,
        }
    }

    /// A `PreparedInvocation` whose `normalized_args` carry a known plaintext
    /// secret string so the seal test can assert it is absent from disk bytes.
    fn prepared(node_id: &str, tool_id: &str, secret_arg: &str) -> PreparedInvocation {
        let identity = InvocationIdentity {
            run_id: "run-1".into(),
            graph_revision: 1,
            node_id: node_id.into(),
            execution_generation: 0,
        };
        let grant = CapabilityGrant {
            target: ExecutorTarget::Tool(ToolIdentity {
                id: tool_id.into(),
                version: "1".into(),
            }),
            axes: vec![],
            evidence: GrantEvidence {
                system_hash: "s".into(),
                tenant_hash: "t".into(),
                user_hash: "u".into(),
                skill_hash: "k".into(),
                delegation_hash: "d".into(),
                environment_hash: "e".into(),
            },
        };
        PreparedInvocation {
            identity,
            executor: ExecutorTarget::Tool(ToolIdentity {
                id: tool_id.into(),
                version: "1".into(),
            }),
            normalized_args: serde_json::json!({ "api_key": secret_arg }),
            normalized_args_hash: "argsh".into(),
            grant,
            capability_grant_hash: "granth".into(),
            policy_decision: EffectivePolicyDecision {
                sources: PolicySources {
                    skill: PolicyDecision::Allow,
                    system: PolicyDecision::Allow,
                    tenant: PolicyDecision::Allow,
                    user: PolicyDecision::Allow,
                    tool: PolicyDecision::Allow,
                    environment: PolicyDecision::Allow,
                    taint: PolicyDecision::Allow,
                },
                final_decision: PolicyDecision::Allow,
                effective_approval: None,
            },
            policy_hash: "polh".into(),
            resolved_resource_claims: vec![],
            idempotency_key: Some("idem".into()),
            approval_subject: None,
            prepared_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(60),
            policy_epoch: 0,
            authority_epoch: 0,
            prepared_hash: "preph".into(),
        }
    }

    fn receipt_for(prep: &PreparedInvocation) -> ExecutionReceipt {
        ExecutionReceipt {
            invocation_id: invocation_id_of(prep).unwrap(),
            executor: ExecutorIdentity::Tool {
                id: "tool.x".into(),
                version: "1".into(),
            },
            attempt: 0,
            idempotency_key: prep.idempotency_key.clone(),
            effect_state: EffectState::Committed,
            outcome: NodeOutcome::Success(sample_envelope()),
            sub: None,
        }
    }

    fn sample_envelope() -> interpreter_protocol::data::DataEnvelope {
        use interpreter_protocol::data::{DataEnvelope, TrustLevel};
        DataEnvelope {
            value: serde_json::json!({"ok": true}),
            provenance: vec![],
            trust: TrustLevel::Trusted,
            taint: vec![],
            content_hash: "ch".into(),
            schema_id: None,
        }
    }

    /// Count trace rows whose decoded event matches a predicate.
    fn count_events<F: Fn(&TraceEvent) -> bool>(
        store: &SqliteRunStore<LocalKeyProtector>,
        run_id: &str,
        pred: F,
    ) -> usize {
        let conn = store.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT payload FROM trace WHERE run_id = ?1 ORDER BY commit_seq")
            .unwrap();
        let rows = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))
            .unwrap();
        let mut n = 0;
        for row in rows {
            let event: TraceEvent = serde_json::from_str(&row.unwrap()).unwrap();
            if pred(&event) {
                n += 1;
            }
        }
        n
    }

    // ---- commit_invocation_start ---------------------------------------

    #[test]
    fn start_decrements_step_exactly_once_and_persists_prepared_and_started() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        let prep = prepared("n1", "tool.write", "SECRET-XYZ");

        store.commit_invocation_start("run-1", &prep).unwrap();

        // Step decremented by exactly one.
        assert_eq!(store.read_budget("run-1").unwrap().step, 2);
        // Node → Running.
        let snap = store.snapshot("run-1").unwrap();
        assert_eq!(snap.node_states.get("n1"), Some(&NodeState::Running));
        // Exactly one Started.
        let started = count_events(&store, "run-1", |e| {
            matches!(e, TraceEvent::InvocationStarted { .. })
        });
        assert_eq!(started, 1);
        // Prepared is loadable.
        let loaded = store.load_prepared("run-1", "n1").unwrap().unwrap();
        assert_eq!(loaded, prep);
    }

    #[test]
    fn start_with_zero_step_errs_without_decrement_or_started() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(0)).unwrap();
        let prep = prepared("n1", "tool.write", "SECRET");

        let err = store.commit_invocation_start("run-1", &prep).unwrap_err();
        assert_eq!(err, StoreError::StepExhausted);
        // No decrement (still 0), no Started, no prepared row, node not Running.
        assert_eq!(store.read_budget("run-1").unwrap().step, 0);
        let started = count_events(&store, "run-1", |e| {
            matches!(e, TraceEvent::InvocationStarted { .. })
        });
        assert_eq!(started, 0);
        assert!(store.load_prepared("run-1", "n1").unwrap().is_none());
        let snap = store.snapshot("run-1").unwrap();
        assert_eq!(snap.node_states.get("n1"), None);
    }

    // ---- file-based crash window ---------------------------------------

    #[test]
    fn crash_after_start_irreversible_recovers_unknown_pure_none() {
        let path = temp_db_path("crash_start");
        let path_str = path.to_str().unwrap().to_string();
        let prep = prepared("nwrite", "tool.transfer", "ACCOUNT-1");
        let invocation_id;
        {
            // Real on-disk WAL store.
            let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
            store.seed_budget("run-1", budget(3)).unwrap();
            store.commit_invocation_start("run-1", &prep).unwrap();
            invocation_id = invocation_id_of(&prep).unwrap();
            // DROP the store/conn — simulate a crash with NO commit_invocation_result.
        }
        // Reopen the SAME file.
        let store2 = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        // Irreversible write node with Started but no Finished = Unknown.
        let st = store2
            .recover_effect_state("run-1", &invocation_id, SideEffectClass::Irreversible)
            .unwrap();
        assert_eq!(st, EffectState::Unknown);
        // Pure node = None regardless.
        let pure = store2
            .recover_effect_state("run-1", &invocation_id, SideEffectClass::Pure)
            .unwrap();
        assert_eq!(pure, EffectState::None);
        // Prepared survived the crash (loadable after reopen).
        let loaded = store2.load_prepared("run-1", "nwrite").unwrap().unwrap();
        assert_eq!(loaded, prep);
        cleanup(&path);
    }

    // ---- regression: completed write node must NOT be falsely Unknown -----
    //
    // Before the unification fix, `DefaultNodeExecutor::execute` derived
    // `invocation_id = canonical_hash(&ExecutorIdentity)` while the store's
    // `InvocationStarted` used `canonical_hash(&InvocationIdentity)`.  A
    // completed write node therefore had a Started event with identity-hash A
    // but the receipt carried executor-hash B; `recover_effect_state` saw
    // Started(A) without a matching Finished(A) and reported `Unknown` — even
    // though the node had cleanly committed.
    //
    // Now both sides derive `invocation_id = canonical_hash(&InvocationIdentity)`
    // via `PreparedInvocation::invocation_id()`, so the pairing is correct:
    // Started+Finished both carry the same id → `recover_effect_state` returns
    // `None` (no crash window).
    #[test]
    fn completed_write_node_is_not_falsely_unknown() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        let prep = prepared("nwrite", "tool.transfer", "ACCOUNT-REG");

        // Commit start: logs InvocationStarted{invocation_id = prep.invocation_id()}.
        store.commit_invocation_start("run-1", &prep).unwrap();

        // Build a receipt whose invocation_id also comes from prep.invocation_id()
        // (the single source of truth): this mirrors what DefaultNodeExecutor::execute
        // and all ToolHost implementations now do.
        let rcpt = ExecutionReceipt {
            invocation_id: invocation_id_of(&prep).unwrap(),
            executor: ExecutorIdentity::Tool {
                id: "tool.transfer".into(),
                version: "1".into(),
            },
            attempt: 0,
            idempotency_key: prep.idempotency_key.clone(),
            effect_state: EffectState::Committed,
            outcome: NodeOutcome::Success(sample_envelope()),
            sub: None,
        };

        // Commit result: logs InvocationFinished(rcpt) with the same invocation_id.
        store
            .commit_invocation_result(
                "run-1",
                "nwrite",
                &rcpt,
                DecisionKind::Pass,
                NodeState::Done,
                &no_delta(),
            )
            .unwrap();

        // recover_effect_state MUST return None: Started+Finished are paired →
        // no crash window → node completed cleanly.
        let invocation_id = invocation_id_of(&prep).unwrap();
        let state = store
            .recover_effect_state("run-1", &invocation_id, SideEffectClass::Irreversible)
            .unwrap();
        assert_eq!(
            state,
            EffectState::None,
            "a COMPLETED write node (Started+Finished paired) must NOT be reported Unknown"
        );
    }

    // ---- commit_invocation_result --------------------------------------

    #[test]
    fn result_writes_finished_and_decision_and_state_atomically_after_reopen() {
        let path = temp_db_path("result");
        let path_str = path.to_str().unwrap().to_string();
        let prep = prepared("n1", "tool.write", "SECRET");
        let rcpt = receipt_for(&prep);
        {
            let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
            store.seed_budget("run-1", budget(3)).unwrap();
            store.commit_invocation_start("run-1", &prep).unwrap();
            store
                .commit_invocation_result(
                    "run-1",
                    "n1",
                    &rcpt,
                    DecisionKind::Pass,
                    NodeState::Done,
                    &BudgetDelta {
                        step: 0,
                        retrieval: 1,
                        retry: 0,
                        replan: 0,
                    },
                )
                .unwrap();
        }
        let store2 = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        // All three present together.
        let finished = count_events(&store2, "run-1", |e| {
            matches!(e, TraceEvent::InvocationFinished(_))
        });
        let decision = count_events(&store2, "run-1", |e| {
            matches!(e, TraceEvent::Decision(DecisionKind::Pass))
        });
        assert_eq!(finished, 1, "Finished present");
        assert_eq!(decision, 1, "Decision present in SAME tx");
        let snap = store2.snapshot("run-1").unwrap();
        assert_eq!(snap.node_states.get("n1"), Some(&NodeState::Done));
        // Budget delta applied (retrieval 5 -> 4); step untouched by result delta.
        assert_eq!(snap.budget.retrieval, 4);
        cleanup(&path);
    }

    // ---- commit_recovery_transition ------------------------------------

    #[test]
    fn recovery_transition_atomic_planned_and_budget_survive_reopen() {
        let path = temp_db_path("recovery");
        let path_str = path.to_str().unwrap().to_string();
        let action = RecoveryAction::QueryInvocationStatus {
            invocation_id: "inv-1".into(),
        };
        {
            let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
            store.seed_budget("run-1", budget(3)).unwrap();
            store
                .commit_recovery_transition(
                    "run-1",
                    "n1",
                    &action,
                    &BudgetDelta {
                        step: 0,
                        retrieval: 0,
                        retry: 1,
                        replan: 0,
                    },
                    NodeState::Suspended,
                    None,
                    DecisionKind::NeedsRecovery,
                    "rec-1",
                )
                .unwrap();
            // crash: drop store with no further progress.
        }
        let store2 = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        let snap = store2.snapshot("run-1").unwrap();
        // Planned recovery survives reopen → caller re-dispatches.
        assert_eq!(snap.pending_recoveries.len(), 1);
        let pr = &snap.pending_recoveries[0];
        assert_eq!(pr.recovery_id, "rec-1");
        assert_eq!(pr.state, RecoveryDispatchState::Planned);
        assert_eq!(pr.action, action);
        // Budget delta reflected (retry 5 -> 4) — no "spent but no record".
        assert_eq!(snap.budget.retry, 4);
        assert_eq!(snap.node_states.get("n1"), Some(&NodeState::Suspended));
        cleanup(&path);
    }

    #[test]
    fn recovery_transition_with_human_records_suspension() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        let human = HumanRequest::Decision {
            invocation_id: "inv-1".into(),
            reason: "needs human".into(),
        };
        store
            .commit_recovery_transition(
                "run-1",
                "n1",
                &RecoveryAction::RequestHumanDecision {
                    reason: "x".into(),
                },
                &no_delta(),
                NodeState::Suspended,
                Some(&human),
                DecisionKind::NeedsRecovery,
                "rec-h",
            )
            .unwrap();
        let snap = store.snapshot("run-1").unwrap();
        assert_eq!(snap.suspensions, vec!["n1".to_string()]);
    }

    #[test]
    fn set_recovery_state_updates_planned_to_started() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        store
            .commit_recovery_transition(
                "run-1",
                "n1",
                &RecoveryAction::Reretrieve,
                &no_delta(),
                NodeState::Running,
                None,
                DecisionKind::NeedsRecovery,
                "rec-1",
            )
            .unwrap();
        store
            .set_recovery_state("run-1", "rec-1", RecoveryDispatchState::Started)
            .unwrap();
        let snap = store.snapshot("run-1").unwrap();
        assert_eq!(
            snap.pending_recoveries[0].state,
            RecoveryDispatchState::Started
        );
        // Unknown recovery id → NotFound.
        assert!(matches!(
            store.set_recovery_state("run-1", "nope", RecoveryDispatchState::Started),
            Err(StoreError::NotFound(_))
        ));
    }

    // ---- snapshot round-trip -------------------------------------------

    #[test]
    fn snapshot_round_trips_states_budget_recoveries_suspensions() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(7)).unwrap();
        let prep = prepared("n1", "tool.write", "SECRET");
        store.commit_invocation_start("run-1", &prep).unwrap();
        let human = HumanRequest::Decision {
            invocation_id: "inv".into(),
            reason: "r".into(),
        };
        store
            .commit_recovery_transition(
                "run-1",
                "n2",
                &RecoveryAction::Reretrieve,
                &no_delta(),
                NodeState::Suspended,
                Some(&human),
                DecisionKind::NeedsRecovery,
                "rec-1",
            )
            .unwrap();
        let snap = store.snapshot("run-1").unwrap();
        assert_eq!(snap.node_states.get("n1"), Some(&NodeState::Running));
        assert_eq!(snap.node_states.get("n2"), Some(&NodeState::Suspended));
        assert_eq!(snap.budget.step, 6); // start decremented one
        assert_eq!(snap.pending_recoveries.len(), 1);
        assert_eq!(snap.suspensions, vec!["n2".to_string()]);
    }

    // ---- A9: prepared payloads sealed on disk --------------------------

    #[test]
    fn prepared_payload_is_sealed_no_plaintext_on_disk() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        let secret = "TOP-SECRET-API-KEY-9999";
        let prep = prepared("n1", "tool.special-tool-id", secret);
        store.commit_invocation_start("run-1", &prep).unwrap();

        // Raw sealed bytes must NOT contain the plaintext secret or the tool id.
        let conn = store.conn.lock().unwrap();
        let sealed: Vec<u8> = conn
            .query_row(
                "SELECT sealed FROM prepared WHERE run_id = ?1 AND node_id = ?2",
                rusqlite::params!["run-1", "n1"],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        let hay = String::from_utf8_lossy(&sealed);
        assert!(
            !hay.contains(secret),
            "secret arg leaked into sealed bytes"
        );
        assert!(
            !hay.contains("tool.special-tool-id"),
            "tool id leaked into sealed bytes"
        );
        // ...but load_prepared returns the correct object.
        let loaded = store.load_prepared("run-1", "n1").unwrap().unwrap();
        assert_eq!(loaded, prep);
    }

    // ---- per-run monotone commit_seq -----------------------------------

    #[test]
    fn commit_seq_is_monotone_per_run_and_independent_across_runs() {
        let store = SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-a", budget(5)).unwrap();
        store.seed_budget("run-b", budget(5)).unwrap();
        store
            .commit_invocation_start("run-a", &prepared("n1", "t", "s"))
            .unwrap();
        store
            .commit_invocation_start("run-a", &prepared("n2", "t", "s"))
            .unwrap();
        store
            .commit_invocation_start("run-b", &prepared("n1", "t", "s"))
            .unwrap();

        let conn = store.conn.lock().unwrap();
        let seqs_a: Vec<i64> = {
            let mut stmt = conn
                .prepare("SELECT commit_seq FROM trace WHERE run_id='run-a' ORDER BY commit_seq")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let seqs_b: Vec<i64> = {
            let mut stmt = conn
                .prepare("SELECT commit_seq FROM trace WHERE run_id='run-b' ORDER BY commit_seq")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        // run-a got 0,1; run-b independently restarted at 0.
        assert_eq!(seqs_a, vec![0, 1]);
        assert_eq!(seqs_b, vec![0]);
    }
}
