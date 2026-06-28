//! Owner-aware resource lock table — contract A10.
//!
//! Many lock keys (`account:600519.SH`, `file:X`) are only known after parameter
//! binding, so the interpreter resolves `ResolvedResourceClaim`s and asks the
//! `LockTable` to hold them across a node body. The table is **owner-aware**: the
//! owner is a stable invocation identity string (the interpreter passes
//! `prepared.prepared_hash`), so re-acquiring the same key as the same owner is
//! idempotent and a node never deadlocks against itself.
//!
//! The primary API is [`LockTable::with_claims`]: it acquires ALL claims
//! all-or-nothing in sorted-key order (deadlock-free), runs the supplied future,
//! then releases ONLY this owner's holds. Release is guaranteed on every path —
//! early return, error, or panic — because the holds live in a [`LockLease`]
//! whose `Drop` releases them. The table is backed by `Arc<Mutex<Inner>>` so the
//! `Drop` can run even while the body future is unwinding.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use interpreter_protocol::graph::{AccessMode, ResolvedResourceClaim};

/// A lock could not be acquired because it conflicts with an existing holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockError {
    /// The given resource key conflicts with an existing holder (a writer, or —
    /// for an `ExclusiveWrite` request — any reader) owned by someone else.
    Conflict { key: String },
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::Conflict { key } => write!(f, "resource lock conflict on key `{key}`"),
        }
    }
}

impl std::error::Error for LockError {}

/// Per-resource-key holders: at most one writer (by owner) plus a set of reader
/// owners. The two are mutually exclusive across DIFFERENT owners; the same owner
/// may appear as the writer (a re-acquire as reader by the writer-owner is a
/// no-op — the exclusive hold already covers reads).
#[derive(Default)]
struct KeyState {
    writer: Option<String>,
    readers: HashSet<String>,
}

impl KeyState {
    fn is_empty(&self) -> bool {
        self.writer.is_none() && self.readers.is_empty()
    }
}

/// The shared, mutex-guarded table state.
#[derive(Default)]
struct Inner {
    keys: BTreeMap<String, KeyState>,
}

/// Owner-aware lock table (contract A10). Cheap to clone (`Arc` inside).
#[derive(Clone, Default)]
pub struct LockTable {
    inner: Arc<Mutex<Inner>>,
}

/// A merged claim: at most one access mode per key for a single owner, with
/// `ExclusiveWrite` superseding `SharedRead` when a key is claimed twice.
fn merge_claims(claims: &[ResolvedResourceClaim]) -> BTreeMap<String, AccessMode> {
    let mut merged: BTreeMap<String, AccessMode> = BTreeMap::new();
    for claim in claims {
        let entry = merged.entry(claim.key.clone()).or_insert(claim.access);
        // ExclusiveWrite supersedes SharedRead so the same owner is never both
        // reader and writer on one key.
        if claim.access == AccessMode::ExclusiveWrite {
            *entry = AccessMode::ExclusiveWrite;
        }
    }
    merged
}

impl LockTable {
    /// A fresh, empty table.
    pub fn new() -> Self {
        LockTable::default()
    }

    /// Acquire all `claims` for `owner` (all-or-nothing, sorted-key order), run
    /// `f().await`, then release ONLY this owner's holds — on every path. If the
    /// body future panics, the [`LockLease`] guard's `Drop` still releases.
    pub async fn with_claims<F, Fut, R>(
        &self,
        owner: &str,
        claims: &[ResolvedResourceClaim],
        f: F,
    ) -> Result<R, LockError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = R>,
    {
        // `_lease` releases on Drop, so an early return / panic inside the awaited
        // future still frees this owner's holds.
        let _lease = self.try_acquire(owner, claims)?;
        Ok(f().await)
    }

    /// Manual acquire: all-or-nothing, returns a [`LockLease`] guard that releases
    /// on `Drop` (or explicit `release()`). Prefer [`with_claims`] — this exists
    /// for callers that must interleave their own control flow, but it is still
    /// `Drop`-safe (it never leaks on early return).
    ///
    /// [`with_claims`]: LockTable::with_claims
    pub fn try_acquire(
        &self,
        owner: &str,
        claims: &[ResolvedResourceClaim],
    ) -> Result<LockLease, LockError> {
        let merged = merge_claims(claims);
        let mut inner = self.inner.lock().expect("lock table mutex poisoned");

        // Phase 1: check EVERY merged claim for conflict first (sorted by key via
        // BTreeMap iteration) — acquire nothing if any conflicts.
        for (key, access) in &merged {
            if conflicts(&inner.keys, key, *access, owner) {
                return Err(LockError::Conflict { key: key.clone() });
            }
        }

        // Phase 2: no conflicts — acquire all.
        for (key, access) in &merged {
            let state = inner.keys.entry(key.clone()).or_default();
            match access {
                AccessMode::ExclusiveWrite => {
                    state.writer = Some(owner.to_string());
                    // The writer-owner does not also need a reader entry.
                    state.readers.remove(owner);
                }
                AccessMode::SharedRead => {
                    // If this owner already holds the writer slot, the exclusive
                    // hold already covers reads — do not add a redundant reader.
                    if state.writer.as_deref() != Some(owner) {
                        state.readers.insert(owner.to_string());
                    }
                }
            }
        }

        Ok(LockLease {
            table: Arc::clone(&self.inner),
            owner: owner.to_string(),
            keys: merged.keys().cloned().collect(),
            released: false,
        })
    }
}

/// True if acquiring `access` on `key` for `owner` conflicts with an existing
/// holder owned by SOMEONE ELSE. Re-acquiring as the same owner never conflicts.
fn conflicts(
    keys: &BTreeMap<String, KeyState>,
    key: &str,
    access: AccessMode,
    owner: &str,
) -> bool {
    let Some(state) = keys.get(key) else {
        return false;
    };
    let foreign_writer = matches!(&state.writer, Some(writer) if writer != owner);
    match access {
        // ExclusiveWrite conflicts with any writer OR any reader other than self.
        AccessMode::ExclusiveWrite => {
            foreign_writer || state.readers.iter().any(|reader| reader != owner)
        }
        // SharedRead conflicts only with a writer other than self.
        AccessMode::SharedRead => foreign_writer,
    }
}

/// RAII guard for one owner's acquired holds. `release()` and `Drop` both free
/// ONLY this owner's entries for the keys it acquired; another owner's holds on
/// the same keys are untouched.
pub struct LockLease {
    table: Arc<Mutex<Inner>>,
    owner: String,
    keys: Vec<String>,
    released: bool,
}

impl LockLease {
    /// Release this owner's holds now (idempotent). `Drop` also calls this.
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        // A poisoned mutex during unwind must not double-panic; recover the guard.
        let mut inner = match self.table.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for key in &self.keys {
            if let Some(state) = inner.keys.get_mut(key) {
                if state.writer.as_deref() == Some(self.owner.as_str()) {
                    state.writer = None;
                }
                state.readers.remove(&self.owner);
                if state.is_empty() {
                    inner.keys.remove(key);
                }
            }
        }
    }
}

impl Drop for LockLease {
    fn drop(&mut self) {
        self.release();
    }
}

impl std::fmt::Debug for LockLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockLease")
            .field("owner", &self.owner)
            .field("keys", &self.keys)
            .field("released", &self.released)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(key: &str) -> ResolvedResourceClaim {
        ResolvedResourceClaim {
            key: key.into(),
            access: AccessMode::SharedRead,
        }
    }
    fn write(key: &str) -> ResolvedResourceClaim {
        ResolvedResourceClaim {
            key: key.into(),
            access: AccessMode::ExclusiveWrite,
        }
    }

    /// Inspect helper: is `key` currently held by anyone?
    fn held(table: &LockTable, key: &str) -> bool {
        table.inner.lock().unwrap().keys.contains_key(key)
    }

    #[test]
    fn two_shared_readers_coexist() {
        let table = LockTable::new();
        let _a = table.try_acquire("ownerA", &[read("acct:1")]).unwrap();
        let _b = table.try_acquire("ownerB", &[read("acct:1")]).unwrap();
        // Both held: state has two readers.
        let inner = table.inner.lock().unwrap();
        let state = inner.keys.get("acct:1").unwrap();
        assert_eq!(state.readers.len(), 2);
        assert!(state.writer.is_none());
    }

    #[test]
    fn releasing_one_reader_keeps_the_other_held() {
        let table = LockTable::new();
        let lease_a = table.try_acquire("ownerA", &[read("acct:1")]).unwrap();
        let _b = table.try_acquire("ownerB", &[read("acct:1")]).unwrap();
        drop(lease_a); // ownerA gone, ownerB still holds the read.
        let inner = table.inner.lock().unwrap();
        let state = inner.keys.get("acct:1").unwrap();
        assert_eq!(state.readers.len(), 1);
        assert!(state.readers.contains("ownerB"));
    }

    #[test]
    fn exclusive_write_conflicts_with_held_read() {
        let table = LockTable::new();
        let _reader = table.try_acquire("ownerA", &[read("acct:1")]).unwrap();
        let err = table.try_acquire("ownerB", &[write("acct:1")]).unwrap_err();
        assert_eq!(
            err,
            LockError::Conflict {
                key: "acct:1".into()
            }
        );
    }

    #[test]
    fn shared_read_conflicts_with_held_write() {
        let table = LockTable::new();
        let _writer = table.try_acquire("ownerA", &[write("acct:1")]).unwrap();
        let err = table.try_acquire("ownerB", &[read("acct:1")]).unwrap_err();
        assert_eq!(
            err,
            LockError::Conflict {
                key: "acct:1".into()
            }
        );
    }

    #[test]
    fn duplicate_keys_merge_exclusive_wins() {
        let table = LockTable::new();
        // Same owner claims acct:1 as BOTH read and write — must merge to a single
        // ExclusiveWrite so the owner is not both reader and writer.
        let _lease = table
            .try_acquire("ownerA", &[read("acct:1"), write("acct:1")])
            .unwrap();
        let inner = table.inner.lock().unwrap();
        let state = inner.keys.get("acct:1").unwrap();
        assert_eq!(state.writer.as_deref(), Some("ownerA"));
        assert!(
            state.readers.is_empty(),
            "merged owner must not also be a reader"
        );
    }

    #[test]
    fn all_or_nothing_leaves_first_key_free_when_second_conflicts() {
        let table = LockTable::new();
        // ownerB holds a write on `b`.
        let _b = table.try_acquire("ownerB", &[write("b")]).unwrap();
        // ownerA wants [a, b]; b conflicts → acquire nothing, `a` stays free.
        let err = table
            .try_acquire("ownerA", &[write("a"), write("b")])
            .unwrap_err();
        assert_eq!(err, LockError::Conflict { key: "b".into() });
        assert!(!held(&table, "a"), "all-or-nothing: `a` must stay free");
    }

    #[test]
    fn reacquire_same_key_same_owner_is_idempotent() {
        let table = LockTable::new();
        let _first = table.try_acquire("ownerA", &[write("acct:1")]).unwrap();
        // Same owner re-acquires the same exclusive key: no self-conflict.
        let _second = table.try_acquire("ownerA", &[write("acct:1")]).unwrap();
        let inner = table.inner.lock().unwrap();
        assert_eq!(
            inner.keys.get("acct:1").unwrap().writer.as_deref(),
            Some("ownerA")
        );
    }

    #[test]
    fn owner_x_cannot_release_owner_y_lock() {
        let table = LockTable::new();
        let _y = table.try_acquire("ownerY", &[write("acct:1")]).unwrap();
        // ownerX acquires a DIFFERENT key, then drops — must not touch ownerY's.
        let x = table.try_acquire("ownerX", &[write("acct:2")]).unwrap();
        drop(x);
        assert!(held(&table, "acct:1"), "ownerY's lock must survive ownerX drop");
        // And ownerX could never have been holding acct:1 to release it: even a
        // lease whose key list does not include acct:1 leaves it intact (shown
        // above). ownerY still holds it exclusively.
        let inner = table.inner.lock().unwrap();
        assert_eq!(
            inner.keys.get("acct:1").unwrap().writer.as_deref(),
            Some("ownerY")
        );
    }

    #[tokio::test]
    async fn with_claims_releases_after_body() {
        let table = LockTable::new();
        let out = table
            .with_claims("ownerA", &[write("acct:1")], || async { 42 })
            .await
            .unwrap();
        assert_eq!(out, 42);
        assert!(!held(&table, "acct:1"), "lock must be free after with_claims");
    }

    #[tokio::test]
    async fn with_claims_conflict_returns_err_without_acquiring() {
        let table = LockTable::new();
        let _held = table.try_acquire("ownerB", &[write("acct:1")]).unwrap();
        let result = table
            .with_claims("ownerA", &[write("acct:1")], || async { 1 })
            .await;
        assert_eq!(
            result.err(),
            Some(LockError::Conflict {
                key: "acct:1".into()
            })
        );
    }

    #[test]
    fn panicking_body_in_with_claims_still_releases() {
        // Run with_claims on a single-thread runtime, catch the unwind, then
        // assert the lock is free — proving Drop ran during the panic.
        let table = LockTable::new();
        let table_for_closure = table.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                table_for_closure
                    .with_claims("ownerA", &[write("acct:1")], || async {
                        panic!("body blew up");
                    })
                    .await
                    .map(|_: ()| ())
            })
        }));
        assert!(outcome.is_err(), "the panic must propagate");
        assert!(
            !held(&table, "acct:1"),
            "lock must be released even when the body panics"
        );
    }
}
