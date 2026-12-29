//! 任务做完、出错或等待确认时，用户没在看就提醒一下。
//!
//! 这里只记「哪些任务有还没看到的消息」，以及怎么把它说成一条系统通知；
//! 用户是不是正在看，由主界面判断。
use std::collections::HashMap;

use agent_protocol::{Session, SessionId, SessionStatus, Turn, TurnStatus};
use gpui_kit::{App, SystemNotification};

use crate::panes::sidebar::display_title;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alert {
    Done,
    Failed,
    /// 等用户允许使用这个工具
    NeedsApproval(String),
    /// 等用户回答这个问题
    NeedsAnswer(String),
    /// 方案做好了，等用户批准
    NeedsPlanReview,
}

#[derive(Default)]
pub struct TaskAlerts {
    /// 最近一轮是怎么结束的。后面可能还有排队的，要等任务空闲下来才算数
    outcomes: HashMap<SessionId, TurnStatus>,
    unseen: HashMap<SessionId, Alert>,
}

impl TaskAlerts {
    pub fn turn_updated(&mut self, turn: &Turn) {
        let session_id = turn.session_id.clone();
        match turn.status {
            TurnStatus::Completed | TurnStatus::Failed => {
                self.outcomes.insert(session_id, turn.status);
            }
            // 后面排队的那条被取消，不影响前一轮的结果
            TurnStatus::Cancelled => {
                self.outcomes.entry(session_id).or_insert(turn.status);
            }
            TurnStatus::Running => {
                self.outcomes.remove(&session_id);
            }
            TurnStatus::Queued | TurnStatus::WaitingApproval => {}
        }
    }

    /// 任务全部做完时该提醒什么。用户自己停下的不用提醒，改名这类更新也不用
    pub fn finished(&mut self, session: &Session) -> Option<Alert> {
        if session.status != SessionStatus::Idle {
            return None;
        }
        match self.outcomes.remove(&session.id)? {
            TurnStatus::Completed => Some(Alert::Done),
            TurnStatus::Failed => Some(Alert::Failed),
            _ => None,
        }
    }

    pub fn unseen(&self) -> &HashMap<SessionId, Alert> {
        &self.unseen
    }

    /// 发一条系统通知。同一个任务只留最新的一条，点它时靠任务 id 认出是哪个
    pub fn show(&mut self, session: &Session, alert: Alert, cx: &App) {
        cx.show_system_notification(SystemNotification {
            tag: session.id.0.clone().into(),
            title: display_title(&session.title),
            body: match &alert {
                Alert::Done => "已完成".into(),
                Alert::Failed => "出错了，没有做完".into(),
                Alert::NeedsApproval(tool) => format!("等你确认：要使用 {tool}").into(),
                Alert::NeedsAnswer(question) => format!("想问你：{question}").into(),
                Alert::NeedsPlanReview => "方案做好了，等你确认".into(),
            },
            actions: Vec::new(),
        });
        self.unseen.insert(session.id.clone(), alert);
    }

    /// 撤掉这个任务的消息，连同通知中心里的那条。返回侧边栏要不要跟着变。
    ///
    /// 通知中心里的可能是上次打开应用时留下的，这里没有记录，也要撤
    pub fn clear(&mut self, session_id: &SessionId, cx: &App) -> bool {
        cx.dismiss_system_notification(session_id.as_str()).detach();
        self.unseen.remove(session_id).is_some()
    }

    /// 任务的状态变了：已经过时的消息撤掉。返回侧边栏要不要跟着变
    pub fn status_changed(&mut self, session: &Session, cx: &App) -> bool {
        let outdated = match (self.unseen.get(&session.id), session.status) {
            (None, _) => false,
            (Some(Alert::NeedsApproval(_) | Alert::NeedsAnswer(_) | Alert::NeedsPlanReview), status) => {
                status != SessionStatus::WaitingApproval
            }
            (Some(Alert::Done | Alert::Failed), status) => status != SessionStatus::Idle,
        };
        outdated && self.clear(&session.id, cx)
    }
}
