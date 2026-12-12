use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

pub(super) const DIRECT_INPUT_TO_MULTI_AGENT_V2_SUBAGENT_ERROR: &str =
    "direct app-server input is not allowed for multi-agent v2 sub-agents";

/// Capability reported for a loaded thread.
///
/// Loaded threads accept targeted input, including multi-agent v2 spawned
/// children. Unloaded child routing remains owner-controlled.
pub(super) const fn loaded_thread_can_accept_direct_input() -> bool {
    true
}

/// Owner-controlled input policy for persisted children and direct history injection.
///
/// Loaded-thread capability responses use [`loaded_thread_can_accept_direct_input`].
/// Loaded children bypass this policy for ordinary turn start and steering. Raw
/// history injection permits only runtime mailbox items on those children.
pub(super) fn can_accept_direct_input(
    multi_agent_version: Option<MultiAgentVersion>,
    session_source: &SessionSource,
) -> bool {
    !multi_agent_version.is_some_and(MultiAgentVersion::uses_v2_runtime)
        || !matches!(
            session_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        )
}
