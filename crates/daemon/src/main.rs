mod adapters;
mod bus;
mod db;
mod git;
mod handler;
mod runner;
mod server;
mod user_env;

use std::io::{IsTerminal as _, Write as _};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::bus::EventBus;
use crate::db::Database;
use crate::handler::AppState;

#[tokio::main]
async fn main() -> ExitCode {
    // 由应用拉起时，输出都写进日志文件，不要带颜色。
    // 磁盘满了日志会写不进去，这时默认会改往 stderr 报错，那也是同一个文件，写不进去就崩溃了
    tracing_subscriber::fmt()
        .with_ansi(std::io::stdout().is_terminal())
        .log_internal_errors(false)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // 应用从日志里取这最后一行，告诉用户后台服务为什么没起来
            let _ = writeln!(std::io::stderr(), "Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<()> {
    // 一启动就算：之后磁盘上的文件可能被新版本覆盖，那时再算就成了别人的指纹
    let build = std::env::current_exe()
        .ok()
        .and_then(|exe| agent_protocol::binary_fingerprint(&exe).ok());

    // 可能要好几秒，先问起来，要用的时候多半已经有了
    tokio::spawn(user_env::vars());

    let data_dir = resolve_data_dir()?;
    std::fs::create_dir_all(&data_dir).with_context(|| format!("建不了数据目录 {}", data_dir.display()))?;

    let token_path = data_dir.join("daemon.token");
    let token = load_or_create_token(&token_path).with_context(|| format!("写不了 {}", token_path.display()))?;
    let db_path = data_dir.join("state.db");
    let db = Database::open(&db_path).with_context(|| format!("打不开数据库 {}", db_path.display()))?;
    let bus = EventBus::new(db.clone());
    let runner = crate::runner::TurnRunner::new(db.clone(), bus.clone(), data_dir.clone());
    let state = Arc::new(AppState {
        daemon_id: Uuid::new_v4().to_string(),
        build,
        auth_token: token.clone(),
        data_dir: data_dir.clone(),
        db,
        bus,
        runner,
        closed: Default::default(),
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
    let listener = TcpListener::bind(addr).await.with_context(|| format!("用不了端口 {addr}"))?;
    match state.runner.close_unfinished().await {
        Ok(0) => {}
        Ok(turns) => info!("closed {turns} turns left unfinished by the previous daemon"),
        // 只是旧任务的状态不对，不影响使用
        Err(e) => warn!("could not close turns left unfinished by the previous daemon: {e:#}"),
    }
    tokio::spawn(handler::keep_tidy(state.clone()));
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