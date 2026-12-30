use super::*;

type Test = Result<(), Box<dyn std::error::Error>>;

fn change(n: u8) -> Change {
    Change {
        operation: u64::from(n),
        target: Snapshot {
            id: [n; 16],
            run: Run {
                session: [1; 16],
                instance: u64::from(n),
                apply: 1,
            },
        },
    }
}

fn restart(journal: &Journal, resume: Resume) -> Test {
    let bytes = serde_json::to_vec(journal)?;
    let decoded: Journal = serde_json::from_slice(&bytes)?;
    assert_eq!(&decoded, journal);
    assert_eq!(decoded.resume(), resume);
    Ok(())
}

#[test]
fn interrupted_boundaries_restore_only_a_verified_new_instance() -> Test {
    let old = change(1).target;
    let b = change(2);
    let run = change(3).target.run;
    let pending = Journal::default().prepare(b, Some(old))?;
    restart(&pending, Resume::Discard(b))?;
    assert_eq!(pending.apply(b, None), Err(Error::Stale));
    let applying = pending.apply(b, Some(old))?;
    assert_eq!(applying.active().and_then(Transition::current), None);
    restart(&applying, Resume::RollBack)?;
    let observing = applying.verified(b)?;
    assert_eq!(
        observing.active().and_then(Transition::current),
        Some(b.target)
    );
    restart(&observing, Resume::VerifyTarget)?;
    for interrupted in [applying, observing] {
        let restoring = interrupted.restore(b, run, false)?;
        assert_eq!(restoring.active().and_then(Transition::current), None);
        restart(&restoring, Resume::VerifyRestore(run))?;
        assert_eq!(restoring.restore(b, run, false), Err(Error::Stale));
        assert_eq!(restoring.verified(b), Err(Error::Stale));
        for wrong in [None, Some(old), Some(change(3).target)] {
            let failed = restoring.finish_restore(b, run, wrong)?;
            restart(&failed, Resume::Repair)?;
            assert_eq!(failed.restore(b, run, false), Err(Error::Stale));
            assert_eq!(failed.prepare(change(4), None), Err(Error::Frozen));
        }
        let restored = restoring.finish_restore(b, run, Some(Snapshot { run, ..old }))?;
        assert_eq!(
            restored.active().and_then(Transition::current),
            Some(Snapshot { run, ..old })
        );
        restart(&restored, Resume::Normal)?;
        assert_eq!(
            restored.active().map(|a| a.stage),
            Some(Stage::Restored(run))
        );
        assert_eq!(restored.restore(b, run, true), Err(Error::Stale));
        let stopped = restoring.stop()?;
        restart(&stopped, Resume::Stopped)?;
        assert_eq!(
            stopped.finish_restore(b, run, Some(Snapshot { run, ..old })),
            Err(Error::Stale)
        );
        assert!(stopped.start_after_stop()?.revision() > stopped.revision());
    }
    Ok(())
}

#[test]
fn undo_claim_owns_the_verified_predecessor_and_excludes_late_recovery() -> Test {
    let old = change(1).target;
    let current = change(2);
    let run = change(4).target.run;
    let undo = Change {
        operation: 5,
        ..current
    };
    let observing = Journal::default()
        .prepare(current, Some(old))?
        .apply(current, Some(old))?
        .verified(current)?;
    let now = Instant::now();
    let mut window = Observation::new(current, now);
    window.sample(current, now + Duration::from_secs(10), true)?;
    let stable = observing.promote(&window)?;
    for invalid in [
        stable.stop()?,
        stable.prepare(change(3), Some(current.target))?,
        stable.claim_restart(current.target.run, change(3).target.run)?,
        Journal::default()
            .prepare(current, None)?
            .apply(current, None)?
            .verified(current)?,
    ] {
        assert_eq!(
            invalid.undo(current, undo.operation, run),
            Err(Error::Stale)
        );
    }
    for ready in [observing, stable] {
        for (prior, id, process) in [
            (change(1), undo.operation, run),
            (current, current.operation, run),
            (current, undo.operation, current.target.run),
            (
                current,
                undo.operation,
                Run {
                    session: [2; 16],
                    ..run
                },
            ),
        ] {
            assert_eq!(ready.undo(prior, id, process), Err(Error::Stale));
        }
        let claimed = ready.undo(current, undo.operation, run)?;
        restart(&claimed, Resume::VerifyRestore(run))?;
        assert_eq!(claimed.snapshot_ids(), ready.snapshot_ids());
        assert_eq!(claimed.promote(&window), Err(Error::Stale));
        assert_eq!(
            claimed.finish_restore(current, run, None),
            Err(Error::Stale)
        );
        restart(&claimed.finish_restore(undo, run, None)?, Resume::Repair)?;
        let restored = Snapshot { run, ..old };
        let finished = claimed.finish_restore(undo, run, Some(restored))?;
        assert_eq!(
            finished.active().and_then(Transition::current),
            Some(restored)
        );
        assert_eq!(
            finished.undo(undo, 6, change(6).target.run),
            Err(Error::Stale)
        );
    }
    Ok(())
}

#[test]
fn ordinary_release_requires_the_exact_verified_restoration() -> Test {
    let old = change(1).target;
    let b = change(2);
    let run = change(3).target.run;
    let published = Snapshot { run, ..old };
    let restoring = Journal::default()
        .prepare(b, Some(old))?
        .apply(b, Some(old))?
        .restore(b, run, false)?;
    let restored = restoring.finish_restore(b, run, Some(published))?;
    for invalid in [
        restoring,
        restored.stop()?,
        restored.prepare(change(4), Some(published))?,
        restored.claim_restart(run, change(4).target.run)?,
    ] {
        assert_eq!(invalid.release_restored(published), Err(Error::Stale));
    }
    for wrong in [old, change(3).target] {
        assert_eq!(restored.release_restored(wrong), Err(Error::Stale));
    }
    let ordinary = restored.release_restored(published)?;
    restart(&ordinary, Resume::Normal)?;
    assert_eq!(ordinary.revision(), restored.revision() + 1);
    assert!(ordinary.active().is_none());
    assert!(ordinary.snapshot_ids().is_empty());
    assert_eq!(ordinary.release_restored(published), Err(Error::Stale));
    ordinary.prepare(change(5), Some(change(4).target))?;
    Ok(())
}

#[test]
fn c_inherits_a_and_late_b_events_lose_ownership() -> Test {
    let a = Some(change(1).target);
    let b = change(2);
    let c = change(3);
    let run = change(4).target.run;
    let observing = Journal::default().prepare(b, a)?.apply(b, a)?.verified(b)?;
    let reserved = observing.prepare(c, Some(b.target))?;
    restart(&reserved, Resume::Discard(c))?;
    assert_eq!(reserved.cancel(c)?.resume(), Resume::VerifyTarget);
    assert_eq!(reserved.stop()?.apply(c, Some(b.target)), Err(Error::Stale));
    let handoff = reserved.apply(c, Some(b.target))?;
    let active = handoff.active().ok_or(Error::Invalid)?;
    assert_eq!(active.displaced, Some(b.target));
    assert_eq!(active.fallback, a);
    let now = Instant::now();
    let mut old = Observation::new(b, now);
    assert_eq!(
        old.sample(b, now + Duration::from_secs(10), true)?,
        Health::Stable
    );
    assert_eq!(handoff.verified(c)?.promote(&old), Err(Error::Stale));
    assert_eq!(handoff.restore(b, run, false), Err(Error::Stale));
    assert_eq!(
        handoff.restore(c, run, false)?.resume(),
        Resume::VerifyRestore(run)
    );
    Ok(())
}

#[test]
fn stability_requires_fresh_local_success_and_two_consecutive_failures_are_final() -> Test {
    let b = change(2);
    let now = Instant::now();
    let at = |n| now + Duration::from_secs(n);
    let observing = Journal::default()
        .prepare(b, None)?
        .apply(b, None)?
        .verified(b)?;
    let mut samples = Observation::new(b, now);
    assert_eq!(samples.sample(b, at(1), false)?, Health::Pending);
    assert_eq!(samples.sample(b, at(2), true)?, Health::Pending);
    assert_eq!(samples.sample(b, at(9), false)?, Health::Pending);
    assert_eq!(samples.sample(b, at(8), true), Err(Error::Stale));
    assert_eq!(samples.sample(change(3), at(10), true), Err(Error::Stale));
    assert_eq!(samples.sample(b, at(10), false)?, Health::Restore);
    assert_eq!(samples.sample(b, at(11), true), Err(Error::Stale));
    assert_eq!(observing.promote(&samples), Err(Error::Frozen));
    assert_eq!(
        observing.promote_ordinary(&samples, b.target),
        Err(Error::Frozen)
    );
    let first_failure = observing.restore(b, change(3).target.run, false)?;
    assert_eq!(
        first_failure.active().map(|a| a.stage),
        Some(Stage::StartFailed)
    );
    restart(&first_failure, Resume::Repair)?;
    Ok(())
}

#[test]
fn ordinary_promotion_requires_the_exact_stable_generation() -> Test {
    let b = change(2);
    let c = change(3);
    let now = Instant::now();
    let mut samples = Observation::new(b, now);
    let observing = Journal::default()
        .prepare(b, None)?
        .apply(b, None)?
        .verified(b)?;
    assert_eq!(
        observing.promote_ordinary(&samples, b.target),
        Err(Error::Frozen)
    );
    samples.sample(b, now + Duration::from_secs(10), true)?;
    assert_eq!(
        observing.stop()?.promote_ordinary(&samples, b.target),
        Err(Error::Stale)
    );
    assert_eq!(
        observing.promote_ordinary(&samples, c.target),
        Err(Error::Stale)
    );
    let reserved = observing.prepare(c, Some(b.target))?;
    assert_eq!(
        reserved.promote_ordinary(&samples, b.target),
        Err(Error::Stale)
    );
    let newer = reserved.apply(c, Some(b.target))?.verified(c)?;
    assert_eq!(
        newer.promote_ordinary(&samples, b.target),
        Err(Error::Stale)
    );
    assert_eq!(observing.release_ordinary(b), Err(Error::Stale));
    assert_eq!(
        observing.promote(&samples)?.release_ordinary(b),
        Err(Error::Stale)
    );
    let publishing = observing.promote_ordinary(&samples, b.target)?;
    assert_eq!(publishing.revision(), observing.revision() + 1);
    let released = publishing.release_ordinary(b)?;
    assert_eq!(released.revision(), publishing.revision() + 1);
    assert!(released.active().is_none());
    restart(&released, Resume::Normal)?;
    assert_eq!(
        released.promote_ordinary(&samples, b.target),
        Err(Error::Stale)
    );
    Ok(())
}

#[test]
fn interrupted_publication_keeps_both_images_but_no_restart_or_rollback_grant() -> Test {
    let a = change(1).target;
    let b = change(2);
    let c = change(3);
    let now = Instant::now();
    let mut window = Observation::new(b, now);
    window.sample(b, now + Duration::from_secs(10), true)?;
    let publishing = Journal::default()
        .prepare(b, Some(a))?
        .apply(b, Some(a))?
        .verified(b)?
        .promote_ordinary(&window, b.target)?;
    restart(&publishing, Resume::Repair)?;
    assert_eq!(
        publishing.snapshot_ids(),
        BTreeSet::from([a.id, b.target.id])
    );
    assert_eq!(publishing.active().and_then(Transition::current), None);
    assert_eq!(publishing.prepare(c, Some(b.target)), Err(Error::Frozen));
    assert_eq!(
        publishing.restore(b, c.target.run, false),
        Err(Error::Stale)
    );
    assert_eq!(publishing.restore(b, c.target.run, true), Err(Error::Stale));
    assert_eq!(
        publishing.undo(b, c.operation, c.target.run),
        Err(Error::Stale)
    );
    for wrong in [
        Change {
            operation: c.operation,
            ..b
        },
        Change {
            target: c.target,
            ..b
        },
    ] {
        assert_eq!(publishing.release_ordinary(wrong), Err(Error::Stale));
    }
    let stopped = publishing.stop()?;
    restart(&stopped, Resume::Stopped)?;
    assert_eq!(stopped.release_ordinary(b), Err(Error::Stale));
    assert_eq!(stopped.start_after_stop(), Err(Error::Stale));
    assert_eq!(stopped.prepare_after_stop(c), Err(Error::Stale));
    assert_eq!(stopped.finish_publication(c), Err(Error::Stale));
    let repaired = stopped.finish_publication(b)?;
    restart(&repaired, Resume::Stopped)?;
    assert!(repaired.snapshot_ids().is_empty());
    assert!(repaired.start_after_stop().is_ok());
    assert!(repaired.prepare_after_stop(c).is_ok());
    let released = publishing.release_ordinary(b)?;
    assert!(released.snapshot_ids().is_empty());
    assert_eq!(released.release_ordinary(b), Err(Error::Stale));
    Ok(())
}

#[test]
fn stable_target_retains_previous_good_for_one_crash_loop_recovery() -> Test {
    let a = Some(change(1).target);
    let b = change(2);
    let run = change(3).target.run;
    let now = Instant::now();
    let mut samples = Observation::new(b, now);
    let observing = Journal::default().prepare(b, a)?.apply(b, a)?.verified(b)?;
    assert_eq!(observing.promote(&samples), Err(Error::Frozen));
    assert_eq!(
        samples.sample(b, now + Duration::from_secs(10), true)?,
        Health::Stable
    );
    let stable = observing.promote(&samples)?;
    assert_eq!(observing.restart_failed(b.target), Err(Error::Stale));
    assert_eq!(stable.stop()?.restart_failed(b.target), Err(Error::Stale));
    let failed = stable.restart_failed(b.target)?;
    restart(&failed, Resume::Repair)?;
    assert_eq!(failed.snapshot_ids(), stable.snapshot_ids());
    assert_eq!(failed.restart_failed(b.target), Err(Error::Stale));
    restart(&stable, Resume::Normal)?;
    let replacement = Snapshot { run, ..b.target };
    let new_owner = stable
        .claim_restart(b.target.run, replacement.run)?
        .restarted(b.target, replacement)?;
    restart(&new_owner, Resume::Normal)?;
    assert_eq!(
        new_owner.restore(b, change(4).target.run, true),
        Err(Error::Stale)
    );
    let fresh = Change {
        target: replacement,
        ..b
    };
    let retry = new_owner.restore(fresh, change(4).target.run, true)?;
    assert_eq!(retry.active().and_then(|t| t.fallback), a);
    assert_eq!(stable.restore(b, run, false), Err(Error::Stale));
    let attempt = stable.restore(b, run, true)?;
    assert_eq!(attempt.active().and_then(|a| a.fallback), a);
    assert_eq!(attempt.restore(b, run, true), Err(Error::Stale));
    Ok(())
}

#[test]
fn every_referenced_generation_and_snapshot_is_reserved_even_after_restart() -> Test {
    let a = change(1).target;
    let b = change(2);
    let c = change(3);
    let observed = Journal::default()
        .prepare(b, Some(a))?
        .apply(b, Some(a))?
        .verified(b)?;
    let base = Some(b.target);
    for target in [
        Snapshot {
            id: a.id,
            ..c.target
        },
        Snapshot {
            run: a.run,
            ..c.target
        },
    ] {
        let alias = Change { target, ..c };
        assert_eq!(observed.prepare(alias, base), Err(Error::Stale));
        let mut forged = observed.clone();
        forged.prepared = Some(Reservation {
            after_stop: false,
            change: alias,
            base,
        });
        assert!(serde_json::from_slice::<Journal>(&serde_json::to_vec(&forged)?).is_err());
    }
    let handoff = observed.prepare(c, base)?.apply(c, base)?;
    for retired in [a.run, b.target.run, c.target.run] {
        assert_eq!(handoff.restore(c, retired, false), Err(Error::Stale));
        for stage in [Stage::Restoring(retired), Stage::Restored(retired)] {
            let mut forged = handoff.clone();
            forged.active.as_mut().ok_or(Error::Invalid)?.stage = stage;
            assert!(serde_json::from_slice::<Journal>(&serde_json::to_vec(&forged)?).is_err());
        }
    }
    let run = change(4).target.run;
    let restored =
        handoff
            .restore(c, run, false)?
            .finish_restore(c, run, Some(Snapshot { run, ..a }))?;
    restart(&restored, Resume::Normal)?;
    Ok(())
}

#[test]
fn retention_follows_the_durable_record_even_during_stop_and_restoration() -> Test {
    let a = change(1).target;
    let b = change(2);
    let c = change(3);
    let ab = BTreeSet::from([a.id, b.target.id]);
    let abc = BTreeSet::from([a.id, b.target.id, c.target.id]);
    let first = Journal::default().prepare(b, Some(a))?;
    assert_eq!(first.snapshot_ids(), ab);
    assert!(first.cancel(b)?.snapshot_ids().is_empty());
    let second = first.apply(b, Some(a))?.verified(b)?;
    let reserved = second.prepare(c, Some(b.target))?;
    assert_eq!(reserved.snapshot_ids(), abc);
    assert_eq!(reserved.cancel(c)?.snapshot_ids(), ab);
    let applying = reserved.apply(c, Some(b.target))?;
    let run = change(4).target.run;
    let restoring = applying.restore(c, run, false)?;
    let restored = Snapshot { run, ..a };
    let done = restoring.finish_restore(c, run, Some(restored))?;
    for record in [&applying, &restoring, &done] {
        let stopped = record.stop()?;
        assert_eq!(stopped.snapshot_ids(), abc);
        assert!(stopped.start_after_stop()?.snapshot_ids().is_empty());
    }
    let d = change(5);
    let fourth = done.prepare(d, Some(restored))?.apply(d, Some(restored))?;
    assert_eq!(fourth.snapshot_ids(), BTreeSet::from([a.id, d.target.id]));
    Ok(())
}

#[test]
fn interrupted_restore_rebinds_once_per_session_and_cannot_rearm_rollback() -> Test {
    let old = change(1).target;
    let b = change(2);
    let applying = Journal::default()
        .prepare(b, Some(old))?
        .apply(b, Some(old))?;
    let same_process = Run {
        apply: 2,
        ..b.target.run
    };
    assert_eq!(applying.restore(b, same_process, false), Err(Error::Stale));
    let retired = change(3).target.run;
    let restoring = applying.restore(b, retired, false)?;
    assert_eq!(
        restoring.resume_restore(b, retired, change(4).target.run),
        Err(Error::Stale)
    );
    let run = Run {
        session: [2; 16],
        instance: 1,
        apply: 1,
    };
    assert_eq!(
        restoring.stop()?.resume_restore(b, retired, run),
        Err(Error::Stale)
    );
    let resumed = restoring.resume_restore(b, retired, run)?;
    restart(&resumed, Resume::VerifyRestore(run))?;
    assert_eq!(resumed.finish_restore(b, retired, None), Err(Error::Stale));
    let a = Snapshot { run, ..old };
    let done = resumed.finish_restore(b, run, Some(a))?;
    let verified = Snapshot {
        run: Run { instance: 2, ..run },
        ..a
    };
    assert_eq!(
        done.restarted(
            a,
            Snapshot {
                id: b.target.id,
                ..verified
            }
        ),
        Err(Error::Stale)
    );
    let rebound = done
        .claim_restart(a.run, verified.run)?
        .restarted(a, verified)?;
    assert_eq!(rebound.restart_failed(a), Err(Error::Stale));
    restart(&rebound.restart_failed(verified)?, Resume::Repair)?;
    assert_eq!(
        rebound.active().and_then(Transition::current),
        Some(verified)
    );
    restart(&rebound, Resume::Normal)?;
    assert_eq!(rebound.restarted(a, verified), Err(Error::Stale));
    assert_eq!(rebound.restarted(verified, a), Err(Error::Stale));
    assert_eq!(
        rebound.restore(b, change(4).target.run, true),
        Err(Error::Stale)
    );
    rebound.prepare(change(5), Some(verified))?;
    Ok(())
}

#[test]
fn stopped_reservation_never_reactivates_before_admission() -> Test {
    let old = change(1);
    let new = change(2);
    let stopped = Journal::default()
        .prepare(old, None)?
        .apply(old, None)?
        .verified(old)?
        .stop()?;
    let pending = stopped.prepare_after_stop(new)?;
    restart(&pending, Resume::Stopped)?;
    assert_eq!(pending.active(), stopped.active());
    assert_eq!(pending.pending_start(), Some(new));
    assert_eq!(pending.cancel(new)?.resume(), Resume::Stopped);
    assert_eq!(pending.stop()?.apply(new, None), Err(Error::Stale));
    let live = pending.apply(new, None)?;
    restart(&live, Resume::RollBack)?;
    assert_eq!(live.active().ok_or(Error::Stale)?.fallback, None);
    assert_eq!(live.snapshot_ids().len(), 1);
    Ok(())
}

#[test]
fn stopped_restore_reserves_its_process_even_before_publication() -> Test {
    let a = change(1).target;
    let b = change(2);
    let run = change(3).target.run;
    let restoring = Journal::default()
        .prepare(b, Some(a))?
        .apply(b, Some(a))?
        .restore(b, run, false)?;
    let restored = restoring.finish_restore(b, run, Some(Snapshot { run, ..a }))?;
    for stopped in [restoring.stop()?, restored.stop()?] {
        let next = change(4);
        let prior = stopped.active().ok_or(Error::Invalid)?;
        assert_eq!(prior.next_launch_instance(a.run)?, 4);
        assert_eq!(prior.next_launch_instance(change(7).target.run)?, 7);
        assert_eq!(
            prior.next_launch_instance(Run {
                session: [2; 16],
                ..a.run
            })?,
            1
        );
        let mut exhausted = *prior;
        exhausted.stage = Stage::Restoring(Run {
            instance: u64::MAX,
            ..run
        });
        assert_eq!(exhausted.next_launch_instance(a.run), Err(Error::Invalid));
        for retired in [a.run, b.target.run, run] {
            for apply in [retired.apply, retired.apply + 1] {
                let mut alias = next;
                alias.target.run = Run { apply, ..retired };
                assert_eq!(stopped.prepare_after_stop(alias), Err(Error::Stale));
                let mut forged = stopped.prepare_after_stop(next)?;
                forged.prepared.as_mut().ok_or(Error::Invalid)?.change = alias;
                assert!(serde_json::from_slice::<Journal>(&serde_json::to_vec(&forged)?).is_err());
            }
        }
        restart(&stopped.prepare_after_stop(next)?, Resume::Stopped)?;
    }
    Ok(())
}

#[test]
fn unpublished_retries_and_failed_restores_cannot_reuse_their_instance() -> Test {
    let a = Some(change(1).target);
    let b = change(2);
    let run = change(4).target.run;
    let now = Instant::now();
    let mut observation = Observation::new(b, now);
    observation.sample(b, now + Duration::from_secs(10), true)?;
    let observing = Journal::default().prepare(b, a)?.apply(b, a)?.verified(b)?;
    let stable = observing.promote(&observation)?;
    let claim = stable.claim_restart(b.target.run, run)?;
    restart(&claim, Resume::Repair)?;
    assert_eq!(claim.claim_restart(b.target.run, run), Err(Error::Stale));
    assert_eq!(
        claim.restore(b, change(5).target.run, true),
        Err(Error::Stale)
    );
    assert_eq!(
        claim.restarted(
            b.target,
            Snapshot {
                run: change(5).target.run,
                ..b.target
            }
        ),
        Err(Error::Stale)
    );
    let failed = observing
        .restore(b, run, false)?
        .finish_restore(b, run, None)?;
    for journal in [failed, claim.restart_failed(b.target)?, claim] {
        let stopped = journal.stop()?;
        restart(&stopped, Resume::Stopped)?;
        assert_eq!(
            stopped
                .active()
                .ok_or(Error::Stale)?
                .next_launch_instance(run)?,
            5
        );
        assert_eq!(stopped.prepare_after_stop(change(4)), Err(Error::Stale));
        let next = change(5);
        let live = stopped
            .prepare_after_stop(next)?
            .apply(next, None)?
            .verified(next)?;
        assert_eq!(live.promote(&observation), Err(Error::Stale));
        assert_eq!(
            live.restart_failed(Snapshot { run, ..b.target }),
            Err(Error::Stale)
        );
    }
    Ok(())
}

#[test]
fn breaker_keeps_the_restored_instance_and_any_later_claim_across_stop() -> Test {
    let a = change(1).target;
    let b = change(3);
    let restored = Snapshot {
        run: change(4).target.run,
        ..a
    };
    let live = Journal::default()
        .prepare(b, Some(a))?
        .apply(b, Some(a))?
        .restore(b, restored.run, false)?
        .finish_restore(b, restored.run, Some(restored))?;
    let retry = live.claim_restart(restored.run, change(5).target.run)?;
    for (state, minimum) in [(live, 5), (retry, 6)] {
        let stopped = state.restart_failed(restored)?.stop()?;
        let decoded: Journal = serde_json::from_slice(&serde_json::to_vec(&stopped)?)?;
        assert_eq!(
            decoded
                .active()
                .ok_or(Error::Invalid)?
                .next_launch_instance(restored.run)?,
            u64::from(minimum)
        );
        for instance in 4..minimum {
            assert_eq!(
                decoded.prepare_after_stop(change(instance)),
                Err(Error::Stale)
            );
        }
        let fresh = change(minimum);
        let published = decoded
            .prepare_after_stop(fresh)?
            .apply(fresh, None)?
            .verified(fresh)?;
        assert_eq!(
            published.active().and_then(Transition::current),
            Some(fresh.target)
        );
        assert_eq!(published.restart_failed(restored), Err(Error::Stale));
    }
    Ok(())
}
