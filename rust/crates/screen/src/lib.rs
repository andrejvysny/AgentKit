//! Screen authority and receipt state machine.
//!
//! This crate deliberately owns no identity, persistence, viewer, or VM implementation.
//! The caller supplies authenticated bindings and a last-hop [`Transport`].
pub mod frames;
use std::collections::BTreeMap;

use thiserror::Error;

pub type Tick = u64;
pub type OperationId = u128;
pub type ObservationId = u128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Epochs {
    pub generation: u64,
    pub fence: u64,
    pub controller: u64,
    pub geometry: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Holder {
    None,
    Agent,
    Human,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Ready,
    Agent,
    TakingOver,
    Human,
    Paused,
    Stopping,
    Stopped,
    Fenced,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    NotDispatched,
    Uncertain,
    Delivered,
    Conflict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verification {
    Pending,
    Verified,
    Unverified,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub operation: OperationId,
    pub fingerprint: u128,
    pub delivery: Delivery,
    pub verification: Verification,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Observation {
    pub id: ObservationId,
    pub epochs: Epochs,
    pub captured_at: Tick,
    pub geometry_revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Action {
    pub operation: OperationId,
    pub fingerprint: u128,
    pub observation: ObservationId,
    pub epochs: Epochs,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InjectResult {
    #[default]
    Refused,
    Acknowledged,
    AckLost,
}

/// A bridge must recheck the complete authority tuple at the actual injection point.
pub trait Transport {
    /// Host monotonic clock sampled at the authority check, never supplied by a caller.
    fn monotonic_now(&self) -> Tick;
    fn revoke(&mut self, epochs: Epochs) -> bool;
    fn release_all_inputs(&mut self, epochs: Epochs) -> bool;
    fn inject(&mut self, action: Action, lease_deadline: Tick) -> InjectResult;
    /// Read the bridge's durable deduplication receipt without sending the action again.
    fn lookup_receipt(&self, operation: OperationId, fingerprint: u128) -> Option<Delivery>;
    fn stop(&mut self) -> bool;
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum Error {
    #[error("invalid state transition")]
    State,
    #[error("authority is stale or expired")]
    Authority,
    #[error("observation is missing, stale, or already consumed")]
    Observation,
    #[error("a previous action has an unresolved outcome")]
    Uncertain,
    #[error("operation identifier was reused with different arguments")]
    Conflict,
    #[error("guest did not acknowledge revocation; session is fenced")]
    RevokeUnacknowledged,
    #[error("stop could not be proven; session is fenced")]
    StopUnproven,
}

/// Serializable-by-owner session state. Clone represents a durable snapshot in tests;
/// production callers must persist each state mutation before acknowledging it.
#[derive(Clone, Debug)]
pub struct Session {
    epochs: Epochs,
    lifecycle: Lifecycle,
    holder: Holder,
    lease_deadline: Tick,
    observation_max_age: Tick,
    observation: Option<Observation>,
    receipts: BTreeMap<OperationId, Receipt>,
    unresolved: bool,
    next_observation: ObservationId,
}

impl Session {
    pub fn new(epochs: Epochs, lease_deadline: Tick, observation_max_age: Tick) -> Self {
        Self {
            epochs,
            lifecycle: Lifecycle::Ready,
            holder: Holder::None,
            lease_deadline,
            observation_max_age,
            observation: None,
            receipts: BTreeMap::new(),
            unresolved: false,
            next_observation: 1,
        }
    }

    pub fn epochs(&self) -> Epochs {
        self.epochs
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    pub fn holder(&self) -> Holder {
        self.holder
    }

    pub fn grant_agent(&mut self, explicitly_approved: bool) -> Result<(), Error> {
        if self.lifecycle != Lifecycle::Ready || self.unresolved || !explicitly_approved {
            return Err(Error::State);
        }
        self.lifecycle = Lifecycle::Agent;
        self.holder = Holder::Agent;
        Ok(())
    }

    pub fn observe<T: Transport>(&mut self, transport: &T) -> Result<Observation, Error> {
        let at = transport.monotonic_now();
        if self.lifecycle != Lifecycle::Agent
            || self.holder != Holder::Agent
            || self.unresolved
            || at >= self.lease_deadline
        {
            return Err(Error::Authority);
        }
        let id = self.next_observation;
        self.next_observation = self.next_observation.checked_add(1).ok_or(Error::State)?;
        let observation = Observation {
            id,
            epochs: self.epochs,
            captured_at: at,
            geometry_revision: self.epochs.geometry,
        };
        self.observation = Some(observation);
        Ok(observation)
    }

    pub fn act<T: Transport>(
        &mut self,
        transport: &mut T,
        action: Action,
    ) -> Result<Receipt, Error> {
        if let Some(old) = self.receipts.get(&action.operation) {
            if old.fingerprint != action.fingerprint {
                return Ok(Receipt {
                    delivery: Delivery::Conflict,
                    verification: Verification::Unverified,
                    ..old.clone()
                });
            }
            return Ok(old.clone());
        }
        if self.unresolved {
            return Err(Error::Uncertain);
        }
        let now = transport.monotonic_now();
        let obs = self
            .observation
            .filter(|o| o.id == action.observation)
            .ok_or(Error::Observation)?;
        if self.lifecycle != Lifecycle::Agent
            || self.holder != Holder::Agent
            || action.epochs != self.epochs
            || obs.epochs != self.epochs
            || obs.geometry_revision != self.epochs.geometry
            || now < obs.captured_at
            || now - obs.captured_at > self.observation_max_age
            || now >= self.lease_deadline
        {
            return Err(Error::Observation);
        }
        // A transport unwind may occur after injection. Preserve an unresolved
        // receipt and invalidate every observation before crossing that boundary.
        self.observation = None;
        self.unresolved = true;
        let receipt = self.receipts.entry(action.operation).or_insert(Receipt {
            operation: action.operation,
            fingerprint: action.fingerprint,
            delivery: Delivery::Uncertain,
            verification: Verification::Pending,
        });
        let delivery = match transport.inject(action, self.lease_deadline) {
            InjectResult::Refused => Delivery::NotDispatched,
            InjectResult::Acknowledged => Delivery::Delivered,
            InjectResult::AckLost => Delivery::Uncertain,
        };
        receipt.delivery = delivery;
        self.unresolved = delivery == Delivery::Uncertain;
        Ok(receipt.clone())
    }

    pub fn verify(
        &mut self,
        operation: OperationId,
        result: Verification,
    ) -> Result<Receipt, Error> {
        let receipt = self.receipts.get_mut(&operation).ok_or(Error::State)?;
        if receipt.verification != Verification::Pending {
            return if receipt.verification == result {
                Ok(receipt.clone())
            } else {
                Err(Error::State)
            };
        }
        if receipt.delivery != Delivery::Delivered && result == Verification::Verified {
            return Err(Error::State);
        }
        if receipt.delivery == Delivery::Uncertain {
            return Err(Error::Uncertain);
        }
        receipt.verification = result;
        Ok(receipt.clone())
    }

    /// Apply an independently obtained bridge receipt. This never resends the operation.
    pub fn reconcile<T: Transport>(
        &mut self,
        transport: &T,
        operation: OperationId,
    ) -> Result<Receipt, Error> {
        let receipt = self.receipts.get_mut(&operation).ok_or(Error::State)?;
        if receipt.delivery != Delivery::Uncertain || !self.unresolved {
            return Err(Error::State);
        }
        let delivery = transport
            .lookup_receipt(operation, receipt.fingerprint)
            .ok_or(Error::Uncertain)?;
        if matches!(delivery, Delivery::Uncertain | Delivery::Conflict) {
            return Err(Error::Uncertain);
        }
        receipt.delivery = delivery;
        receipt.verification = Verification::Pending;
        self.unresolved = false;
        Ok(receipt.clone())
    }

    /// Owner preemption: agent work is fenced before queued input is flushed and keys released.
    pub fn take_over<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        if !matches!(
            self.lifecycle,
            Lifecycle::Agent | Lifecycle::Paused | Lifecycle::Ready
        ) {
            return Err(Error::State);
        }
        self.lifecycle = Lifecycle::TakingOver;
        self.holder = Holder::None;
        self.epochs.controller = self.epochs.controller.checked_add(1).ok_or(Error::State)?;
        self.observation = None;
        if !transport.revoke(self.epochs) || !transport.release_all_inputs(self.epochs) {
            self.lifecycle = Lifecycle::Fenced;
            self.holder = Holder::None;
            return Err(Error::RevokeUnacknowledged);
        }
        self.lifecycle = Lifecycle::Human;
        self.holder = Holder::Human;
        Ok(())
    }

    /// Agent return requires a new epoch and a fresh observation after owner input is revoked.
    pub fn return_to_agent<T: Transport>(
        &mut self,
        transport: &mut T,
    ) -> Result<Observation, Error> {
        if self.lifecycle != Lifecycle::Human || self.holder != Holder::Human || self.unresolved {
            return Err(Error::State);
        }
        self.lifecycle = Lifecycle::Paused;
        self.holder = Holder::None;
        self.epochs.controller = self.epochs.controller.checked_add(1).ok_or(Error::State)?;
        self.observation = None;
        if !transport.revoke(self.epochs) || !transport.release_all_inputs(self.epochs) {
            self.lifecycle = Lifecycle::Fenced;
            return Err(Error::RevokeUnacknowledged);
        }
        self.lifecycle = Lifecycle::Agent;
        self.holder = Holder::Agent;
        self.observe(transport).inspect_err(|_| {
            self.lifecycle = Lifecycle::Paused;
            self.holder = Holder::None;
        })
    }

    pub fn pause<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        if !matches!(self.lifecycle, Lifecycle::Agent | Lifecycle::Human) {
            return Err(Error::State);
        }
        self.holder = Holder::None;
        self.lifecycle = Lifecycle::Paused;
        self.epochs.controller = self.epochs.controller.checked_add(1).ok_or(Error::State)?;
        self.observation = None;
        if !transport.revoke(self.epochs) || !transport.release_all_inputs(self.epochs) {
            self.lifecycle = Lifecycle::Fenced;
            return Err(Error::RevokeUnacknowledged);
        }
        Ok(())
    }

    pub fn stop<T: Transport>(&mut self, transport: &mut T) -> Result<(), Error> {
        if self.lifecycle == Lifecycle::Stopped {
            return Ok(());
        }
        self.holder = Holder::None;
        self.lifecycle = Lifecycle::Stopping;
        self.observation = None;
        // A broken guest channel or exhausted counter must never disable
        // the independent host stop. Only a proven stop counts as success.
        if let Some(next) = self.epochs.controller.checked_add(1) {
            self.epochs.controller = next;
            transport.revoke(self.epochs);
            transport.release_all_inputs(self.epochs);
        }
        if !transport.stop() {
            self.lifecycle = Lifecycle::Fenced;
            return Err(Error::StopUnproven);
        }
        self.lifecycle = Lifecycle::Stopped;
        Ok(())
    }

    pub fn receipt(&self, operation: OperationId) -> Option<&Receipt> {
        self.receipts.get(&operation)
    }
    pub fn has_uncertain_effect(&self) -> bool {
        self.unresolved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeTransport {
        revoke_ok: bool,
        release_ok: bool,
        stop_ok: bool,
        next: InjectResult,
        dispatches: Vec<OperationId>,
        events: Vec<&'static str>,
        now: Tick,
        lookup: Option<Delivery>,
        lose_bridge: bool,
    }
    impl Transport for FakeTransport {
        fn monotonic_now(&self) -> Tick {
            self.now
        }
        fn revoke(&mut self, _: Epochs) -> bool {
            self.events.push("revoke");
            self.revoke_ok
        }
        fn release_all_inputs(&mut self, _: Epochs) -> bool {
            self.events.push("release");
            self.release_ok
        }
        fn inject(&mut self, a: Action, deadline: Tick) -> InjectResult {
            self.events.push("inject");
            if self.now >= deadline {
                return InjectResult::Refused;
            }
            self.dispatches.push(a.operation);
            assert!(!self.lose_bridge, "bridge failed after injection");
            self.next
        }
        fn lookup_receipt(&self, _: OperationId, _: u128) -> Option<Delivery> {
            self.lookup
        }
        fn stop(&mut self) -> bool {
            self.events.push("stop");
            self.stop_ok
        }
    }
    fn session() -> Session {
        Session::new(
            Epochs {
                generation: 1,
                fence: 1,
                controller: 1,
                geometry: 1,
            },
            100,
            5,
        )
    }
    fn fake() -> FakeTransport {
        FakeTransport {
            revoke_ok: true,
            release_ok: true,
            stop_ok: true,
            next: InjectResult::Acknowledged,
            ..Default::default()
        }
    }
    fn action(o: Observation, id: u128, _at: Tick) -> Action {
        Action {
            operation: id,
            fingerprint: id + 99,
            observation: o.id,
            epochs: o.epochs,
        }
    }

    #[test]
    fn injection_requires_fresh_complete_binding_and_is_one_shot() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        t.now = 1;
        let o = s.observe(&t).unwrap();
        t.now = 7;
        assert_eq!(
            s.act(&mut t, action(o, 1, 7)).unwrap_err(),
            Error::Observation
        ); // age six
        t.now = 8;
        let o = s.observe(&t).unwrap();
        assert_eq!(
            s.act(&mut t, action(o, 2, 9)).unwrap().delivery,
            Delivery::Delivered
        );
        assert_eq!(
            s.act(&mut t, action(o, 3, 9)).unwrap_err(),
            Error::Observation
        );
        let mut stale = action(o, 4, 9);
        stale.epochs.geometry += 1;
        assert_eq!(s.act(&mut t, stale).unwrap_err(), Error::Observation);
    }
    #[test]
    fn takeover_waits_for_both_revocation_and_input_release() {
        let mut s = session();
        s.grant_agent(true).unwrap();
        let mut t = fake();
        t.release_ok = false;
        assert_eq!(s.take_over(&mut t), Err(Error::RevokeUnacknowledged));
        assert_eq!(s.lifecycle, Lifecycle::Fenced);
        assert_eq!(s.holder, Holder::None);
        assert_eq!(t.events, ["revoke", "release"]);
    }

    #[test]
    fn admission_requires_explicit_owner_approval_and_pause_cannot_be_bypassed() {
        let mut s = session();
        assert_eq!(s.grant_agent(false), Err(Error::State));
        assert_eq!(s.holder(), Holder::None);
        s.grant_agent(true).unwrap();
        let mut t = fake();
        s.pause(&mut t).unwrap();
        assert_eq!(s.grant_agent(true), Err(Error::State));
        assert_eq!(s.holder(), Holder::None);
        assert_eq!(t.events, ["revoke", "release"]);
    }
    #[test]
    fn owner_takeover_invalidates_old_observations_and_handback_recaptures() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        t.now = 1;
        let old = s.observe(&t).unwrap();
        s.take_over(&mut t).unwrap();
        assert_eq!(s.holder, Holder::Human);
        assert_eq!(
            {
                t.now = 3;
                s.return_to_agent(&mut t).unwrap().epochs.controller
            },
            old.epochs.controller + 2
        );
        assert_eq!(s.lifecycle, Lifecycle::Agent);
        assert_eq!(
            s.act(&mut t, action(old, 3, 4)).unwrap_err(),
            Error::Observation
        );
    }
    #[test]
    fn uncertain_delivery_is_receipted_and_never_blindly_retried() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        t.now = 1;
        let o = s.observe(&t).unwrap();
        t.next = InjectResult::AckLost;
        let a = action(o, 9, 2);
        assert_eq!(s.act(&mut t, a).unwrap().delivery, Delivery::Uncertain);
        assert_eq!(s.receipt(9).unwrap().delivery, Delivery::Uncertain);
        assert_eq!(s.act(&mut t, a).unwrap().delivery, Delivery::Uncertain);
        assert_eq!(
            s.act(
                &mut t,
                Action {
                    operation: 9,
                    fingerprint: 1000,
                    ..a
                }
            )
            .unwrap()
            .delivery,
            Delivery::Conflict
        );
        assert_eq!(t.dispatches, [9]);
        assert!(s.has_uncertain_effect());
    }
    #[test]
    fn uncertain_effect_blocks_new_mutation_but_stop_remains_available() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        t.now = 1;
        let o = s.observe(&t).unwrap();
        t.next = InjectResult::AckLost;
        s.act(&mut t, action(o, 1, 2)).unwrap();
        t.now = 3;
        assert_eq!(s.observe(&t).unwrap_err(), Error::Authority);
        assert_eq!(s.stop(&mut t), Ok(()));
        assert_eq!(s.lifecycle, Lifecycle::Stopped);
    }

    #[test]
    fn reconciliation_clears_uncertainty_without_resending() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        t.now = 1;
        let o = s.observe(&t).unwrap();
        t.next = InjectResult::AckLost;
        s.act(&mut t, action(o, 7, 2)).unwrap();
        assert_eq!(
            {
                t.lookup = Some(Delivery::Delivered);
                s.reconcile(&t, 7)
            }
            .unwrap()
            .delivery,
            Delivery::Delivered
        );
        assert_eq!(t.dispatches, [7]);
        t.now = 3;
        let o = s.observe(&t).unwrap();
        assert_eq!(
            s.act(&mut t, action(o, 8, 4)).unwrap().delivery,
            Delivery::Uncertain
        );
        assert_eq!(t.dispatches, [7, 8]);
    }
    #[test]
    fn stop_unproven_keeps_session_fenced() {
        let mut s = session();
        let mut t = fake();
        t.stop_ok = false;
        assert_eq!(s.stop(&mut t), Err(Error::StopUnproven));
        assert_eq!(s.lifecycle, Lifecycle::Fenced);
    }
    #[test]
    fn expiry_and_lost_authority_have_zero_transport_effects() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        t.now = 98;
        let o = s.observe(&t).unwrap();
        t.now = 100;
        assert_eq!(
            s.act(&mut t, action(o, 1, 100)).unwrap_err(),
            Error::Observation
        );
        assert!(t.dispatches.is_empty());
        t.now = 99;
        let mut stale = action(o, 2, 99);
        stale.epochs.fence += 1;
        assert_eq!(s.act(&mut t, stale).unwrap_err(), Error::Observation);
        assert!(t.dispatches.is_empty());
    }

    #[test]
    fn host_stop_survives_failed_guest_revocation_and_counter_exhaustion() {
        for epoch in [1, u64::MAX] {
            let mut s = session();
            s.epochs.controller = epoch;
            let mut t = fake();
            t.revoke_ok = false;
            s.stop(&mut t).unwrap();
            s.stop(&mut t).unwrap();
            assert_eq!(t.events.iter().filter(|e| **e == "stop").count(), 1);
            assert_eq!(s.lifecycle(), Lifecycle::Stopped);
        }
    }

    #[test]
    fn expired_handback_leaves_no_controller() {
        let mut s = session();
        let mut t = fake();
        s.take_over(&mut t).unwrap();
        t.now = 100;
        assert_eq!(s.return_to_agent(&mut t), Err(Error::Authority));
        assert_eq!(s.holder(), Holder::None);
        assert_eq!(s.lifecycle(), Lifecycle::Paused);
    }

    #[test]
    fn newer_observation_supersedes_even_unexpired_pixels() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        let stale = s.observe(&t).unwrap();
        let latest = s.observe(&t).unwrap();
        assert_eq!(s.act(&mut t, action(stale, 1, 0)), Err(Error::Observation));
        s.act(&mut t, action(latest, 2, 0)).unwrap();
        assert_eq!(t.dispatches, [2]);
    }

    #[test]
    fn bridge_unwind_preserves_uncertainty() {
        let mut s = session();
        let mut t = fake();
        s.grant_agent(true).unwrap();
        let a = action(s.observe(&t).unwrap(), 1, 0);
        t.lose_bridge = true;
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.act(&mut t, a))).is_err()
        );
        assert_eq!(s.act(&mut t, a).unwrap().delivery, Delivery::Uncertain);
        assert_eq!(s.observe(&t), Err(Error::Authority));
        assert_eq!(t.dispatches, [1]);
    }
}
