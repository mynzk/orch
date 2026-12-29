use std::path::PathBuf;
use std::time::Duration;

use agent_protocol::{EventEnvelope, RpcError};
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub ws_url: String,
    pub data_dir: PathBuf,
    pub client_name: String,
    /// 可选固定 Token；为 None 时每次建连/重连自动读取 data_dir/daemon.token
    pub token_override: Option<String>,
    /// 当本地端口连接被拒时，是否尝试自动拉起 agent-daemon
    pub auto_spawn_daemon: bool,
    pub daemon_bin: Option<PathBuf>,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub request_timeout: Duration,
    /// 断线期间遗漏事件超过该阈值时，通知 UI 直接拉全量快照而非逐条重放
    pub snapshot_resync_threshold: u64,
    /// 供持久化恢复：上次关闭客户端时记录的 seq
    pub initial_last_seq: Option<u64>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        // 和 daemon 一样，写错了就用默认的，免得两边各用各的端口
        let port: u16 = std::env::var("AGENT_DAEMON_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(17890);
        let data_dir = resolve_default_data_dir();
        Self {
            ws_url: format!("ws://127.0.0.1:{port}"),
            data_dir,
            client_name: "agent-client".into(),
            token_override: None,
            auto_spawn_daemon: true,
            daemon_bin: None,
            heartbeat_interval: Duration::from_secs(5),
            heartbeat_timeout: Duration::from_secs(12),
            request_timeout: Duration::from_secs(30),
            snapshot_resync_threshold: 1000,
            initial_last_seq: None,
        }
    }
}

fn resolve_default_data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("AGENT_DAEMON_DIR") {
        return PathBuf::from(custom);
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".agent-orch")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected {
        daemon_id: String,
        current_seq: u64,
        /// 连上的 daemon 不是应用自带的这一版，而且这次没能换掉（通常是它还有任务在跑）
        daemon_outdated: bool,
    },
    Reconnecting {
        attempt: u32,
        next_retry_ms: u64,
        reason: String,
    },
    Disconnected {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum ClientNotification {
    ConnectionChanged(ConnectionState),
    Event(EventEnvelope),
    /// 离线期间变更跨度过大或 Daemon 数据库重建，建议前端拉一次快照覆盖
    ResyncRequired {
        daemon_id: String,
        from_seq: u64,
        to_seq: u64,
    },
}

#[derive(Debug, Error)]
pub enum ClientError {
    /// 当时没有连着，请求没有发出去
    #[error("not connected to the daemon")]
    NotConnected,
    /// 发出之后、收到应答之前断开了，daemon 可能已经处理了这个请求
    #[error("daemon disconnected")]
    Disconnected,
    #[error("client shutdown")]
    Shutdown,
    #[error("request timed out")]
    Timeout,
    #[error("unexpected response payload")]
    UnexpectedResponse,
    #[error("rpc error: {0}")]
    Rpc(#[from] RpcError),
    #[error("connection failed: {0}")]
    Transport(String),
}