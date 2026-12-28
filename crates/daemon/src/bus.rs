use std::sync::Arc;

use agent_protocol::{EventEnvelope, ServerEvent};
use anyhow::Result;
use tokio::sync::{broadcast, Mutex};

use crate::db::Database;

#[derive(Clone)]
pub struct EventBus {
    db: Database,
    tx: broadcast::Sender<EventEnvelope>,
    /// 广播要按 seq 的先后：收的人只认比上一条更大的，后到的小号会被当成重复的丢掉
    order: Arc<Mutex<()>>,
}

impl EventBus {
    pub fn new(db: Database) -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self { db, tx, order: Arc::default() }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.tx.subscribe()
    }

    /// 先落盘获取全局单调 seq，再广播给所有活跃订阅者
    pub async fn emit(&self, event: ServerEvent) -> Result<EventEnvelope> {
        let _order = self.order.lock().await;
        let envelope = self.db.append_event(event).await?;
        let _ = self.tx.send(envelope.clone());
        Ok(envelope)
    }
}

#[cfg(test)]
mod tests {
    use agent_protocol::{ApprovalId, SessionId, TurnId};

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn events_of_several_tasks_arrive_in_order() {
        let path = std::env::temp_dir().join(format!("orch-bus-{}.db", TurnId::new().as_str()));
        let bus = EventBus::new(Database::open(&path).unwrap());
        let mut events = bus.subscribe();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let bus = bus.clone();
                tokio::spawn(async move {
                    for _ in 0..40 {
                        let event = ServerEvent::ApprovalRequested {
                            session_id: SessionId::new(),
                            turn_id: TurnId::new(),
                            approval_id: ApprovalId::new(),
                            tool_name: String::new(),
                            description: String::new(),
                        };
                        bus.emit(event).await.unwrap();
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        let mut seqs = Vec::new();
        while let Ok(event) = events.try_recv() {
            seqs.push(event.seq);
        }
        assert_eq!(seqs.len(), 320);
        assert!(seqs.is_sorted(), "{seqs:?}");
        drop(bus);
        let _ = std::fs::remove_file(path);
    }
}
