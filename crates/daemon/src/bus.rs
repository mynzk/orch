use agent_protocol::{EventEnvelope, ServerEvent};
use anyhow::Result;
use tokio::sync::broadcast;

use crate::db::Database;

#[derive(Clone)]
pub struct EventBus {
    db: Database,
    tx: broadcast::Sender<EventEnvelope>,
}

impl EventBus {
    pub fn new(db: Database) -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self { db, tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.tx.subscribe()
    }

    /// 先落盘获取全局单调 seq，再广播给所有活跃订阅者
    pub async fn emit(&self, event: ServerEvent) -> Result<EventEnvelope> {
        let envelope = self.db.append_event(event).await?;
        let _ = self.tx.send(envelope.clone());
        Ok(envelope)
    }
}