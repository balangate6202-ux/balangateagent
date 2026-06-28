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
use interpreter_protocol::graph::NodeState;
use interpreter_protocol::invocation::PreparedInvocation;
use interpreter_protocol::recovery::{RecoveryAction, RecoveryDispatchState};
use interpreter_protocol::trace::TraceEvent;
use interpreter_protocol::traits::{EncryptedPayload, PayloadProtector, StoreError};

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
                graph            TEXT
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
            ",
        )
        .map_err(sql_err)?;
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

