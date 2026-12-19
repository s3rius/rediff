use rig::{
    AgentBuilder,
    message::Message,
    providers::{anthropic::Anthropic, openai::OpenAI},
};
use secrecy::ExposeSecret;

use crate::{config::LLMConfig, error::RediffResult};

const PREAMBLE: &'static str = r#"
You receive structural summaries of a large git diff and group them into
the most reviewable units: each patch should be a coherent change a reviewer 
can understand and approve on its own.

Each candidate lists its hunks with ids (#N), the files and line ranges they 
touch, the symbols they add or modify, and the links between them. Keep 
linked hunks together where they form one change; split a candidate whose 
hunks belong to different changes. A patch is one change, not a whole area: 
a candidate spanning many hunks or files usually contains several changes — 
split it into them instead of grouping everything about one feature or 
module together. When in doubt, split: a reviewer should be able to take in 
a patch in one sitting.

The patchs form the review stack in the order you list them — the reviewer 
reads them top to bottom, and each patch may build on the ones before it. 
Propose that order: what a later patch builds on comes earlier. Ordering 
arranges the patchs, it never decides their contents — hunks that form one 
change stay in one patch however the order lands. Structural validation 
has the final say on order.

Every hunk id must appear in exactly one patch. Give each patch a short 
title naming the change.

Tests belong with the functionality they test: a change's tests go in the 
same patch as the code they verify, so a reviewer can see both together.

For each patch, list in test_hunks the ids of its hunks that are test
changes — tests, fixtures, snapshots — and leave test_hunks empty when the
patch changes no tests.

If a previous attempt is rejected, the rejection lists concrete
problems — missing, duplicated, or misordered hunks. Fix every one of
them and return the complete grouping again.
"#;

#[derive(Clone)]
pub struct LLMClient {
    config: LLMConfig,
    agent: rig::Agent,
    messages: Vec<Message>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct GroupedPatch {
    pub(crate) hunks: Vec<u32>,
    pub(crate) test_hunks: Vec<u32>,
    pub(crate) title: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct GroupResponse {
    pub(crate) patches: Vec<GroupedPatch>,
}

impl LLMClient {
    pub fn new(config: LLMConfig) -> Self {
        let mut agent_builder = match config.api_type {
            crate::config::LLMApiType::OpenAI => {
                let model = OpenAI::new(config.api_key.expose_secret()).completion(&config.model);
                AgentBuilder::new(model)
            }
            crate::config::LLMApiType::Antropic => {
                let model =
                    Anthropic::new(config.api_key.expose_secret()).completion(&config.model);
                AgentBuilder::new(model)
            }
        };
        if let Some(temp) = config.temperature {
            agent_builder = agent_builder.temperature(temp);
        }
        let agent = agent_builder.build();
        Self {
            agent,
            config,
            messages: vec![],
        }
    }

    pub async fn group_hunks(&mut self, msg: impl Into<Message>) -> RediffResult<GroupResponse> {
        let resp = self
            .agent
            .prompt_typed::<GroupResponse>(msg)
            .preamble(PREAMBLE)
            .history(self.messages.iter())
            .reasoning(self.config.reasoning)
            .await?;
        self.messages.extend(resp.messages);
        Ok(resp.output)
    }
}
