use super::{absolute, spawn_with_lookup_permit};
use std::sync::Arc;
use tokio::sync::{Semaphore, oneshot};

#[test]
fn the_system_resolver_asks_for_the_absolute_name() {
    assert_eq!(absolute("pypi.org"), "pypi.org.");
    assert_eq!(absolute("localhost"), "localhost.");
    assert_eq!(absolute("pypi.org."), "pypi.org.", "never a double dot");
}

#[tokio::test]
async fn cancelling_a_lookup_waiter_does_not_release_its_slot_early() {
    let slots = Arc::new(Semaphore::new(1));
    let permit = slots.clone().acquire_owned().await.unwrap();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let lookup_task = spawn_with_lookup_permit(permit, async move {
        let _ = release_rx.await;
    });

    // Cancel the task awaiting the lookup, as the egress timeout does.
    let waiter = tokio::spawn(lookup_task);
    waiter.abort();
    let _ = waiter.await;
    assert_eq!(slots.available_permits(), 0, "lookup still owns its slot");

    release_tx.send(()).unwrap();
    for _ in 0..10 {
        if slots.available_permits() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        slots.available_permits(),
        1,
        "slot returns when lookup ends"
    );
}
