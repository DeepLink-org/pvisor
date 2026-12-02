use crate::api::AgentKind;
use crate::api::AgentProfile;
#[cfg(test)]
use crate::api::{
    AgentResult, AgentStatus, RESULT_SCHEMA_VERSION, ReplayPhase, ReplayQuality, ReplayResult,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const PLAN_SCHEMA_VERSION: &str = "sandbox-replay.plan/v1";
pub(crate) const CLAUDE_CODE_VERSION_REQUIREMENT: &str = "2.1.119 or 2.1.154 or newer 2.1.x";
const CLAUDE_CODE_LEGACY_VERSION: (u64, u64, u64) = (2, 1, 119);
const CLAUDE_CODE_MIN_VERSION: (u64, u64, u64) = (2, 1, 154);

pub(crate) fn claude_code_version_supported(version: &str) -> bool {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let (Ok(major), Ok(minor), Ok(patch)) = (
        major.parse::<u64>(),
        minor.parse::<u64>(),
        patch.parse::<u64>(),
    ) else {
        return false;
    };
    let version = (major, minor, patch);
    major == 2
        && minor == 1
        && (version == CLAUDE_CODE_LEGACY_VERSION || version >= CLAUDE_CODE_MIN_VERSION)
}

impl FromStr for AgentKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "claude-code" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "mini-swe-agent" => Ok(Self::MiniSweAgent),
            "openhands" => Ok(Self::Openhands),
            "opencode" => Ok(Self::Opencode),
            "pi-agent" => Ok(Self::PiAgent),
            "swe-agent" => Ok(Self::SweAgent),
            other => Err(format!(
                "unsupported agent {other:?}; expected claude-code, codex, mini-swe-agent, openhands, opencode, pi-agent, or swe-agent"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolCall {
    pub(crate) ordinal: usize,
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) arguments: Value,
    #[serde(skip)]
    pub(crate) original_observation: Value,
    #[serde(skip)]
    pub(crate) original_is_error: bool,
    #[serde(skip)]
    pub(crate) native: Value,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolBatch {
    pub(crate) ordinal: usize,
    pub(crate) native_locator: String,
    pub(crate) tool_calls: Vec<ToolCall>,
    #[serde(skip)]
    pub(crate) assistant_text: String,
    #[serde(skip)]
    pub(crate) native: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct ReplayPlan {
    pub(crate) agent: AgentKind,
    pub(crate) source_path: PathBuf,
    pub(crate) source_sha256: String,
    pub(crate) after_step: usize,
    pub(crate) batches: Vec<ToolBatch>,
    pub(crate) prefix_model_turns: usize,
    pub(crate) native: Value,
    pub(crate) original_next_action: Option<Value>,
}

impl ReplayPlan {
    pub(crate) fn calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.batches
            .iter()
            .flat_map(|batch| batch.tool_calls.iter())
    }

    pub(crate) fn public_value(&self) -> Value {
        serde_json::json!({
            "schema_version": PLAN_SCHEMA_VERSION,
            "agent": {
                "name": self.agent.as_str(),
                "version": self.agent.supported_version(),
                "profile": self.agent.profile(),
            },
            "source": {
                "path": self.source_path,
                "sha256": self.source_sha256,
            },
            "boundary": {
                "after_step": self.after_step,
                "complete_tool_batch": true,
                "prefix_model_turns": self.prefix_model_turns,
                "tool_calls": self.calls().count(),
            },
            "batches": self.batches,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FreshObservation {
    pub(crate) call_id: String,
    pub(crate) content: Value,
    pub(crate) is_error: bool,
    pub(crate) return_code: Option<i32>,
    pub(crate) duration_ms: u128,
    pub(crate) truncated: bool,
    #[serde(default)]
    pub(crate) metadata: BTreeMap<String, Value>,
}

#[derive(Debug)]
pub(crate) struct ReplayOutcome {
    pub(crate) status: String,
    pub(crate) reconstructed_path: Option<PathBuf>,
    pub(crate) continued_path: Option<PathBuf>,
    pub(crate) observations: Vec<FreshObservation>,
    pub(crate) continued_steps: usize,
    pub(crate) metadata: Value,
}

impl AgentProfile for AgentKind {
    fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::MiniSweAgent => "mini-swe-agent",
            Self::Openhands => "openhands",
            Self::Opencode => "opencode",
            Self::PiAgent => "pi-agent",
            Self::SweAgent => "swe-agent",
        }
    }
    fn supported_version(self) -> &'static str {
        match self {
            Self::ClaudeCode => "2.1.220",
            Self::Codex => "0.149.0",
            Self::MiniSweAgent => "2.4.6",
            Self::Openhands => "0.53.0",
            Self::Opencode => "1.17.7",
            Self::PiAgent => "0.83.0",
            Self::SweAgent => "1.1.0",
        }
    }
    fn profile(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code/2.1.220/native-resume-v1",
            Self::Codex => "codex/0.149.0/native-responses-jsonl-v1",
            Self::MiniSweAgent => "mini-swe-agent/2.4.6/native-messages-v1",
            Self::Openhands => "openhands/0.53.0/native-replay-v1",
            Self::Opencode => "opencode/1.17.7/native-events-jsonl-v1",
            Self::PiAgent => "pi-agent/0.83.0/native-rpc-events-v1",
            Self::SweAgent => "swe-agent/1.1.0/replay-then-live-v1",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay_plan(agent: AgentKind, marker: &str) -> ReplayPlan {
        ReplayPlan {
            agent,
            source_path: PathBuf::from(format!("/{marker}")),
            source_sha256: marker.into(),
            after_step: 1,
            batches: vec![ToolBatch {
                ordinal: 1,
                native_locator: marker.into(),
                tool_calls: Vec::new(),
                assistant_text: String::new(),
                native: serde_json::json!({"private": marker}),
            }],
            prefix_model_turns: 1,
            native: serde_json::json!({"private": marker}),
            original_next_action: None,
        }
    }

    #[test]
    fn replay_plan_preserves_public_fields_for_every_agent() {
        let plans = [
            replay_plan(AgentKind::ClaudeCode, "claude"),
            replay_plan(AgentKind::Codex, "codex"),
            replay_plan(AgentKind::MiniSweAgent, "mini"),
            replay_plan(AgentKind::Openhands, "openhands"),
            replay_plan(AgentKind::Opencode, "opencode"),
            replay_plan(AgentKind::PiAgent, "pi"),
            replay_plan(AgentKind::SweAgent, "swe"),
        ];

        for plan in plans {
            assert_eq!(plan.after_step, 1);
            assert_eq!(plan.prefix_model_turns, 1);
            assert_eq!(plan.calls().count(), 0);
            assert_eq!(plan.public_value()["agent"]["name"], plan.agent.as_str());
            assert!(!plan.source_sha256.is_empty());
        }
    }

    #[test]
    fn v3_result_serializes_typed_execution_state() {
        let result = ReplayResult {
            schema_version: RESULT_SCHEMA_VERSION,
            phase: ReplayPhase::Replayed,
            quality: ReplayQuality::Degraded,
            agent_status: AgentStatus::NotStarted,
            run_id: "replay-1".into(),
            agent: AgentResult {
                kind: "claude-code".into(),
                version: "2.1.220".into(),
                entrypoint: None,
                launch_source: "runtime_manifest".into(),
                disallowed_tools: Vec::new(),
            },
            after_step: 1,
            replayed_tool_calls: 1,
            prefix_model_turns: 1,
            continued_steps: 0,
            state_dir: PathBuf::from("/state/replay-1"),
            output_dir: PathBuf::from("/output/replay-1"),
            artifacts: Vec::new(),
            failure: None,
            retryable: false,
            metadata: Value::Null,
        };

        let value = serde_json::to_value(result).unwrap();
        assert_eq!(value["schema_version"], "sandbox-playback.result/v3");
        assert_eq!(value["phase"], "replayed");
        assert_eq!(value["quality"], "degraded");
        assert_eq!(value["agent_status"], "not_started");
        assert_eq!(value["failure"], Value::Null);
    }
}
