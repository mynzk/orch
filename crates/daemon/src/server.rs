use std::net::SocketAddr;
use std::sync::Arc;

use agent_protocol::{ClientMessage, RpcError, RpcResult, ServerMessage, PROTOCOL_VERSION};
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};

use crate::db::Database;
use crate::handler::{dispatch, AppState};

pub async fn run(listener: TcpListener, state: Arc<AppState>) -> Result<()> {
    info!("agent-daemon listening on ws://{}", listener.local_addr()?);

    loop {
        let (stream, peer) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, peer, state).await {
                warn!("connection {peer} closed with error: {e}");
            }
        });
    }
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    state: Arc<AppState>,
) -> Result<()> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let Some(first_msg) = ws_rx.next().await else {
        return Ok(());
    };
    let first_text = match first_msg? {
        Message::Text(t) => t,
        _ => {
            let _ = send_direct(
                &mut ws_tx,
                &ServerMessage::FatalError {
                    message: "expected text Hello frame".into(),
                },
            )
            .await;
            return Ok(());
        }
    };

    let (last_seq, client_name) = match serde_json::from_str::<ClientMessage>(first_text.as_str()) {
        Ok(ClientMessage::Hello {
            protocol_version,
            token,
            client_name,
            last_seq,
        }) => {
            if protocol_version != PROTOCOL_VERSION {
                let _ = send_direct(
                    &mut ws_tx,
                    &ServerMessage::FatalError {
                        message: format!(
                            "protocol version mismatch: client={protocol_version}, server={PROTOCOL_VERSION}"
                        ),
                    },
                )
                .await;
                return Ok(());
            }
            if token != state.auth_token {
                let _ = send_direct(
                    &mut ws_tx,
                    &ServerMessage::FatalError {
                        message: "unauthorized token".into(),
                    },
                )
                .await;
                return Ok(());
            }
            (last_seq, client_name)
        }
        _ => {
            let _ = send_direct(
                &mut ws_tx,
                &ServerMessage::FatalError {
                    message: "first frame must be Hello".into(),
                },
            )
            .await;
            return Ok(());
        }
    };

    let mut bus_rx = state.bus.subscribe();
    let current_seq = state.db.current_seq().await?;

    send_direct(
        &mut ws_tx,
        &ServerMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            daemon_id: state.daemon_id.clone(),
            current_seq,
            build: state.build.clone(),
            pid: Some(std::process::id()),
        },
    )
    .await?;

    let mut last_sent_seq = last_seq.unwrap_or(current_seq);
    if last_seq.is_some() {
        replay_until_caught_up(&mut ws_tx, &state.db, &mut last_sent_seq).await?;
    }

    info!("client '{client_name}' connected from {peer} (cursor={last_sent_seq})");

    let (out_tx, mut out_rx) = mpsc::channel::<ServerMessage>(256);
    let writer_handle = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if send_direct(&mut ws_tx, &msg).await.is_err() {
                break;
            }
        }
    });

    loop {
        tokio::select! {
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientMessage>(text.as_str()) {
                            Ok(ClientMessage::Request { id, method }) => {
                                let state_c = state.clone();
                                let tx_c = out_tx.clone();
                                tokio::spawn(async move {
                                    let result = dispatch(state_c, method).await;
                                    let _ = tx_c.send(ServerMessage::Response { id, result }).await;
                                });
                            }
                            Ok(ClientMessage::Ping) => {
                                let _ = out_tx.send(ServerMessage::Pong).await;
                            }
                            Ok(ClientMessage::Hello { .. }) => {}
                            Err(e) => {
                                warn!("invalid client message from {peer}: {e}");
                                // 应用比这个 daemon 新，用了它还不认识的功能。要答复，不然应用会一直等到超时
                                if let Some(id) = request_id(text.as_str()) {
                                    let error = RpcError::invalid_params(NOT_UNDERSTOOD);
                                    let result = RpcResult::Err { error };
                                    let _ = out_tx.send(ServerMessage::Response { id, result }).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        error!("ws read error from {peer}: {e}");
                        break;
                    }
                }
            }
            ev_res = bus_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        if ev.seq > last_sent_seq {
                            last_sent_seq = ev.seq;
                            if out_tx.send(ServerMessage::Event(ev)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("client {peer} lagged by {skipped} events, replaying from sqlite");
                        if replay_to_channel(&out_tx, &state.db, &mut last_sent_seq).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }

    drop(out_tx);
    let _ = writer_handle.await;
    info!("client '{client_name}' ({peer}) disconnected");
    Ok(())
}

const NOT_UNDERSTOOD: &str = "后台服务和应用的版本不一样，看不懂这个请求";

/// 看不懂的消息要是一个请求，它的 id
fn request_id(text: &str) -> Option<String> {
    let message: serde_json::Value = serde_json::from_str(text).ok()?;
    let id = message.get("id")?.as_str()?;
    (message.get("type")? == "request").then(|| id.to_string())
}

async fn replay_until_caught_up<S>(
    ws_tx: &mut S,
    db: &Database,
    last_sent_seq: &mut u64,
) -> Result<()>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        let batch = db.replay_events_since(*last_sent_seq, 500).await?;
        let len = batch.len();
        if len == 0 {
            break;
        }
        for ev in batch {
            if ev.seq > *last_sent_seq {
                *last_sent_seq = ev.seq;
                send_direct(ws_tx, &ServerMessage::Event(ev)).await?;
            }
        }
        if len < 500 {
            break;
        }
    }
    Ok(())
}

async fn replay_to_channel(
    out_tx: &mpsc::Sender<ServerMessage>,
    db: &Database,
    last_sent_seq: &mut u64,
) -> Result<()> {
    loop {
        let batch = db.replay_events_since(*last_sent_seq, 500).await?;
        let len = batch.len();
        if len == 0 {
            break;
        }
        for ev in batch {
            if ev.seq > *last_sent_seq {
                *last_sent_seq = ev.seq;
                out_tx.send(ServerMessage::Event(ev)).await?;
            }
        }
        if len < 500 {
            break;
        }
    }
    Ok(())
}

async fn send_direct<S>(ws_tx: &mut S, msg: &ServerMessage) -> Result<()>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let json = serde_json::to_string(msg)?;
    ws_tx.send(Message::Text(json.into())).await?;
    Ok(())
}