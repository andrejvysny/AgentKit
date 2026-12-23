//! On-demand model disclosure. The host supplies a qualified target and
//! checks the live foreground app, crop, owner, policy and consent. Preview
//! frames, human takeover pixels and serialized chat history have no input
//! path here. This API deliberately has no automatic fallback or retry.
use crate::{Epochs, Error, Observation, Session, Tick, Transport};
use zeroize::Zeroizing;

/// Half-open physical pixel coordinates inside the approved application.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

impl Crop {
    fn length(self) -> Option<usize> {
        if self.width == 0
            || self.height == 0
            || self.left.checked_add(self.width)? > 1920
            || self.top.checked_add(self.height)? > 1080
        {
            return None;
        }
        usize::try_from(self.width.checked_mul(self.height)?.checked_mul(4)?).ok()
    }
}

/// Host-authenticated references. No bearer credentials or raw model input.
#[derive(Clone, PartialEq, Eq)]
pub struct Scope {
    pub owner: u128,
    pub task: u128,
    pub application: u128,
    pub provider: String,
    pub model: String,
    pub crop: Crop,
    pub focus_revision: u64,
    pub damage_revision: u64,
    pub policy_revision: u64,
    pub epochs: Epochs,
}

/// An approval is specific to one fitted provider attempt. No Clone, Debug,
/// serialization, or cached image. The host consumes the attempt atomically
/// at the final send and rejects a repeated attempt ID after any outcome.
pub struct Attempt {
    pub id: u128,
    pub scope: Scope,
    pub deadline: Tick,
}

/// Trusted host boundary. Implementations must not retain borrowed pixels,
/// log them or forward them via a second provider. Capture must be restricted
/// to the approved application surface with no overlays or hidden windows.
pub trait VisionHost: Transport {
    /// Returns None on takeover, damage ambiguity, unqualified model, missing
    /// consent or an unknown foreground window.
    fn authorized_scope(&self, attempt: u128) -> Option<Scope>;
    /// Fitting precedes capture and uses the exact raw byte count.
    fn fits(&self, attempt: &Attempt, rgba_bytes: usize) -> bool;
    fn capture(&mut self, scope: &Scope) -> Option<Zeroizing<Vec<u8>>>;
    /// Atomically consume the attempt and validate scope and deadline at
    /// the provider boundary. False includes unknown delivery. Never retry.
    fn send_once(&mut self, attempt: &Attempt, rgba: &[u8]) -> bool;
}

impl Session {
    /// Only confirmed delivery produces an observation usable for an action.
    /// A failed fit, capture, authorization or send retires older observations.
    pub(crate) fn disclose<H: VisionHost>(
        &mut self,
        host: &mut H,
        mut attempt: Attempt,
    ) -> Result<Observation, Error> {
        self.observation = None;
        let scope = &attempt.scope;
        let length = scope.crop.length().ok_or(Error::Observation)?;
        attempt.deadline = attempt.deadline.min(self.lease_deadline);
        if [attempt.id, scope.owner, scope.task, scope.application].contains(&0)
            || scope.provider.trim().is_empty()
            || scope.model.trim().is_empty()
            || scope.epochs != self.epochs
            || self.holder != crate::Holder::Agent
            || self.lifecycle != crate::Lifecycle::Agent
            || self.unresolved
            || host.monotonic_now() >= attempt.deadline
            || host.authorized_scope(attempt.id).as_ref() != Some(scope)
            || !host.fits(&attempt, length)
        {
            return Err(Error::Authority);
        }
        let observation = self.observe(host)?;
        self.observation = None;
        let pixels = host.capture(scope).ok_or(Error::Observation)?;
        let now = host.monotonic_now();
        if pixels.len() != length
            || now >= attempt.deadline
            || !matches!(now.checked_sub(observation.captured_at), Some(age) if age <= self.observation_max_age)
            || host.authorized_scope(attempt.id).as_ref() != Some(scope)
        {
            return Err(Error::Observation);
        }
        if !host.send_once(&attempt, &pixels) {
            return Err(Error::Uncertain);
        }
        drop(pixels);
        let delivered = host.monotonic_now();
        if delivered >= attempt.deadline
            || !matches!(delivered.checked_sub(observation.captured_at), Some(age) if age <= self.observation_max_age)
        {
            return Err(Error::Observation);
        }
        self.observation = Some(observation);
        Ok(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Delivery, InjectResult};

    struct Host {
        scope: Option<Scope>,
        now: Tick,
        fits: bool,
        sent: usize,
        captures: usize,
        change: fn(&mut Host),
        acknowledged: bool,
    }

    impl Transport for Host {
        fn monotonic_now(&self) -> Tick {
            self.now
        }
        fn revoke(&mut self, _: Epochs) -> bool {
            true
        }
        fn release_all_inputs(&mut self, _: Epochs) -> bool {
            true
        }
        fn inject(&mut self, _: Action, _: Tick) -> InjectResult {
            InjectResult::Acknowledged
        }
        fn lookup_receipt(&self, _: u128, _: u128) -> Option<Delivery> {
            None
        }
        fn stop(&mut self) -> bool {
            true
        }
    }
    impl VisionHost for Host {
        fn authorized_scope(&self, _: u128) -> Option<Scope> {
            self.scope.clone()
        }
        fn fits(&self, _: &Attempt, bytes: usize) -> bool {
            self.fits && bytes == 16
        }
        fn capture(&mut self, _: &Scope) -> Option<Zeroizing<Vec<u8>>> {
            self.captures += 1;
            (self.change)(self);
            Some(Zeroizing::new(vec![42; 16]))
        }
        fn send_once(&mut self, attempt: &Attempt, pixels: &[u8]) -> bool {
            assert!(self.scope.take().as_ref() == Some(&attempt.scope));
            assert_eq!(pixels, &[42; 16]);
            self.sent += 1;
            self.acknowledged
        }
    }
    fn fixture() -> (Session, Host, Attempt) {
        let epochs = Epochs {
            generation: 1,
            fence: 1,
            controller: 1,
            geometry: 1,
        };
        let scope = Scope {
            owner: 1,
            task: 2,
            application: 3,
            provider: "synthetic".into(),
            model: "test".into(),
            crop: Crop {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
            },
            focus_revision: 1,
            damage_revision: 1,
            policy_revision: 1,
            epochs,
        };
        let mut session = Session::new(epochs, 100, 10);
        session.grant_agent(true).unwrap();
        (
            session,
            Host {
                scope: Some(scope.clone()),
                now: 1,
                fits: true,
                sent: 0,
                captures: 0,
                change: |_| {},
                acknowledged: true,
            },
            Attempt {
                id: 1,
                scope,
                deadline: 50,
            },
        )
    }
    #[test]
    fn fit_and_takeover_block_even_capture() {
        let (mut s, mut h, a) = fixture();
        h.fits = false;
        assert!(s.disclose(&mut h, a).is_err());
        assert_eq!(h.captures, 0);
        let (mut s, mut h, a) = fixture();
        s.take_over(&mut h).unwrap();
        assert!(s.disclose(&mut h, a).is_err());
        assert_eq!((h.captures, h.sent), (0, 0));
    }
    #[test]
    fn changed_scope_or_expiry_during_capture_sends_nothing() {
        let changes: [fn(&mut Host); 8] = [
            |h| h.scope = None,
            |h| h.scope.as_mut().unwrap().model = "other".into(),
            |h| h.scope.as_mut().unwrap().focus_revision += 1,
            |h| h.scope.as_mut().unwrap().damage_revision += 1,
            |h| h.scope.as_mut().unwrap().crop.left += 1,
            |h| h.scope.as_mut().unwrap().owner += 1,
            |h| h.scope.as_mut().unwrap().policy_revision += 1,
            |h| h.now = 50,
        ];
        for change in changes {
            let (mut s, mut h, a) = fixture();
            h.change = change;
            assert!(s.disclose(&mut h, a).is_err());
            assert_eq!((h.captures, h.sent), (1, 0));
            assert!(s.observation.is_none());
        }
    }
    #[test]
    fn only_a_confirmed_single_send_enables_input() {
        for acknowledged in [true, false] {
            let (mut s, mut h, a) = fixture();
            h.acknowledged = acknowledged;
            let replay = Attempt {
                id: a.id,
                scope: a.scope.clone(),
                deadline: a.deadline,
            };
            assert_eq!(s.disclose(&mut h, a).is_ok(), acknowledged);
            assert_eq!(s.observation.is_some(), acknowledged);
            assert!(s.disclose(&mut h, replay).is_err());
            assert_eq!(h.sent, 1);
        }
    }
}
