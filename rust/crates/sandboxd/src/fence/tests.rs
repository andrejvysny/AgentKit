use super::*;

#[test]
fn clock_checks_expire_at_the_deadline_and_fail_closed_when_wall_time_regresses() {
    let issued = IssuedAt::now();
    let before_deadline = PERMIT_TTL - Duration::from_millis(1);
    assert!(issued.is_live_at(IssuedAt {
        monotonic: issued.monotonic + before_deadline,
        wall: issued.wall + before_deadline,
    }));
    assert!(!issued.is_live_at(IssuedAt {
        monotonic: issued.monotonic + PERMIT_TTL,
        wall: issued.wall,
    }));
    assert!(!issued.is_live_at(IssuedAt {
        monotonic: issued.monotonic,
        wall: issued.wall + PERMIT_TTL,
    }));
    assert!(!issued.is_live_at(IssuedAt {
        monotonic: issued.monotonic,
        wall: issued.wall - Duration::from_millis(1),
    }));
}

#[test]
fn equal_fence_retains_permits_and_an_advance_invalidates_redeemed_authorizations() {
    let fence = Fence::default();
    assert_eq!(fence.install(4), Reply::Fenced { fence_epoch: 4 });
    let Reply::Permit { permit } = fence.issue(4) else {
        panic!("expected a permit");
    };
    assert_eq!(fence.install(4), Reply::Fenced { fence_epoch: 4 });
    let authorization = fence.lock().redeem(4, permit).unwrap();
    assert!(fence.effect(authorization, || ()).is_ok());
    assert_eq!(fence.install(5), Reply::Fenced { fence_epoch: 5 });
    assert_eq!(
        fence.effect(authorization, || panic!("stale effect")),
        Err::<(), _>(StaleEpoch { current: 5 })
    );
}

#[test]
fn admitted_work_in_its_epoch_outlives_the_permit_but_not_the_epoch() {
    let fence = Fence::default();
    fence.install(4);
    let old = Authorization {
        epoch: 4,
        issued: IssuedAt {
            monotonic: Instant::now() - PERMIT_TTL,
            wall: SystemTime::now() - PERMIT_TTL,
        },
    };
    let stale = |current| Err(StaleEpoch { current });
    fence.lock().pending.insert(9, old.issued);
    assert_eq!(fence.lock().redeem(4, 9).map(|_| ()), stale(4), "admission");
    assert_eq!(fence.effect(old, || ()), stale(4));
    assert_eq!(fence.effect_in_epoch(old, || ()), Ok(()));
    fence.install(5);
    assert_eq!(fence.effect_in_epoch(old, || ()), stale(5));
    let current = Authorization { epoch: 5, ..old };
    assert_eq!(fence.effect_in_epoch(current, || ()), Ok(()));
    fence.close();
    assert_eq!(fence.effect_in_epoch(current, || ()), stale(5));
}

#[test]
fn outstanding_permits_are_bounded_and_expired_entries_free_capacity() {
    let fence = Fence::default();
    fence.install(1);
    let old = IssuedAt {
        monotonic: Instant::now() - PERMIT_TTL,
        wall: SystemTime::now() - PERMIT_TTL,
    };
    {
        let mut floor = fence.lock();
        let current = IssuedAt::now();
        floor.next_permit = MAX_PENDING_PERMITS as u64;
        for permit in 1..=floor.next_permit {
            floor.pending.insert(permit, current);
        }
    }
    assert!(matches!(
        fence.issue(1),
        Reply::Error(error) if error.code == GuestErrorCode::Busy
    ));
    fence.lock().pending.insert(1, old);
    assert_eq!(
        fence.issue(1),
        Reply::Permit {
            permit: MAX_PENDING_PERMITS as u64 + 1,
        }
    );
    assert_eq!(fence.lock().pending.len(), MAX_PENDING_PERMITS);
}
