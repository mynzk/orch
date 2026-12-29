use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use agent_client::{ClientNotification, ConnectionState, DaemonClient};
use agent_protocol::{
    DeltaField, ItemId, ServerEvent, Session, SessionId, TimelineItem, Turn, TurnId, PLAN_TOOL, QUESTION_TOOL,
};
use tokio::sync::{mpsc, oneshot};

use crate::task_alerts::Alert;

#[derive(Debug, Clone)]
pub struct CoalescedDelta {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub item_id: ItemId,
    pub field: DeltaField,
    pub delta: String,
    /// `delta` 接在整段文字的第几个字节后面；旧版 daemon 不提供
    pub offset: Option<usize>,
    pub is_final: bool,
}

#[derive(Debug, Default)]
pub struct UiBatch {
    pub connection_state: Option<ConnectionState>,
    pub resync_required: bool,
    pub updated_sessions: Vec<Session>,
    pub updated_turns: Vec<Turn>,
    pub added_items: Vec<TimelineItem>,
    pub updated_items: Vec<TimelineItem>,
    pub deltas: Vec<CoalescedDelta>,
    /// 哪些任务在等用户确认或回答，等的是什么
    pub approvals: Vec<(SessionId, Alert)>,
    /// 从队列里拿掉了的轮次
    pub removed_turns: Vec<(SessionId, TurnId)>,
}

impl UiBatch {
    fn is_empty(&self) -> bool {
        self.connection_state.is_none()
            && !self.resync_required
            && self.updated_sessions.is_empty()
            && self.updated_turns.is_empty()
            && self.added_items.is_empty()
            && self.updated_items.is_empty()
            && self.deltas.is_empty()
            && self.approvals.is_empty()
            && self.removed_turns.is_empty()
    }
}

/// 在 Tokio Runtime 上执行异步 Future，并通过纯 oneshot 将结果桥接回 GPUI 主线程
pub async fn run_on_tokio<F, T>(rt: &tokio::runtime::Runtime, fut: F) -> T
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    rt.spawn(async move {
        let out = fut.await;
        let _ = tx.send(out);
    });
    rx.await.expect("tokio bridge task dropped")
}

/// 启动 16ms 合批 Stream Pump，避免每个 Token 都触发一次 GPUI 布局重绘
pub fn spawn_stream_pump(
    rt: &tokio::runtime::Runtime,
    client: DaemonClient,
) -> mpsc::UnboundedReceiver<UiBatch> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut sub = client.subscribe();

    rt.spawn(async move {
        let mut batch = UiBatch::default();
        let mut delta_index: HashMap<(String, u8), usize> = HashMap::new();
        let flush_interval = Duration::from_millis(16);

        loop {
            let sleep = tokio::time::sleep(flush_interval);
            tokio::pin!(sleep);

            loop {
                tokio::select! {
                    notif_res = sub.recv() => {
                        match notif_res {
                            Ok(notif) => {
                                let urgent = push_notification(&mut batch, &mut delta_index, notif);
                                if urgent {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                batch.resync_required = true;
                                break;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                if !batch.is_empty() {
                                    let _ = tx.send(batch);
                                }
                                return;
                            }
                        }
                    }
                    _ = &mut sleep, if !batch.is_empty() => {
                        break;
                    }
                }
            }

            if !batch.is_empty() {
                let to_send = std::mem::take(&mut batch);
                delta_index.clear();
                if tx.send(to_send).is_err() {
                    return;
                }
            }
        }
    });

    rx
}

fn field_key(field: DeltaField) -> u8 {
    match field {
        DeltaField::ThinkingText => 0,
        DeltaField::AssistantText => 1,
        DeltaField::ToolOutput => 2,
    }
}

fn push_notification(
    batch: &mut UiBatch,
    delta_index: &mut HashMap<(String, u8), usize>,
    notif: ClientNotification,
) -> bool {
    match notif {
        ClientNotification::ConnectionChanged(st) => {
            batch.connection_state = Some(st);
            true
        }
        ClientNotification::ResyncRequired { .. } => {
            batch.resync_required = true;
            true
        }
        ClientNotification::Event(env) => match env.event {
            ServerEvent::SessionUpdated { session } => {
                batch.updated_sessions.push(session);
                true
            }
            ServerEvent::TurnUpdated { turn } => {
                batch.updated_turns.push(turn);
                true
            }
            ServerEvent::TimelineItemAdded { item } => {
                batch.added_items.push(item);
                false
            }
            ServerEvent::TimelineItemUpdated { item } => {
                batch.updated_items.push(item);
                false
            }
            ServerEvent::TimelineItemDelta {
                session_id,
                turn_id,
                item_id,
                field,
                delta,
                offset,
                is_final,
            } => {
                let key = (item_id.0.clone(), field_key(field));
                if let Some(&idx) = delta_index.get(&key) {
                    let entry = &mut batch.deltas[idx];
                    entry.delta.push_str(&delta);
                    entry.is_final |= is_final;
                } else {
                    let idx = batch.deltas.len();
                    delta_index.insert(key, idx);
                    batch.deltas.push(CoalescedDelta {
                        session_id,
                        turn_id,
                        item_id,
                        field,
                        delta,
                        offset,
                        is_final,
                    });
                }
                is_final
            }
            ServerEvent::ApprovalRequested { session_id, tool_name, description, .. } => {
                let alert = match tool_name.as_str() {
                    QUESTION_TOOL => Alert::NeedsAnswer(description.lines().next().unwrap_or_default().to_string()),
                    PLAN_TOOL => Alert::NeedsPlanReview,
                    _ => Alert::NeedsApproval(tool_name),
                };
                batch.approvals.push((session_id, alert));
                true
            }
            ServerEvent::TurnRemoved { session_id, turn_id } => {
                batch.removed_turns.push((session_id, turn_id));
                true
            }
        },
    }
}
#[cfg(test)]
mod tests {
    use agent_protocol::{ApprovalId, EventEnvelope};

    use super::*;

    #[test]
    fn a_question_is_announced_by_what_it_asks() {
        let sess = SessionId::new();
        let mut batch = UiBatch::default();
        let asked = [("Bash", "rm a.txt"), (QUESTION_TOOL, "用哪个数据库？\n还要什么？"), (PLAN_TOOL, "")];
        for (tool, description) in asked {
            let event = ServerEvent::ApprovalRequested {
                approval_id: ApprovalId::new(),
                session_id: sess.clone(),
                turn_id: TurnId::new(),
                tool_name: tool.into(),
                description: description.into(),
            };
            let envelope = EventEnvelope { seq: 1, timestamp_ms: 0, event };
            assert!(push_notification(&mut batch, &mut HashMap::new(), ClientNotification::Event(envelope)));
        }
        let expected =
            [Alert::NeedsApproval("Bash".into()), Alert::NeedsAnswer("用哪个数据库？".into()), Alert::NeedsPlanReview];
        assert_eq!(batch.approvals, expected.map(|alert| (sess.clone(), alert)));
    }
}
