//! 手动继续的凭据由处理 Interrupt 的宿主持有。普通取消、关闭、预算耗尽
//! 和扩展终止都会复用部分中断链路，不能单凭 Interrupted 或模型文本恢复资格。

use super::session::Session;
use super::turn_context::TurnContext;
use crate::state::ActiveTurn;
use crate::state::TaskKind;
use codex_history::ManualInterruptOrigin;
use codex_history::RolloutEventMetadata;
use codex_history::RolloutItem;
use codex_protocol::RolloutId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;

struct ManualInterrupt;

impl ActiveTurn {
    /// 仅在持有活动槽或刚取走其所有权时调用，避免中断标记落到继任任务。
    pub(crate) fn mark_manual_interrupt(&self) {
        if let Some(task) = &self.task
            && task.kind == TaskKind::Regular
            && self.admitted
        {
            task.turn_context.extension_data.insert(ManualInterrupt);
        }
    }
}

impl Session {
    /// 终态发布前记录资格。若旧任务异步清理时已有新任务注册，旧回执不得覆盖新任务。
    pub(super) async fn manual_interrupt_metadata(
        &self,
        turn: &TurnContext,
        event: &TurnAbortedEvent,
    ) -> Option<RolloutEventMetadata> {
        turn.extension_data.remove::<ManualInterrupt>()?;
        if !is_stopped(event, &turn.sub_id) || turn.terminal_error.lock().await.is_some() {
            return None;
        }
        let mut state = self.state.lock().await;
        if state.last_started_turn_id.as_ref() != Some(&turn.sub_id) {
            return None;
        }
        state.last_manually_interrupted_turn_id = Some(turn.sub_id.clone());
        Some(RolloutEventMetadata {
            rejected_audio_file_ids: Vec::new(),
            manual_interrupt_rollout_id: Some(ManualInterruptOrigin::Rollout(
                state.manual_continuation_rollout_id?,
            )),
        })
    }
}

fn is_stopped(event: &TurnAbortedEvent, turn_id: &str) -> bool {
    event.turn_id.as_deref() == Some(turn_id)
        && event.reason == TurnAbortReason::Interrupted
        && event.error.is_none()
}

/// 只使用最后一次启动对应的终态，旧格式缺失来源、历史回退和跨线程复制均不推断。
pub(super) fn restore(
    rollout_id: RolloutId,
    last_started: Option<&str>,
    history: &[RolloutItem],
) -> bool {
    let Some(id) = last_started else {
        return false;
    };
    for item in history.iter().rev() {
        let RolloutItem::EventMsg { event, metadata } = item else {
            continue;
        };
        match event {
            EventMsg::TurnAborted(event) if event.turn_id.as_deref() == Some(id) => {
                let owner = metadata
                    .as_ref()
                    .and_then(|meta| meta.manual_interrupt_rollout_id.as_ref());
                return is_stopped(event, id)
                    && matches!(owner, Some(ManualInterruptOrigin::Rollout(saved)) if *saved == rollout_id);
            }
            EventMsg::TurnComplete(done) if done.turn_id == id => return false,
            EventMsg::TurnStarted(_) | EventMsg::ThreadRolledBack(_) => return false,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::ThreadId;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::path::Path;

    /// 旧事件仍可读。跨线程 fork、未来未知来源、权限失败、迟到的旧回执不能恢复资格。
    #[test]
    fn manual_continuation_requires_matching_durable_origin() -> anyhow::Result<()> {
        let owner = ThreadId::new();
        let other = ThreadId::new();
        let mut record = json!({
            "type": "event_msg",
            "payload": { "type": "turn_aborted", "turn_id": "stop", "reason": "interrupted" },
        });
        let old: RolloutItem = serde_json::from_value(record.clone())?;
        assert!(!restore(owner, Some("stop"), &[old]));
        record["manual_interrupt_rollout_id"] = json!({"future": true});
        let unknown: RolloutItem = serde_json::from_value(record.clone())?;
        assert_eq!(
            serde_json::to_value(&unknown)?["manual_interrupt_rollout_id"],
            record["manual_interrupt_rollout_id"]
        );
        assert!(!restore(owner, Some("stop"), &[unknown]));
        record["manual_interrupt_rollout_id"] = json!(owner);
        let stopped: RolloutItem = serde_json::from_value(record.clone())?;
        let wire = serde_json::to_value(&stopped)?;
        assert_eq!(wire["manual_interrupt_rollout_id"], json!(owner));
        assert!(wire["payload"].get("manual_interrupt_rollout_id").is_none());
        let retained = [serde_json::from_value(wire)?];
        assert!(restore(owner, Some("stop"), &retained));
        assert!(!restore(owner, Some("other"), &retained));
        assert!(!restore(other, Some("stop"), &retained));
        record["payload"]["error"] = json!({ "message": "synthetic", "codex_error_info": null });
        let failed: RolloutItem = serde_json::from_value(record)?;
        let rollback = RolloutItem::EventMsg(EventMsg::ThreadRolledBack(
            codex_protocol::protocol::ThreadRolledBackEvent { num_turns: 1 },
        ));
        assert!(!restore(owner, Some("stop"), &[stopped.clone(), rollback]));
        assert!(!restore(owner, Some("stop"), &[stopped, failed]));
        Ok(())
    }

    /// 分页回退后线程 ID 与被保留的最后手停轮都相同，只有文件名中的记录 ID 改变。
    #[test]
    fn manual_continuation_rejects_a_reverted_paginated_prefix() -> anyhow::Result<()> {
        let thread = ThreadId::new();
        let replacement = RolloutId::new();
        let stem = format!("rollout-2026-01-01T01-02-03-{thread}");
        let original = format!("{stem}.jsonl");
        let reverted = format!("{stem}_{replacement}.jsonl");
        let original_id =
            codex_rollout::rollout_id_from_path(Path::new(&original)).expect("original id");
        let reverted_id =
            codex_rollout::rollout_id_from_path(Path::new(&reverted)).expect("reverted id");
        let prefix = [serde_json::from_value(json!({
            "type": "event_msg",
            "payload": { "type": "turn_aborted", "turn_id": "stop", "reason": "interrupted" },
            "manual_interrupt_rollout_id": original_id,
        }))?];
        assert!(restore(original_id, Some("stop"), &prefix));
        assert!(!restore(reverted_id, Some("stop"), &prefix));
        Ok(())
    }
}
