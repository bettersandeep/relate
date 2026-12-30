use std::sync::Arc;

use super::*;

/// One reservation quantum, so pool sizes read as quanta.
const Q: u64 = CHARGE_QUANTUM_BYTES;

struct LocalPool {
    capacity: u64,
    reserved: crate::atomic64::AtomicU64,
}

impl LocalPool {
    fn reserved(&self) -> u64 {
        self.reserved.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl PeakPool for LocalPool {
    fn try_grow(&self, extra: u64) -> bool {
        let mut current = self.reserved();
        loop {
            let Some(next) = current.checked_add(extra) else {
                return false;
            };
            if next > self.capacity {
                return false;
            }
            match self.reserved.compare_exchange_weak(
                current,
                next,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(now) => current = now,
            }
        }
    }

    fn release(&self, amount: u64) {
        if amount > 0 {
            self.reserved
                .fetch_sub(amount, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn open_pool(capacity: u64, reserved: u64) -> (Arc<LocalPool>, TokenLedger) {
    let pool = Arc::new(LocalPool {
        capacity,
        reserved: crate::atomic64::AtomicU64::new(0),
    });
    assert!(pool.try_grow(reserved));
    let ledger = TokenLedger::new(capacity, reserved, pool.clone());
    (pool, ledger)
}

#[test]
fn charges_are_a_noop_without_a_ledger() {
    let charge = WorkspaceCharge::retain(1_000_000).unwrap();
    assert_eq!(charge.bytes(), 1_000_000);
    drop(charge);
    assert!(poll().is_ok());
    assert!(current_receipt(TokenOutcome::Success).is_none());
    assert!(workspace_meter().is_none());
    assert!(available_headroom().is_none());
    peak_hold(peak_families::SORT);
}

#[test]
fn peak_families_keep_their_selector_spellings() {
    // `RELATE_PEAK_HOLD_FAMILY` values the load-test harness passes.
    assert_eq!(peak_families::AGGREGATION, "aggregation");
    assert_eq!(peak_families::EXPAND, "expand");
    assert_eq!(peak_families::SORT, "sort");
    assert_eq!(peak_families::CREATE, "create");
}

#[test]
fn workspace_high_water_survives_a_shrink() {
    let (pool, mut ledger) = open_pool(100 * Q, Q);
    with_installed_ledger(&mut ledger, || {
        let mut charge = WorkspaceCharge::retain(Q + 1).unwrap();
        assert_eq!(workspace_meter(), Some((Q + 1, Q + 1, 2 * Q)));
        assert_eq!(pool.reserved(), 2 * Q);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            2 * Q
        );
        charge.resize(1).unwrap();
        assert_eq!(workspace_meter(), Some((1, Q + 1, Q)));
        assert_eq!(pool.reserved(), Q);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            2 * Q
        );
        drop(charge);
        assert_eq!(workspace_meter(), Some((0, Q + 1, 0)));
        assert_eq!(pool.reserved(), 0);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            2 * Q
        );
    });
    drop(ledger);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn admission_reservation_holds_until_the_live_workspace_passes_it() {
    let (pool, mut ledger) = open_pool(100 * Q, 5 * Q);
    with_installed_ledger(&mut ledger, || {
        {
            let charge = WorkspaceCharge::retain(1).unwrap();
            assert_eq!(pool.reserved(), 5 * Q);
            assert_eq!(workspace_meter().unwrap().2, 5 * Q);
            drop(charge);
            assert_eq!(pool.reserved(), 5 * Q);
        }

        let mut charge = WorkspaceCharge::retain(5 * Q + 1).unwrap();
        assert_eq!(pool.reserved(), 6 * Q);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            6 * Q
        );
        charge.resize(1).unwrap();
        assert_eq!(pool.reserved(), Q);
        assert_eq!(workspace_meter().unwrap().2, Q);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            6 * Q
        );
        drop(charge);
        assert_eq!(pool.reserved(), 0);
    });
    drop(ledger);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn calibration_hold_claims_once_after_target() {
    let (_pool, mut ledger) = open_pool(100 * Q, Q);
    assert!(ledger.claim_peak_hold(2 * Q).is_none());
    {
        with_installed_ledger(&mut ledger, || {
            let _charge = WorkspaceCharge::retain(Q + 1).unwrap();
            assert_eq!(
                with_ledger(|active| active.claim_peak_hold(2 * Q)).flatten(),
                Some((2 * Q, 2 * Q, Q + 1))
            );
            assert!(with_ledger(|active| active.claim_peak_hold(2 * Q))
                .flatten()
                .is_none());
        });
    }
    assert!(ledger.claim_peak_hold(2 * Q).is_none());
}

#[test]
fn capacity_failure_does_not_change_the_workspace() {
    let (pool, mut ledger) = open_pool(Q, Q);
    with_installed_ledger(&mut ledger, || {
        let err = WorkspaceCharge::retain(Q + 1).unwrap_err();
        assert!(err
            .to_string()
            .contains("concurrent-logical-workspace-limit"));
        assert_eq!(workspace_meter(), Some((0, 0, Q)));
        assert_eq!(pool.reserved(), Q);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            0
        );
    });
}

#[test]
#[should_panic(expected = "token ledger reentered")]
fn a_pool_callback_cannot_reborrow_the_ledger() {
    struct Reentering;

    impl PeakPool for Reentering {
        fn try_grow(&self, _extra: u64) -> bool {
            let _ = workspace_meter();
            true
        }

        fn release(&self, _amount: u64) {}
    }

    let mut ledger = TokenLedger::new(100, 0, Arc::new(Reentering));
    with_installed_ledger(&mut ledger, || {
        let _ = WorkspaceCharge::retain(1);
    });
}

#[test]
fn a_panic_inside_the_pool_releases_the_ledger_borrow() {
    struct Boom;

    impl PeakPool for Boom {
        fn try_grow(&self, _extra: u64) -> bool {
            panic!("grow failed");
        }

        fn release(&self, _amount: u64) {}
    }

    let mut ledger = TokenLedger::new(100, 0, Arc::new(Boom));
    with_installed_ledger(&mut ledger, || {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = WorkspaceCharge::retain(1);
        }));
        assert!(caught.is_err());
        assert_eq!(workspace_meter(), Some((0, 0, 0)));
    });
}

#[test]
fn peak_bytes_round_up_to_one_quantum() {
    assert_eq!(rounded_logical_bytes(0), 0);
    assert_eq!(rounded_logical_bytes(1), Q);
    assert_eq!(rounded_logical_bytes(Q), Q);
    assert_eq!(rounded_logical_bytes(Q + 1), 2 * Q);
    assert_eq!(admission_tail(0), 0);
    assert_eq!(admission_tail(8), 1);
    assert_eq!(admission_tail(89_100), 11_137);
}

#[test]
fn try_retain_with_reserves_and_releases_on_drop() {
    let (pool, mut ledger) = open_pool(4 * Q, 0);
    with_installed_ledger(&mut ledger, || {
        {
            let charge = WorkspaceCharge::try_retain_with(|| 2 * Q).expect("fits in pool");
            assert_eq!(charge.bytes(), 2 * Q);
            assert_eq!(workspace_meter(), Some((2 * Q, 2 * Q, 2 * Q)));
            assert_eq!(pool.reserved(), 2 * Q);
        }
        assert_eq!(workspace_meter(), Some((0, 2 * Q, 0)));
        assert_eq!(pool.reserved(), 0);
        assert!(poll().is_ok());
    });
}

#[test]
fn try_retain_with_refusal_leaves_ledger_and_poll_untouched() {
    let (pool, mut ledger) = open_pool(Q, Q);
    with_installed_ledger(&mut ledger, || {
        assert!(WorkspaceCharge::try_retain_with(|| Q + 1).is_none());
        assert_eq!(workspace_meter(), Some((0, 0, Q)));
        assert_eq!(pool.reserved(), Q);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            0
        );
        assert!(poll().is_ok());
    });
}

#[test]
fn try_retain_with_returns_none_on_sticky_ledger() {
    let (pool, mut ledger) = open_pool(Q, Q);
    with_installed_ledger(&mut ledger, || {
        // Latch sticky error via a normal retain that exceeds capacity.
        assert!(WorkspaceCharge::retain(Q + 1).is_err());
        assert!(poll().is_err());
        // Even a small speculative charge within the already-held quantum
        // must return None once the ledger is sticky.
        assert!(WorkspaceCharge::try_retain_with(|| 1).is_none());
        assert_eq!(workspace_meter(), Some((0, 0, Q)));
        assert_eq!(pool.reserved(), Q);
    });
}

#[test]
fn try_retain_with_zero_bytes_is_empty_noop() {
    let (pool, mut ledger) = open_pool(Q, 0);
    with_installed_ledger(&mut ledger, || {
        let charge = WorkspaceCharge::try_retain_with(|| 0).expect("zero bytes always succeeds");
        assert_eq!(charge.bytes(), 0);
        assert_eq!(workspace_meter(), Some((0, 0, 0)));
        assert_eq!(pool.reserved(), 0);
    });
}

#[test]
fn available_headroom_is_side_effect_free() {
    let (pool, mut ledger) = open_pool(8 * Q, 0);
    with_installed_ledger(&mut ledger, || {
        assert_eq!(available_headroom(), Some(8 * Q));
        assert_eq!(workspace_meter(), Some((0, 0, 0)));
        assert_eq!(pool.reserved(), 0);
        assert_eq!(
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes,
            0
        );
        let charge = WorkspaceCharge::retain(3 * Q).unwrap();
        assert_eq!(available_headroom(), Some(5 * Q));
        drop(charge);
        assert_eq!(available_headroom(), Some(8 * Q));
        // Sticky ledger reports 0 headroom.
        assert!(WorkspaceCharge::retain(9 * Q).is_err());
        assert_eq!(available_headroom(), Some(0));
    });
}

#[test]
fn scoped_workers_share_ledger_enforce_capacity_and_release_cleanly() {
    // 1. All 4 workers fit comfortably under 16*Q: charges grow/shrink
    //    concurrently, peak is recorded, and current_bytes returns to 0.
    let (pool, mut ledger) = open_pool(16 * Q, 0);
    {
        with_installed_ledger(&mut ledger, || {
            // SAFETY: the enclosing `with_installed_ledger` scope strictly outlives this closure.
            let returned: Vec<WorkspaceCharge> = unsafe {
                with_active_ledger_scope(|ledger_ref| {
                    assert!(ledger_ref.is_some());
                    std::thread::scope(|s| {
                        let handles: Vec<_> = (0..4)
                            .map(|_| {
                                s.spawn(move || {
                                    with_worker_ledger(ledger_ref, || {
                                        let mut c = WorkspaceCharge::retain(Q).unwrap();
                                        c.resize(2 * Q).unwrap();
                                        c.resize(Q).unwrap();
                                        c
                                    })
                                })
                            })
                            .collect();
                        handles.into_iter().map(|h| h.join().unwrap()).collect()
                    })
                })
            };
            // Charges returned across the thread boundary remain accounted on
            // the coordinator until dropped here.
            assert_eq!(workspace_meter().unwrap().0, 4 * Q);
            drop(returned);
            let (cur, peak, held) = workspace_meter().unwrap();
            assert_eq!(cur, 0);
            assert!(peak >= 4 * Q);
            assert_eq!(held, 0);
        });
    }
    drop(ledger);
    assert_eq!(pool.reserved(), 0);

    // 2. Tight pool (2*Q) with 4 workers each requesting 2*Q: at least one
    //    worker must hit CapacityExceeded, and after join current_bytes == 0.
    let (tight_pool, mut tight_ledger) = open_pool(2 * Q, 0);
    {
        with_installed_ledger(&mut tight_ledger, || {
            let barrier = std::sync::Barrier::new(4);
            // SAFETY: the enclosing `with_installed_ledger` scope strictly outlives this closure.
            let outcomes: Vec<Result<()>> = unsafe {
                with_active_ledger_scope(|ledger_ref| {
                    std::thread::scope(|s| {
                        let handles: Vec<_> = (0..4)
                            .map(|_| {
                                let b = &barrier;
                                s.spawn(move || {
                                    with_worker_ledger(ledger_ref, || {
                                        b.wait();
                                        let res = WorkspaceCharge::retain(2 * Q);
                                        b.wait();
                                        res.map(|_| ())
                                    })
                                })
                            })
                            .collect();
                        handles.into_iter().map(|h| h.join().unwrap()).collect()
                    })
                })
            };
            assert!(outcomes.iter().any(Result::is_err));
            assert!(poll().is_err());
            let (cur, _, held) = workspace_meter().unwrap();
            assert_eq!(cur, 0);
            assert_eq!(held, 0);
        });
    }
    drop(tight_ledger);
    assert_eq!(tight_pool.reserved(), 0);
}

#[test]
fn scoped_worker_panic_releases_workspace_charge_cleanly() {
    let (pool, mut ledger) = open_pool(16 * Q, 0);
    {
        with_installed_ledger(&mut ledger, || {
            // SAFETY: the enclosing `with_installed_ledger` scope strictly outlives this closure.
            let joined = unsafe {
                with_active_ledger_scope(|ledger_ref| {
                    std::thread::scope(|s| {
                        let h = s.spawn(move || {
                            with_worker_ledger(ledger_ref, || {
                                let _c = WorkspaceCharge::retain(3 * Q).unwrap();
                                panic!("intentional worker panic");
                            })
                        });
                        h.join()
                    })
                })
            };
            assert!(joined.is_err());
            let (cur, peak, held) = workspace_meter().unwrap();
            assert_eq!(cur, 0);
            assert_eq!(peak, 3 * Q);
            assert_eq!(held, 0);
        });
    }
    drop(ledger);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn unbounded_ledger_tracks_clause_delta_and_statement_peak() {
    // Without a ledger installed, scope calls are zero-returning no-ops.
    let noop = enter_working_set_scope();
    assert_eq!(noop.finish(), 0);
    assert_eq!(current_statement_peak_working_set_bytes(), 0);

    let mut ledger = TokenLedger::unbounded();
    with_installed_ledger(&mut ledger, || {
        // Upstream breaker holds 1000 bytes before clause 2 starts.
        let _upstream = WorkspaceCharge::retain(1000).unwrap();

        // Clause 2 allocates 250 bytes transiently, then releases it.
        let clause2 = enter_working_set_scope();
        {
            let _batch = WorkspaceCharge::retain(250).unwrap();
            // Nested inner scope allocates 100 bytes above 1250 -> delta 100.
            let inner = enter_working_set_scope();
            let _inner = WorkspaceCharge::retain(100).unwrap();
            drop(_inner);
            assert_eq!(inner.finish(), 100);
            // Dropping an unfinished scope cleans up its frame without leaking.
            let dropped = enter_working_set_scope();
            let _transient = WorkspaceCharge::retain(50).unwrap();
            drop(dropped);
        }
        // Clause 2 saw a peak delta of 250 + 100 = 350 above its 1000-byte entry baseline.
        assert_eq!(clause2.finish(), 350);
        // Statement peak captures the overlapping high-water mark (1000 + 250 + 100).
        assert_eq!(current_statement_peak_working_set_bytes(), 1350);
    });
}

#[test]
fn an_installed_ledger_is_restored_after_the_closure_panics() {
    let mut outer = TokenLedger::unbounded();
    let mut inner = TokenLedger::unbounded();
    assert!(!workspace_accounting());
    with_installed_ledger(&mut outer, || {
        assert!(workspace_accounting());
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_installed_ledger(&mut inner, || panic!("inner scope fails"));
        }));
        assert!(unwound.is_err());
        // The outer ledger is still the active one: a charge lands on it.
        assert!(workspace_accounting());
        let charge = WorkspaceCharge::retain(10).unwrap();
        assert_eq!(workspace_meter().map(|m| m.0), Some(10));
        drop(charge);
    });
    assert!(!workspace_accounting());

    let mut alone = TokenLedger::unbounded();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_installed_ledger(&mut alone, || panic!("scope fails"));
    }));
    assert!(unwound.is_err());
    assert!(!workspace_accounting());
}

#[test]
fn nested_installs_restore_the_outer_ledger_on_return() {
    let mut outer = TokenLedger::unbounded();
    let mut inner = TokenLedger::unbounded();
    with_installed_ledger(&mut outer, || {
        let held = WorkspaceCharge::retain(100).unwrap();
        with_installed_ledger(&mut inner, || {
            // The inner ledger is fresh: it does not see the outer charge.
            assert_eq!(workspace_meter().map(|m| m.0), Some(0));
        });
        assert_eq!(workspace_meter().map(|m| m.0), Some(100));
        drop(held);
    });
    assert!(!workspace_accounting());
}

#[test]
fn an_absent_optional_ledger_leaves_the_active_one_alone() {
    let mut outer = TokenLedger::unbounded();
    with_installed_ledger(&mut outer, || {
        with_optional_ledger(None, || assert!(workspace_accounting()));
    });
    with_optional_ledger(None, || assert!(!workspace_accounting()));
}
