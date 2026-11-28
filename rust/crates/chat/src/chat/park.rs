//! The suspend sink that parks a chat turn on a human request.

use crate::ExecutionContext;
use async_trait::async_trait;
/// Parks the turn when a tool asked a human (ADR 0016 §2). The `run.waiting`
/// event and the pending records are already durable (the event sink wrote
/// them); this commits the park itself: status, attempt, lease, and the
/// request record that the answer path will settle.
pub(super) struct ParkSink {
    pub(super) context: ExecutionContext,
}

#[async_trait]
impl agentkit_core::SuspendSink for ParkSink {
    async fn park(
        &self,
        request: &agentkit_core::HumanRequestSpec,
        tool_call_id: &str,
    ) -> Result<(), agentkit_core::CoreError> {
        // The store releases the lease before this future publishes the
        // suspension. Keep heartbeat renewal outside that transition so a
        // successful park cannot look like stolen execution authority.
        let mut suspension = self.context.suspension.lock().await;
        let now = self.context.runtime.now_ms();
        let parked = self
            .context
            .store
            .park_turn(agentkit_store::ParkTurn {
                fence: self.context.fence.clone(),
                assistant_message: None,
                events: vec![],
                request: Some(agentkit_store::CreateAgentInput {
                    input_id: request.request_id.clone(),
                    session_id: self.context.task.scope_id.clone(),
                    kind: agentkit_store::AgentInputKind::HumanRequest,
                    content: request.content.clone(),
                    content_hash: request.content_hash.clone(),
                    target_task_id: Some(self.context.task.task_id.clone()),
                    on_settled: None,
                    attempt_id: Some(self.context.attempt_id.clone()),
                    tool_call_id: Some(tool_call_id.to_owned()),
                    expires_at: request.expires_at.clone(),
                }),
                now,
            })
            .await
            .map_err(|error| agentkit_core::CoreError::new("park_failed", &error.to_string()))?;
        // Idempotent replay: the deterministic request id parks once; a
        // second park of the same call finds the task already parked.
        let _ = parked;
        *suspension = Some(request.clone());
        Ok(())
    }
}
