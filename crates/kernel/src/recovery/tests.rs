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
    restart(&applying, Resume::RollBack)?;
    let observing = applying.verified(b)?;
    restart(&observing, Resume::VerifyTarget)?;
    for interrupted in [applying, observing] {
        let restoring = interrupted.restore(b, run, false)?;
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
    let first_failure = observing.restore(b, change(3).target.run, false)?;
    assert_eq!(
        first_failure.active().map(|a| a.stage),
        Some(Stage::StartFailed)
    );
    restart(&first_failure, Resume::Repair)?;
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
    restart(&stable, Resume::Normal)?;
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
