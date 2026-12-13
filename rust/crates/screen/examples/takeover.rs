//! Standalone walkthrough of agent action, owner takeover, stale-action
//! rejection, handback, and stop using a synthetic policy and transport.

use agentkit_screen::{
    Action, Delivery, Epochs, Holder, InjectResult, Observation, Session, Tick, Transport,
};

#[derive(Default)]
struct SyntheticTransport {
    now: Tick,
    events: Vec<String>,
}

impl Transport for SyntheticTransport {
    fn monotonic_now(&self) -> Tick {
        self.now
    }

    fn revoke(&mut self, epochs: Epochs) -> bool {
        self.events
            .push(format!("revoke controller {}", epochs.controller));
        true
    }

    fn release_all_inputs(&mut self, epochs: Epochs) -> bool {
        self.events
            .push(format!("release inputs controller {}", epochs.controller));
        true
    }

    fn inject(&mut self, action: Action, lease_deadline: Tick) -> InjectResult {
        if self.now >= lease_deadline {
            self.events
                .push(format!("refuse op {}: lease expired", action.operation));
            return InjectResult::Refused;
        }
        if !matches!(action.fingerprint, 0xA1 | 0xB2) {
            self.events.push(format!(
                "refuse op {}: policy denied fingerprint",
                action.operation
            ));
            return InjectResult::Refused;
        }
        self.events.push(format!("inject op {}", action.operation));
        InjectResult::Acknowledged
    }

    fn lookup_receipt(&self, _operation: u128, _fingerprint: u128) -> Option<Delivery> {
        None
    }

    fn stop(&mut self) -> bool {
        self.events.push("stop confirmed".to_owned());
        true
    }
}

fn action(observation: Observation, operation: u128, fingerprint: u128) -> Action {
    Action {
        operation,
        fingerprint,
        observation: observation.id,
        epochs: observation.epochs,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut session = Session::new(
        Epochs {
            generation: 1,
            fence: 1,
            controller: 1,
            geometry: 1,
        },
        1_000,
        50,
    );
    let mut transport = SyntheticTransport {
        now: 10,
        ..SyntheticTransport::default()
    };

    session.grant_agent(true)?;

    let rejected_observation = session.observe(&transport)?;
    let rejected = session.act(&mut transport, action(rejected_observation, 1, 0xDEAD))?;
    assert_eq!(rejected.delivery, Delivery::NotDispatched);
    println!("policy rejection: {:?}", rejected.delivery);

    transport.now += 1;
    let agent_observation = session.observe(&transport)?;
    let delivered = session.act(&mut transport, action(agent_observation, 2, 0xA1))?;
    assert_eq!(delivered.delivery, Delivery::Delivered);
    println!("agent action: {:?}", delivered.delivery);

    session.take_over(&mut transport)?;
    assert_eq!(session.holder(), Holder::Human);
    let stale = session.act(&mut transport, action(agent_observation, 3, 0xA1));
    assert!(
        stale.is_err(),
        "takeover must reject the agent's old observation"
    );
    println!("stale action after takeover: rejected");

    transport.now += 1;
    let handback_observation = session.return_to_agent(&mut transport)?;
    let handed_back = session.act(&mut transport, action(handback_observation, 4, 0xB2))?;
    assert_eq!(handed_back.delivery, Delivery::Delivered);
    println!("handback action: {:?}", handed_back.delivery);

    session.stop(&mut transport)?;
    println!("stop: {:?}", session.lifecycle());
    for event in transport.events {
        println!("  {event}");
    }
    Ok(())
}
