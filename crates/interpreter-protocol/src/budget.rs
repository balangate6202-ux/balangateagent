//! Budget ledger value type — spec §2.5, plan §A8.
//!
//! Four budget classes. `consume` does a local check: a class running out only
//! forbids that class of action (caller falls to the next recovery path); ONLY
//! `Step` exhaustion is global termination. `carve` narrows a child ledger
//! (child ≤ parent remaining; parent deducted up-front). `settle` returns the
//! child's remainder unconditionally — fail-closed crash safety relies on
//! `settle` NOT running (a dead process can't return budget), so implementers
//! must NOT put a "crash branch" inside `settle` (plan §A8 / spec §2.5).

use serde::{Deserialize, Serialize};

/// Which budget pool an action draws from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BudgetKind {
    Step,
    Retrieval,
    Retry,
    Replan,
}

/// A budget pool ran out. `kind` says which (only `Step` is globally terminal).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetExhausted {
    pub kind: BudgetKind,
    pub requested: u32,
    pub remaining: u32,
}

/// The four-pool budget ledger (a value type; the authoritative copy lives in the
/// `RunStore`, not in memory — plan §A8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLedger {
    pub step: u32,
    pub retrieval: u32,
    pub retry: u32,
    pub replan: u32,
}

impl BudgetLedger {
    /// Read-only remaining amount for a pool.
    fn pool(&self, kind: BudgetKind) -> u32 {
        match kind {
            BudgetKind::Step => self.step,
            BudgetKind::Retrieval => self.retrieval,
            BudgetKind::Retry => self.retry,
            BudgetKind::Replan => self.replan,
        }
    }

    fn pool_mut(&mut self, kind: BudgetKind) -> &mut u32 {
        match kind {
            BudgetKind::Step => &mut self.step,
            BudgetKind::Retrieval => &mut self.retrieval,
            BudgetKind::Retry => &mut self.retry,
            BudgetKind::Replan => &mut self.replan,
        }
    }

    /// Consume `amount` from `kind`. Local check: a pool with insufficient balance
    /// returns `Err` (caller tries the next recovery path); no partial deduction.
    pub fn consume(&mut self, kind: BudgetKind, amount: u32) -> Result<(), BudgetExhausted> {
        let remaining = self.pool(kind);
        if remaining < amount {
            return Err(BudgetExhausted {
                kind,
                requested: amount,
                remaining,
            });
        }
        *self.pool_mut(kind) = remaining - amount;
        Ok(())
    }

    /// Carve a child ledger out of this (parent) ledger. Every child pool must be
    /// ≤ the parent's remaining; on success the parent is deducted by the child's
    /// amounts. Fail-closed: any over-request rejects the WHOLE carve (no partial
    /// deduction), so a child can never exceed its parent.
    pub fn carve(&mut self, child: BudgetLedger) -> Result<BudgetLedger, BudgetExhausted> {
        // Validate every pool before mutating anything.
        for kind in [
            BudgetKind::Step,
            BudgetKind::Retrieval,
            BudgetKind::Retry,
            BudgetKind::Replan,
        ] {
            let want = child.pool(kind);
            let have = self.pool(kind);
            if want > have {
                return Err(BudgetExhausted {
                    kind,
                    requested: want,
                    remaining: have,
                });
            }
        }
        self.step -= child.step;
        self.retrieval -= child.retrieval;
        self.retry -= child.retry;
        self.replan -= child.replan;
        Ok(child)
    }

    /// Unconditionally add a child's remaining balance back to this parent. Crash
    /// safety relies on this NOT running on a dead process — do NOT add a "crash
    /// branch" here (see module docs / plan §A8).
    pub fn settle(&mut self, child_remaining: BudgetLedger) {
        self.step += child_remaining.step;
        self.retrieval += child_remaining.retrieval;
        self.retry += child_remaining.retry;
        self.replan += child_remaining.replan;
    }
}

/// A delta applied to the authoritative budget inside a store transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetDelta {
    pub step: u32,
    pub retrieval: u32,
    pub retry: u32,
    pub replan: u32,
}

/// Abnormal termination reasons (Completed is a `RunStatus`, not here).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Termination {
    StepExhausted,
    ApprovalDenied,
    Unrecoverable(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(step: u32, retrieval: u32, retry: u32, replan: u32) -> BudgetLedger {
        BudgetLedger {
            step,
            retrieval,
            retry,
            replan,
        }
    }

    #[test]
    fn consume_local_exhaustion_returns_err_without_deduction() {
        let mut l = ledger(0, 5, 5, 5);
        let err = l.consume(BudgetKind::Step, 1).unwrap_err();
        assert_eq!(err.kind, BudgetKind::Step);
        assert_eq!(err.remaining, 0);
        // No partial deduction; other pools untouched.
        assert_eq!(l, ledger(0, 5, 5, 5));
    }

    #[test]
    fn consume_deducts_when_available() {
        let mut l = ledger(10, 0, 0, 0);
        l.consume(BudgetKind::Step, 3).unwrap();
        assert_eq!(l.step, 7);
    }

    #[test]
    fn carve_narrows_child_and_deducts_parent() {
        let mut parent = ledger(10, 4, 4, 2);
        let child = parent.carve(ledger(3, 2, 1, 0)).unwrap();
        assert_eq!(child, ledger(3, 2, 1, 0));
        assert_eq!(parent, ledger(7, 2, 3, 2));
    }

    #[test]
    fn carve_rejects_over_parent_with_no_deduction() {
        let mut parent = ledger(5, 5, 5, 5);
        let err = parent.carve(ledger(6, 0, 0, 0)).unwrap_err();
        assert_eq!(err.kind, BudgetKind::Step);
        // Whole carve rejected; parent unchanged.
        assert_eq!(parent, ledger(5, 5, 5, 5));
    }

    #[test]
    fn settle_returns_remaining_to_parent() {
        let mut parent = ledger(7, 2, 3, 2);
        parent.settle(ledger(1, 1, 0, 0));
        assert_eq!(parent, ledger(8, 3, 3, 2));
    }

    #[test]
    fn carve_then_settle_round_trips_when_unspent() {
        let mut parent = ledger(10, 4, 4, 2);
        let child = parent.carve(ledger(3, 2, 1, 0)).unwrap();
        // Child spends nothing; settling the full child restores the parent.
        parent.settle(child);
        assert_eq!(parent, ledger(10, 4, 4, 2));
    }
}
