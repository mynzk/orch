use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_protocol::{
    ClientMessage, RpcMethod, RpcResponseData, RpcResult, ServerMessage, SessionStatus,
    PROTOCOL_VERSION,
};
use futures_util::{SinkExt, StreamExt};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{ClientConfig, ClientError, ClientNotification, ConnectionState};
use crate::daemon_process;

pub enum ActorCommand {
    Rpc {
        method: RpcMethod,
        resp_tx: oneshot::Sender<Result<RpcResponseData, ClientError>>,
    },
    Shutdown,
}

struct PendingCall {
    resp_tx: oneshot::Sender<Result<RpcResponseData, ClientError>>,
    created_at: Instant,
}

struct ActorRuntime {
    config: ClientConfig,
    cmd_rx: mpsc::Receiver<ActorCommand>,
    state_tx: watch::Sender<ConnectionState>,
    notify_tx: broadcast::Sender<ClientNotification>,
    last_seq_atomic: Arc<AtomicU64>,
    last_seq: Option<u64>,
    last_daemon_id: Option<String>,
    last_spawn_at: Option<Instant>,
    /// 应用自带 daemon 的指纹，第一次握手时算好
    bundled_build: Option<Option<String>>,
    /// 已经处理过一次「后台是旧版 daemon」；每次运行只处理一次，免得替换不成时反复折腾
    outdated_daemon_handled: bool,
}

pub async fn run_actor(
    config: ClientConfig,
    cmd_rx: mpsc::Receiver<ActorCommand>,
    state_tx: watch::Sender<ConnectionState>,
    notify_tx: broadcast::Sender<ClientNotification>,
    last_seq_atomic: Arc<AtomicU64>,
) {
    let initial = config.initial_last_seq;
    if let Some(seq) = initial {
        last_seq_atomic.store(seq, Ordering::Relaxed);
    }

    let mut rt = ActorRuntime {
        config,
        cmd_rx,
        state_tx,
        notify_tx,
        last_seq_atomic,
        last_seq: initial,
        last_daemon_id: None,
        last_spawn_at: None,
        bundled_build: None,
        outdated_daemon_handled: false,
    };

    let mut attempt: u32 = 0;

    loop {
        if attempt == 0 {
            rt.publish_state(ConnectionState::Connecting);
        }

        match rt.connect_and_serve().await {
            Ok(SessionExit::Shutdown) => {
                rt.publish_state(ConnectionState::Disconnected {
                    reason: "client shutdown".into(),
                });
                break;
            }
            Ok(SessionExit::Disconnected(reason)) => {
                attempt = 1;
                if !rt.wait_backoff(attempt, reason).await {
                    break;
                }
            }
            Err(err_msg) => {
                attempt = attempt.saturating_add(1);
                if !rt.wait_backoff(attempt, err_msg).await {
                    break;
                }
            }
        }
    }
}

enum SessionExit {
    Disconnected(String),
    Shutdown,
}

impl ActorRuntime {
    fn publish_state(&self, state: ConnectionState) {
        let _ = self.state_tx.send(state.clone());
        let _ = self
            .notify_tx
            .send(ClientNotification::ConnectionChanged(state));
    }

    fn update_seq(&mut self, seq: u64) {
        self.last_seq = Some(seq);
        self.last_seq_atomic.store(seq, Ordering::Relaxed);
    }

    async fn wait_backoff(&mut self, attempt: u32, reason: String) -> bool {
        let base_ms = 200u64.saturating_mul(1u64 << attempt.min(5));
        let jitter_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64
            % 200;
        let delay_ms = base_ms.min(6000) + jitter_ms;

        self.publish_state(ConnectionState::Reconnecting {
            attempt,
            next_retry_ms: delay_ms,
            reason,
        });

        let sleep = tokio::time::sleep(Duration::from_millis(delay_ms));
        tokio::pin!(sleep);

        loop {
            tokio::select! {
                _ = &mut sleep => return true,
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(ActorCommand::Rpc { resp_tx, .. }) => {
                            // 重连窗口期快速失败，不卡住调用方
                            let _ = resp_tx.send(Err(ClientError::NotConnected));
                        }
                        Some(ActorCommand::Shutdown) | None => {
                            self.publish_state(ConnectionState::Disconnected {
                                reason: "client shutdown".into(),
                            });
                            return false;
                        }
                    }
                }
            }
        }
    }

    async fn connect_and_serve(&mut self) -> Result<SessionExit, String> {
        let ws_stream = match tokio_tungstenite::connect_async(&self.config.ws_url).await {
            Ok((stream, _)) => stream,
            Err(e) => {
                if self.config.auto_spawn_daemon && is_connection_refused(&e) {
                    self.try_spawn_daemon();
                }
                return Err(e.to_string());
            }
        };

        let token = self.load_token().map_err(|e| e.to_string())?;
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // 决定握手发送的游标
        let hello = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token,
            client_name: self.config.client_name.clone(),
            last_seq: self.last_seq,
        };
        send_ws(&mut ws_tx, &hello)
            .await
            .map_err(|e| format!("send hello failed: {e}"))?;

        // 等待 HelloAck（5 秒超时）
        let ack_frame = tokio::time::timeout(Duration::from_secs(5), ws_rx.next())
            .await
            .map_err(|_| "hello ack timeout".to_string())?
            .ok_or_else(|| "connection closed before hello ack".to_string())?
            .map_err(|e| format!("ws error during handshake: {e}"))?;

        let ack_text = match ack_frame {
            Message::Text(t) => t,
            other => return Err(format!("unexpected handshake frame: {other:?}")),
        };

        let (daemon_id, current_seq, build, pid) =
            match serde_json::from_str::<ServerMessage>(ack_text.as_str()) {
                Ok(ServerMessage::HelloAck {
                    protocol_version,
                    daemon_id,
                    current_seq,
                    build,
                    pid,
                }) => {
                    if protocol_version != PROTOCOL_VERSION {
                        return Err(format!("protocol mismatch: {protocol_version}"));
                    }
                    (daemon_id, current_seq, build, pid)
                }
                Ok(ServerMessage::FatalError { message }) => {
                    return Err(format!("daemon rejected hello: {message}"));
                }
                other => return Err(format!("invalid hello ack: {other:?}")),
            };

        // 后台跑的 daemon 不是应用自带的这一版（升级或重新打包之后常见）：换掉它
        let daemon_outdated = self.daemon_is_outdated(build.as_deref()).await;
        if daemon_outdated && !self.outdated_daemon_handled {
            self.outdated_daemon_handled = true;
            let reason = self.replace_outdated_daemon(&mut ws_tx, &mut ws_rx, pid).await;
            // 不管换没换成，这条连接上可能已经略过了一些事件，一律重连
            return Err(reason);
        }

        // 判断是否需要提示上层走全量快照（DB 重建 或 离线跨度过大）
        if let Some(prev_seq) = self.last_seq {
            let db_reset = current_seq < prev_seq;
            let gap_too_large =
                current_seq.saturating_sub(prev_seq) > self.config.snapshot_resync_threshold;
            if db_reset || gap_too_large {
                warn!(
                    "resync required: prev_seq={prev_seq}, current_seq={current_seq}, daemon_id={daemon_id}"
                );
                let _ = self.notify_tx.send(ClientNotification::ResyncRequired {
                    daemon_id: daemon_id.clone(),
                    from_seq: prev_seq,
                    to_seq: current_seq,
                });
                self.update_seq(current_seq);
            }
        } else {
            self.update_seq(current_seq);
        }
        self.last_daemon_id = Some(daemon_id.clone());

        info!(
            "connected to daemon {daemon_id} at {} (current_seq={current_seq})",
            self.config.ws_url
        );
        self.publish_state(ConnectionState::Connected {
            daemon_id,
            current_seq,
            daemon_outdated,
        });

        let mut pending: HashMap<String, PendingCall> = HashMap::new();
        let mut heartbeat = tokio::time::interval(self.config.heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_rx_at = Instant::now();

        let exit = loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(ActorCommand::Rpc { method, resp_tx }) => {
                            let id = Uuid::new_v4().to_string();
                            let msg = ClientMessage::Request { id: id.clone(), method };
                            if let Err(e) = send_ws(&mut ws_tx, &msg).await {
                                let _ = resp_tx.send(Err(ClientError::Disconnected));
                                break SessionExit::Disconnected(format!("write failed: {e}"));
                            }
                            pending.insert(
                                id,
                                PendingCall {
                                    resp_tx,
                                    created_at: Instant::now(),
                                },
                            );
                        }
                        Some(ActorCommand::Shutdown) | None => {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            fail_all_pending(&mut pending, || ClientError::Shutdown);
                            return Ok(SessionExit::Shutdown);
                        }
                    }
                }

                frame = ws_rx.next() => {
                    last_rx_at = Instant::now();
                    match frame {
                        Some(Ok(Message::Text(text))) => {
                            match serde_json::from_str::<ServerMessage>(text.as_str()) {
                                Ok(ServerMessage::Response { id, result }) => {
                                    if let Some(call) = pending.remove(&id) {
                                        let mapped = match result {
                                            RpcResult::Ok { data } => Ok(data),
                                            RpcResult::Err { error } => Err(ClientError::Rpc(error)),
                                        };
                                        let _ = call.resp_tx.send(mapped);
                                    }
                                }
                                Ok(ServerMessage::Event(ev)) => {
                                    let known = self.last_seq.unwrap_or(0);
                                    if ev.seq > known {
                                        self.update_seq(ev.seq);
                                        let _ = self.notify_tx.send(ClientNotification::Event(ev));
                                    }
                                }
                                Ok(ServerMessage::Pong) => {}
                                Ok(ServerMessage::FatalError { message }) => {
                                    break SessionExit::Disconnected(format!("fatal error: {message}"));
                                }
                                Ok(ServerMessage::HelloAck { .. }) => {}
                                Err(e) => {
                                    debug!("failed to parse server frame: {e}");
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if send_raw(&mut ws_tx, Message::Pong(payload)).await.is_err() {
                                break SessionExit::Disconnected("pong send failed".into());
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) => {
                            break SessionExit::Disconnected("server closed socket".into());
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => {
                            break SessionExit::Disconnected(format!("ws read error: {e}"));
                        }
                        None => {
                            break SessionExit::Disconnected("ws stream ended".into());
                        }
                    }
                }

                _ = heartbeat.tick() => {
                    // 清理超时 RPC 请求
                    let timeout = self.config.request_timeout;
                    let expired_ids: Vec<String> = pending
                        .iter()
                        .filter(|(_, call)| call.created_at.elapsed() > timeout)
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in expired_ids {
                        if let Some(call) = pending.remove(&id) {
                            let _ = call.resp_tx.send(Err(ClientError::Timeout));
                        }
                    }

                    // 检测半开假死连接
                    if last_rx_at.elapsed() > self.config.heartbeat_timeout {
                        break SessionExit::Disconnected("heartbeat timeout".into());
                    }

                    if send_ws(&mut ws_tx, &ClientMessage::Ping).await.is_err() {
                        break SessionExit::Disconnected("ping failed".into());
                    }
                }
            }
        };

        fail_all_pending(&mut pending, || ClientError::Disconnected);
        Ok(exit)
    }

    fn load_token(&self) -> anyhow_or_io_result::Result<String> {
        if let Some(ref token) = self.config.token_override {
            return Ok(token.clone());
        }
        let path = self.config.data_dir.join("daemon.token");
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "failed to read daemon token at {}: {e}",
                path.display()
            )
        })?;
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return Err("daemon token file is empty".into());
        }
        Ok(trimmed)
    }

    async fn daemon_is_outdated(&mut self, running_build: Option<&str>) -> bool {
        if !self.config.auto_spawn_daemon {
            return false;
        }
        if self.bundled_build.is_none() {
            let build = match self.resolve_daemon_bin() {
                Some(bin) => daemon_process::fingerprint(&bin).await,
                None => None,
            };
            self.bundled_build = Some(build);
        }
        let bundled = self.bundled_build.as_ref().and_then(|b| b.as_deref());
        daemon_process::daemon_is_outdated(bundled, running_build)
    }

    /// 停掉旧版 daemon，让随后的重连把应用自带的那个拉起来。
    /// 它手上还有任务在跑时不动它（结束进程会把任务一起打断），留到下次启动再换。
    /// 返回值是给界面看的重连原因。
    async fn replace_outdated_daemon<Tx, Rx>(
        &mut self,
        ws_tx: &mut Tx,
        ws_rx: &mut Rx,
        reported_pid: Option<u32>,
    ) -> String
    where
        Tx: SinkExt<Message> + Unpin,
        Tx::Error: std::fmt::Display,
        Rx: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        match daemon_has_running_tasks(ws_tx, ws_rx).await {
            Ok(false) => {}
            Ok(true) => {
                warn!("an outdated daemon is running, but it has active tasks; keeping it for now");
                return "后台服务是旧版本，等任务和它们留在后台的命令都结束后，重新打开应用即可更新".into();
            }
            Err(e) => {
                warn!("could not tell whether the outdated daemon is busy ({e}); keeping it");
                return "后台服务是旧版本，暂时无法更新".into();
            }
        }

        let Some(addr) = daemon_process::socket_addr(&self.config.ws_url).map(str::to_string) else {
            return "后台服务是旧版本，暂时无法更新".into();
        };
        let pid = match reported_pid {
            Some(pid) => Some(pid),
            None => match addr.rsplit(':').next().and_then(|p| p.parse().ok()) {
                Some(port) => daemon_process::find_daemon_by_port(port).await,
                None => None,
            },
        };
        let Some(pid) = pid else {
            warn!("an outdated daemon is running, but its process could not be found");
            return "后台服务是旧版本，暂时无法更新".into();
        };

        info!("replacing outdated daemon (pid {pid}) with the bundled one");
        let _ = ws_tx.send(Message::Close(None)).await;
        if daemon_process::terminate(pid).await
            && daemon_process::wait_until_closed(&addr, Duration::from_secs(5)).await
        {
            // 刚拉起过 daemon 的话也不必等冷却，旧的已经退出了
            self.last_spawn_at = None;
            "正在更新后台服务".into()
        } else {
            warn!("failed to stop outdated daemon (pid {pid})");
            "后台服务是旧版本，暂时无法更新".into()
        }
    }

    fn try_spawn_daemon(&mut self) {
        if let Some(last) = self.last_spawn_at {
            if last.elapsed() < Duration::from_secs(3) {
                return;
            }
        }
        self.last_spawn_at = Some(Instant::now());

        let Some(bin) = self.resolve_daemon_bin() else {
            debug!("auto_spawn enabled but agent-daemon binary not found");
            return;
        };

        info!("spawning daemon process from {}", bin.display());
        let mut cmd = Command::new(bin);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // 故意不设置 kill_on_drop：Daemon 必须独立于客户端生命周期常驻
        if let Err(e) = cmd.spawn() {
            warn!("failed to auto-spawn agent-daemon: {e}");
        }
    }

    fn resolve_daemon_bin(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.config.daemon_bin {
            if p.is_file() {
                return Some(p.clone());
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let candidate = dir.join(if cfg!(windows) {
                    "agent-daemon.exe"
                } else {
                    "agent-daemon"
                });
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

mod anyhow_or_io_result {
    pub type Result<T> = std::result::Result<T, String>;
}

/// 问 daemon 有没有正在执行或等待审批的任务。握手之后、正式收发之前调用。
async fn daemon_has_running_tasks<Tx, Rx>(ws_tx: &mut Tx, ws_rx: &mut Rx) -> Result<bool, String>
where
    Tx: SinkExt<Message> + Unpin,
    Tx::Error: std::fmt::Display,
    Rx: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let id = Uuid::new_v4().to_string();
    let request = ClientMessage::Request {
        id: id.clone(),
        method: RpcMethod::ListSessions { project_id: None },
    };
    send_ws(ws_tx, &request).await?;

    let wait = async {
        // 期间可能夹着事件帧，跳过即可：调用方随后会重连并从原游标重放
        while let Some(frame) = ws_rx.next().await {
            let Message::Text(text) = frame.map_err(|e| e.to_string())? else {
                continue;
            };
            match serde_json::from_str::<ServerMessage>(text.as_str()) {
                Ok(ServerMessage::Response { id: got, result }) if got == id => {
                    return match result {
                        RpcResult::Ok {
                            data: RpcResponseData::Sessions { sessions },
                        } => Ok(sessions.iter().any(|s| {
                            matches!(
                                s.status,
                                SessionStatus::Running | SessionStatus::WaitingApproval
                            )
                            // 开发服务器这类留在后台的命令也归它管，换掉它会一起断掉
                            || !s.background.is_empty()
                        })),
                        RpcResult::Ok { .. } => Err("unexpected response".to_string()),
                        RpcResult::Err { error } => Err(error.message),
                    };
                }
                _ => {}
            }
        }
        Err("connection closed".to_string())
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .map_err(|_| "timed out".to_string())?
}

fn is_connection_refused(err: &tokio_tungstenite::tungstenite::Error) -> bool {
    match err {
        tokio_tungstenite::tungstenite::Error::Io(io_err) => {
            io_err.kind() == std::io::ErrorKind::ConnectionRefused
        }
        _ => false,
    }
}

fn fail_all_pending<F>(pending: &mut HashMap<String, PendingCall>, make_err: F)
where
    F: Fn() -> ClientError,
{
    for (_, call) in pending.drain() {
        let _ = call.resp_tx.send(Err(make_err()));
    }
}

async fn send_ws<S>(ws_tx: &mut S, msg: &ClientMessage) -> Result<(), String>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let json = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    ws_tx
        .send(Message::Text(json.into()))
        .await
        .map_err(|e| e.to_string())
}

async fn send_raw<S>(ws_tx: &mut S, msg: Message) -> Result<(), String>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    ws_tx.send(msg).await.map_err(|e| e.to_string())
}