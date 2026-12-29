mod adapters;
mod bus;
mod db;
mod git;
mod handler;
mod runner;
mod server;
mod user_env;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::bus::EventBus;
use crate::db::Database;
use crate::handler::AppState;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // 一启动就算：之后磁盘上的文件可能被新版本覆盖，那时再算就成了别人的指纹
    let build = std::env::current_exe()
        .ok()
        .and_then(|exe| agent_protocol::binary_fingerprint(&exe).ok());

    // 可能要好几秒，先问起来，要用的时候多半已经有了
    tokio::spawn(user_env::vars());

    let data_dir = resolve_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;

    let token = load_or_create_token(&data_dir.join("daemon.token"))?;
    let db = Database::open(&data_dir.join("state.db"))?;
    let bus = EventBus::new(db.clone());
    let runner = crate::runner::TurnRunner::new(db.clone(), bus.clone());
    let state = Arc::new(AppState {
        daemon_id: Uuid::new_v4().to_string(),
        build,
        auth_token: token.clone(),
        data_dir: data_dir.clone(),
        db,
        bus,
        runner,
    });

    let port: u16 = std::env::var("AGENT_DAEMON_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(17890);
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse()?;

    info!("data dir: {}", data_dir.display());
    info!("auth token ready at {}/daemon.token", data_dir.display());

    // 先占住端口再收尾：端口被占说明已经有一个 daemon 在跑，它手上的任务不能动。
    // 这期间连上来的客户端会排着，等收完尾再处理
    let listener = TcpListener::bind(addr).await?;
    match state.runner.close_unfinished().await {
        Ok(0) => {}
        Ok(turns) => info!("closed {turns} turns left unfinished by the previous daemon"),
        // 只是旧任务的状态不对，不影响使用
        Err(e) => warn!("could not close turns left unfinished by the previous daemon: {e:#}"),
    }
    server::run(listener, state).await
}

fn resolve_data_dir() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("AGENT_DAEMON_DIR") {
        return Ok(PathBuf::from(custom));
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    Ok(PathBuf::from(home).join(".agent-orch"))
}

fn load_or_create_token(path: &PathBuf) -> Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let trimmed = existing.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let token = Uuid::new_v4().to_string();
    std::fs::write(path, &token)?;
    Ok(token)
}