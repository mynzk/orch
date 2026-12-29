use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_protocol::{
    ClientMessage, RpcMethod, RpcResponseData, RpcResult, ServerMessage, SessionStatus,
    PROTOCOL_VERSION,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{ClientConfig, ClientError, ClientNotification, ConnectionState};
use crate::daemon_process::{self, SpawnedDaemon};

/// 建立连接、等对方应答各等这么久
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub enum ActorCommand {
    Rpc {
        method: RpcMethod,
        resp_tx: oneshot::Sender<Result<RpcResponseData, ClientError>>,
    },
    Shutdown,
}

struct PendingCall {
    resp_tx: oneshot::Sender<Result<RpcResponseData, ClientError>>,
    /// 到这时还没有答复，就算没有回应
    give_up_at: Instant,
}

/// 要备份、签出或删掉很多文件的请求，大的仓库里可能要好几分钟。不等的话会说成失败，其实那边还在做。
/// 后台服务要是真的没了，靠心跳就能发现
const SLOW_REQUEST: Duration = Duration::from_secs(15 * 60);

fn may_be_slow(method: &RpcMethod) -> bool {
    matches!(
        method,
        RpcMethod::DeleteProject { .. }
            | RpcMethod::DeleteSession { .. }
            | RpcMethod::RewindToTurn { .. }
            | RpcMethod::CreateSession { use_worktree: true, .. }
    )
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
    /// 由我们拉起来、还没发现它退出的 daemon
    daemon: Option<SpawnedDaemon>,
    /// 最近一次没能把 daemon 拉起来的原因。连上之后就过去了
    spawn_failure: Option<String>,
    /// 日志里最后写的那个连不上的原因。一直重试时不用每次都写
    logged_reason: Option<String>,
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
        daemon: None,
        spawn_failure: None,
        logged_reason: None,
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
        // 刚把 daemon 拉起来，多半马上就能连上，不用接着之前的次数越等越久
        let just_spawned = self.last_spawn_at.is_some_and(|at| at.elapsed() < Duration::from_millis(500));
        let base_ms = 200u64.saturating_mul(1u64 << if just_spawned { 1 } else { attempt.min(5) });
        let jitter_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64
            % 200;
        let delay_ms = base_ms.min(6000) + jitter_ms;

        if self.logged_reason.as_ref() != Some(&reason) {
            warn!("not connected to the daemon (attempt {attempt}): {reason}");
            self.logged_reason = Some(reason.clone());
        }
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

    /// 连上 daemon 并一直收发，直到断开。返回的错误是没连上的原因，会显示在界面上
    async fn connect_and_serve(&mut self) -> Result<SessionExit, String> {
        let url = self.config.ws_url.clone();
        let addr = daemon_process::socket_addr(&url).unwrap_or(&url);
        // 一个长任务的全部对话是一条消息，可能有几十 MB。默认超过 16 MB 就会断开，那样的任务再也打不开。
        // 对面是本机的后台服务，不用防着它
        let limits = WebSocketConfig::default().max_message_size(None).max_frame_size(None);
        let connecting = tokio_tungstenite::connect_async_with_config(&url, Some(limits), false);
        let ws_stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting).await {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(e)) if is_connection_refused(&e) => return Err(self.revive_daemon(addr)),
            Ok(Err(WsError::Io(e))) => return Err(format!("连不上后台服务（{addr}）：{e}")),
            Ok(Err(e)) => {
                return Err(format!("{addr} 上运行的不是后台服务，这个端口可能被别的程序占用了：{e}"));
            }
            Err(_) => return Err(format!("{addr} 一直没有回应，后台服务可能卡住了，或者端口被别的程序占用了")),
        };

        let token = self.load_token()?;
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // 决定握手发送的游标
        let hello = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token,
            client_name: self.config.client_name.clone(),
            last_seq: self.last_seq,
        };
        let dropped = |e: String| format!("后台服务（{addr}）没有接受连接就断开了：{e}");
        send_ws(&mut ws_tx, &hello).await.map_err(dropped)?;

        let ack_frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws_rx.next())
            .await
            .map_err(|_| format!("后台服务（{addr}）一直没有回应"))?
            .ok_or_else(|| dropped("connection closed".into()))?
            .map_err(|e| dropped(e.to_string()))?;

        let ack_text = match ack_frame {
            Message::Text(t) => t,
            other => return Err(dropped(format!("{other:?}"))),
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
                        return Err(format!(
                            "后台服务和应用的版本对不上（{protocol_version} 和 {PROTOCOL_VERSION}）"
                        ));
                    }
                    (daemon_id, current_seq, build, pid)
                }
                Ok(ServerMessage::FatalError { message }) => {
                    return Err(self.explain_rejection(addr, &message));
                }
                other => return Err(format!("看不懂后台服务（{addr}）的应答：{other:?}")),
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
        self.spawn_failure = None;
        self.logged_reason = None;
        // 连上的不是我们拉起来的那个（几个应用同时启动时会这样）：以后断开也和它无关
        self.daemon.take_if(|daemon| daemon.pid() != pid);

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
        let lost = |e: &str| format!("和后台服务的连接断开了：{e}");

        let exit = loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(ActorCommand::Rpc { method, resp_tx }) => {
                            let id = Uuid::new_v4().to_string();
                            let patience = if may_be_slow(&method) { SLOW_REQUEST } else { self.config.request_timeout };
                            let msg = ClientMessage::Request { id: id.clone(), method };
                            if let Err(e) = send_ws(&mut ws_tx, &msg).await {
                                let _ = resp_tx.send(Err(ClientError::Disconnected));
                                break SessionExit::Disconnected(lost(&e));
                            }
                            pending.insert(
                                id,
                                PendingCall {
                                    resp_tx,
                                    give_up_at: Instant::now() + patience,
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
                                    break SessionExit::Disconnected(lost(&message));
                                }
                                Ok(ServerMessage::HelloAck { .. }) => {}
                                Err(e) => {
                                    debug!("failed to parse server frame: {e}");
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if send_raw(&mut ws_tx, Message::Pong(payload)).await.is_err() {
                                break SessionExit::Disconnected(lost("pong failed"));
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) => {
                            break SessionExit::Disconnected(lost("closed by the daemon"));
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => {
                            break SessionExit::Disconnected(lost(&e.to_string()));
                        }
                        None => {
                            break SessionExit::Disconnected(lost("stream ended"));
                        }
                    }
                }

                _ = heartbeat.tick() => {
                    // 清理超时 RPC 请求
                    let expired_ids: Vec<String> = pending
                        .iter()
                        .filter(|(_, call)| call.give_up_at <= Instant::now())
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in expired_ids {
                        if let Some(call) = pending.remove(&id) {
                            let _ = call.resp_tx.send(Err(ClientError::Timeout));
                        }
                    }

                    // 检测半开假死连接
                    if last_rx_at.elapsed() > self.config.heartbeat_timeout {
                        break SessionExit::Disconnected("后台服务一直没有回应".into());
                    }

                    if send_ws(&mut ws_tx, &ClientMessage::Ping).await.is_err() {
                        break SessionExit::Disconnected(lost("ping failed"));
                    }
                }
            }
        };

        fail_all_pending(&mut pending, || ClientError::Disconnected);
        Ok(exit)
    }

    fn load_token(&self) -> Result<String, String> {
        if let Some(ref token) = self.config.token_override {
            return Ok(token.clone());
        }
        let path = self.config.data_dir.join("daemon.token");
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("读不到连接后台服务用的 Token {}：{e}", path.display()))?;
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return Err(format!("连接后台服务用的 Token {} 是空的", path.display()));
        }
        Ok(trimmed)
    }

    /// daemon 不让连的原因，它自己是用英文说的
    fn explain_rejection(&self, addr: &str, message: &str) -> String {
        if message.contains("unauthorized") {
            return format!(
                "后台服务（{addr}）不认 {} 里的 Token，它用的可能是另一个数据目录",
                self.config.data_dir.display()
            );
        }
        format!("后台服务（{addr}）拒绝了连接：{message}")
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
        Rx: StreamExt<Item = Result<Message, WsError>> + Unpin,
    {
        match daemon_has_running_tasks(ws_tx, ws_rx).await {
            Ok(false) => {}
            Ok(true) => {
                warn!("an outdated daemon is running, but it has active tasks; keeping it for now");
                return "后台服务是旧版本，等任务、暂停的消息和留在后台的命令都结束后，重新打开应用即可更新".into();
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
            // 是我们让它退出的，不算出错
            self.daemon = None;
            "正在更新后台服务".into()
        } else {
            warn!("failed to stop outdated daemon (pid {pid})");
            "后台服务是旧版本，暂时无法更新".into()
        }
    }

    /// 没有 daemon 在监听：把它拉起来。返回现在连不上的原因
    fn revive_daemon(&mut self, addr: &str) -> String {
        if !self.config.auto_spawn_daemon {
            return format!("后台服务没有在运行（{addr}）");
        }
        if let Some(daemon) = &mut self.daemon {
            match daemon.exit_reason() {
                Some(reason) => {
                    self.spawn_failure = Some(reason);
                    self.daemon = None;
                }
                // 还在启动，再拉一个只会和它抢端口
                None if daemon.is_slow() => {
                    return format!("后台服务已经启动，但一直连不上（{addr}）");
                }
                None => {}
            }
        }
        let cooled_down = self.last_spawn_at.is_none_or(|last| last.elapsed() >= Duration::from_secs(3));
        if self.daemon.is_none() && cooled_down {
            self.last_spawn_at = Some(Instant::now());
            match self.spawn_daemon() {
                Ok(daemon) => self.daemon = Some(daemon),
                Err(reason) => self.spawn_failure = Some(reason),
            }
        }
        // 上一次没起来的话，这一次多半也一样，先说上一次的
        self.spawn_failure.clone().unwrap_or_else(|| "正在启动后台服务".into())
    }

    fn spawn_daemon(&self) -> Result<SpawnedDaemon, String> {
        let Some(bin) = self.resolve_daemon_bin() else {
            let dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(PathBuf::from));
            return Err(format!(
                "找不到后台服务程序 agent-daemon，它应该在 {}。请重新构建或重新安装应用",
                dir.unwrap_or_default().display()
            ));
        };
        info!("spawning daemon process from {}", bin.display());
        SpawnedDaemon::spawn(&bin, &self.config.data_dir)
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

/// 问 daemon 手上有没有不能打断的任务。握手之后、正式收发之前调用。
async fn daemon_has_running_tasks<Tx, Rx>(ws_tx: &mut Tx, ws_rx: &mut Rx) -> Result<bool, String>
where
    Tx: SinkExt<Message> + Unpin,
    Tx::Error: std::fmt::Display,
    Rx: StreamExt<Item = Result<Message, WsError>> + Unpin,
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
                            // 开发服务器这类留在后台的命令也归它管，换掉它会一起断掉；
                            // 停住的消息还等着用户继续，换掉它就取消了
                            || !s.background.is_empty()
                            || s.queue_held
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

fn is_connection_refused(err: &WsError) -> bool {
    matches!(err, WsError::Io(e) if e.kind() == std::io::ErrorKind::ConnectionRefused)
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

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;
    use crate::DaemonClient;

    /// 连不上时界面依次看到的原因，直到不再是「正在启动」。机器很忙时，假的 daemon 也可能启动得很慢
    async fn reasons(config: ClientConfig) -> Vec<String> {
        let client = DaemonClient::start(config);
        let mut states = client.connection_state();
        let mut seen: Vec<String> = Vec::new();
        let starting = |reason: &String| reason == "正在启动后台服务" || reason.starts_with("后台服务已经启动");
        while seen.last().is_none_or(starting) {
            tokio::time::timeout(Duration::from_secs(20), states.changed()).await.unwrap().unwrap();
            if let ConnectionState::Reconnecting { reason, .. } = &*states.borrow_and_update() {
                seen.push(reason.clone());
            }
        }
        client.shutdown().await;
        seen.dedup();
        seen
    }

    async fn reason(config: ClientConfig) -> String {
        reasons(config).await.pop().unwrap()
    }

    fn config(port: u16) -> ClientConfig {
        ClientConfig {
            ws_url: format!("ws://127.0.0.1:{port}"),
            data_dir: std::env::temp_dir().join(format!("orch-actor-{}", Uuid::new_v4())),
            token_override: Some("t".into()),
            auto_spawn_daemon: false,
            ..Default::default()
        }
    }

    /// 占一个端口再放掉：没有谁在那里。
    /// 别的测试这时拉起的子进程可能短暂地带着它，等到真的连不上为止
    fn free_port() -> u16 {
        let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        while !std::net::TcpStream::connect(addr).is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused) {
            std::thread::sleep(Duration::from_millis(5));
        }
        addr.port()
    }

    #[tokio::test]
    async fn nothing_listening_is_told_apart_from_the_wrong_program() {
        let port = free_port();
        assert_eq!(reason(config(port)).await, format!("后台服务没有在运行（127.0.0.1:{port}）"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n").await;
            }
        });
        let reason = reason(config(port)).await;
        assert!(reason.starts_with(&format!("127.0.0.1:{port} 上运行的不是后台服务")), "{reason}");
    }

    #[tokio::test]
    async fn a_conversation_of_any_size_can_be_opened() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _hello = ws.next().await;
            let ack = ServerMessage::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                daemon_id: "d".into(),
                current_seq: 0,
                build: None,
                pid: None,
            };
            ws.send(Message::Text(serde_json::to_string(&ack).unwrap().into())).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let Message::Text(text) = message else { continue };
                let Ok(ClientMessage::Request { id, .. }) = serde_json::from_str(&text) else { continue };
                let project = agent_protocol::Project {
                    id: agent_protocol::ProjectId::new(),
                    name: "x".repeat(20 << 20),
                    root_path: "/".into(),
                    created_at_ms: 0,
                };
                let data = agent_protocol::RpcResponseData::Projects { projects: vec![project] };
                let response = ServerMessage::Response { id, result: RpcResult::Ok { data } };
                ws.send(Message::Text(serde_json::to_string(&response).unwrap().into())).await.unwrap();
            }
        });
        let client = DaemonClient::start(config(port));
        let connected = |state: &ConnectionState| matches!(state, ConnectionState::Connected { .. });
        tokio::time::timeout(Duration::from_secs(20), client.connection_state().wait_for(connected)).await.unwrap().unwrap();
        assert_eq!(client.list_projects().await.unwrap()[0].name.len(), 20 << 20);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn removing_a_lot_is_not_reported_as_a_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _hello = ws.next().await;
            let ack = ServerMessage::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                daemon_id: "d".into(),
                current_seq: 0,
                build: None,
                pid: None,
            };
            ws.send(Message::Text(serde_json::to_string(&ack).unwrap().into())).await.unwrap();
            // 只答复移除，而且很慢
            while let Some(Ok(message)) = ws.next().await {
                let Message::Text(text) = message else { continue };
                if let Ok(ClientMessage::Request { id, method: RpcMethod::DeleteProject { .. } }) = serde_json::from_str(&text) {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    let data = RpcResponseData::Removed { backup_refs: vec!["refs/x".into()] };
                    let response = ServerMessage::Response { id, result: RpcResult::Ok { data } };
                    ws.send(Message::Text(serde_json::to_string(&response).unwrap().into())).await.unwrap();
                }
            }
        });
        let client = DaemonClient::start(ClientConfig {
            request_timeout: Duration::from_millis(300),
            heartbeat_interval: Duration::from_millis(50),
            ..config(port)
        });
        let connected = |state: &ConnectionState| matches!(state, ConnectionState::Connected { .. });
        tokio::time::timeout(Duration::from_secs(20), client.connection_state().wait_for(connected)).await.unwrap().unwrap();
        let (removed, listed) = tokio::join!(client.delete_project(agent_protocol::ProjectId::new()), client.list_projects());
        assert_eq!(removed.unwrap(), ["refs/x"]);
        assert!(matches!(listed, Err(ClientError::Timeout)));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn a_daemon_that_will_not_let_us_in_says_why() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _hello = ws.next().await;
                let refused = ServerMessage::FatalError { message: "unauthorized token".into() };
                ws.send(Message::Text(serde_json::to_string(&refused).unwrap().into())).await.unwrap();
            }
        });
        let refused = reason(config(port)).await;
        assert!(refused.contains("的 Token，它用的可能是另一个数据目录"), "{refused}");

        let config = ClientConfig { token_override: None, ..config(port) };
        let token = config.data_dir.join("daemon.token");
        let unread = reason(config).await;
        assert!(unread.starts_with(&format!("读不到连接后台服务用的 Token {}", token.display())), "{unread}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_that_does_not_come_up_says_why() {
        use std::os::unix::fs::PermissionsExt as _;

        let broken = ClientConfig { auto_spawn_daemon: true, ..config(free_port()) };
        // 应用旁边没有 daemon
        let missing = reason(broken.clone()).await;
        assert!(missing.starts_with("找不到后台服务程序 agent-daemon"), "{missing}");

        // 一启动就退出
        std::fs::create_dir_all(&broken.data_dir).unwrap();
        let bin = broken.data_dir.join("fake-daemon");
        std::fs::write(&bin, "#!/bin/sh\necho 'Error: 打不开数据库' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = ClientConfig { daemon_bin: Some(bin), ..broken.clone() };
        let seen = reasons(config).await;
        assert_eq!(seen[0], "正在启动后台服务");
        assert_eq!(seen.last().unwrap(), "后台服务退出了（退出码 1）：打不开数据库");
        std::fs::remove_dir_all(&broken.data_dir).unwrap();
    }
}
