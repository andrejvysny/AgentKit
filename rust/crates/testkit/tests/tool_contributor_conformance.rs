//! The tool contributor suite ([`agentkit_testkit::conformance::tool_contributor`],
//! ADR 0050) against the static contributor: legacy registry tools offered
//! through `agentkit_governance::StaticToolContributor`.

use agentkit_core::{SessionToolContributor, Tool, ToolRegistry};
use agentkit_governance::StaticToolContributor;
use agentkit_testkit::conformance::tool_contributor::{self, ContributorFixture};
use std::sync::Arc;

struct Static;

impl ContributorFixture for Static {
    fn contributor(&self, tools: Vec<Arc<dyn Tool>>) -> Arc<dyn SessionToolContributor> {
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool).expect("the suite's tools register");
        }
        Arc::new(StaticToolContributor::new(Arc::new(registry)))
    }
}

#[tokio::test]
async fn the_static_contributor_passes_the_tool_contributor_suite() {
    tool_contributor::run(|| async { Static }).await;
}
