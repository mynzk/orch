use serde::{Deserialize, Serialize};

use crate::models::{
    ApprovalId, ItemId, Session, SessionId, TimelineItem, Turn, TurnId,
};

/// 带全局单调递增序列号的事件信封，用于断线重放与去重
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub event: ServerEvent,
}

/// 增量字段目标（避免流式输出时整段重传）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaField {
    ThinkingText,
    AssistantText,
    ToolOutput,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ServerEvent {
    SessionUpdated {
        session: Session,
    },
    TurnUpdated {
        turn: Turn,
    },
    /// 排队中的一轮被拿掉了，它的内容也一起没了
    TurnRemoved {
        session_id: SessionId,
        turn_id: TurnId,
    },
    TimelineItemAdded {
        item: TimelineItem,
    },
    TimelineItemUpdated {
        item: TimelineItem,
    },
    TimelineItemDelta {
        session_id: SessionId,
        turn_id: TurnId,
        item_id: ItemId,
        field: DeltaField,
        delta: String,
        /// 这一段接在整段文字的第几个字节后面。中途才取到快照的客户端靠它判断哪些已经有了
        #[serde(default)]
        offset: Option<usize>,
        is_final: bool,
    },
    ApprovalRequested {
        session_id: SessionId,
        turn_id: TurnId,
        approval_id: ApprovalId,
        tool_name: String,
        description: String,
    },
}