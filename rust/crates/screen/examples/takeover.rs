//! Standalone walkthrough of agent action, owner takeover, stale-action
//! rejection, handback, and stop using a synthetic policy and transport.

use agentkit_screen::{
    Action, Delivery, Epochs, Holder, InjectResult, Observation, Session, Tick, Transport,
    Verification,
    durable::{DurableController, FileJournal},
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
    let epochs = Epochs {
        generation: 1,
        fence: 1,
        controller: 1,
        geometry: 1,
    };
    let journal_path = std::env::temp_dir().join(format!(
        "agentkit-screen-takeover-example-{}.wal",
        std::process::id()
    ));
    let journal = FileJournal::open(&journal_path)?;
    let session = Session::new(epochs, 1_000, 50);
    let mut controller = DurableController::new(session, journal);
    let mut transport = SyntheticTransport {
        now: 10,
        ..SyntheticTransport::default()
    };

    controller.grant_agent(true)?;

    let rejected_observation = controller.observe(&transport)?;
    let rejected = controller.act(&mut transport, action(rejected_observation, 1, 0xDEAD))?;
    assert_eq!(rejected.delivery, Delivery::NotDispatched);
    println!("policy rejection: {:?}", rejected.delivery);

    transport.now += 1;
    let agent_observation = controller.observe(&transport)?;
    let delivered = controller.act(&mut transport, action(agent_observation, 2, 0xA1))?;
    assert_eq!(delivered.delivery, Delivery::Delivered);
    controller.verify(2, Verification::Verified)?;
    println!("agent action: {:?}", delivered.delivery);

    controller.take_over(&mut transport)?;
    assert_eq!(controller.session().holder(), Holder::Human);
    let stale = controller.act(&mut transport, action(agent_observation, 3, 0xA1));
    assert!(
        stale.is_err(),
        "takeover must reject the agent's old observation"
    );
    println!("stale action after takeover: rejected");

    transport.now += 1;
    let handback_observation = controller.return_to_agent(&mut transport)?;
    let handed_back = controller.act(&mut transport, action(handback_observation, 4, 0xB2))?;
    assert_eq!(handed_back.delivery, Delivery::Delivered);
    controller.verify(4, Verification::Verified)?;
    println!("handback action: {:?}", handed_back.delivery);

    controller.stop(&mut transport)?;
    println!("stop: {:?}", controller.session().lifecycle());
    for event in transport.events {
        println!("  {event}");
    }
    std::fs::remove_file(journal_path)?;
    Ok(())
}
