mod adapters;
mod bus;
mod db;
mod git;
mod handler;
mod runner;
mod server;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tracing::info;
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

    server::run(addr, state).await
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