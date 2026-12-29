//! 连上本机 daemon，用第一个可用的 Agent 跑一轮简单对话。会真的调用一次模型。
use std::time::Duration;

use agent_client::{ClientConfig, ClientNotification, DaemonClient};
use agent_protocol::{ServerEvent, SubmitMode, TurnStatus};
use anyhow::Context as _;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = DaemonClient::connect_ready(ClientConfig::default(), Duration::from_secs(5)).await?;
    let mut events = client.subscribe();

    let providers = client.discover_providers().await?;
    println!("可用 Providers:");
    for p in &providers {
        println!("  - {:?}: available={} ({:?})", p.id, p.available, p.binary_path);
    }

    let provider = providers
        .iter()
        .find(|p| p.available)
        .context("没有检测到可用的 Agent，请先安装并登录 Claude Code 或 Codex")?;
    let model = provider
        .models
        .iter()
        .find(|m| m.is_default)
        .or(provider.models.first())
        .context("这个 Agent 没有报告任何模型")?;

    let project = client
        .create_project("client-smoke", "/tmp/agent-demo")
        .await?;
    let session = client
        .create_session(
            Some(project.id.clone()),
            Some("Client 冒烟测试".into()),
            provider.id.clone(),
            model.id.clone(),
            None,
            provider.default_access_mode.clone(),
            false,
        )
        .await?;

    let turn = client
        .submit_turn(
            session.id.clone(),
            "只回复一句「连接正常」，不要使用任何工具",
            vec![],
            SubmitMode::NormalOrQueue,
        )
        .await?;
    println!("已提交 Turn: {}", turn.id.as_str());

    while let Ok(notif) = events.recv().await {
        match notif {
            ClientNotification::Event(env) => match env.event {
                ServerEvent::TimelineItemDelta { delta, is_final, .. } => {
                    print!("{delta}");
                    if is_final {
                        println!();
                    }
                }
                ServerEvent::TurnUpdated { turn }
                    if matches!(
                        turn.status,
                        TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Cancelled
                    ) =>
                {
                    println!("Turn 结束：{:?}，当前客户端游标 last_seq={}", turn.status, client.last_seq());
                    break;
                }
                _ => {}
            },
            ClientNotification::ConnectionChanged(st) => {
                println!("[连接状态] {st:?}");
            }
            ClientNotification::ResyncRequired { .. } => {
                println!("[需要快照同步]");
            }
        }
    }

    client.shutdown().await;
    Ok(())
}