use std::time::Duration;

use agent_client::{ClientConfig, ClientNotification, DaemonClient};
use agent_protocol::{ProviderId, ServerEvent, SubmitMode, TurnStatus};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = DaemonClient::connect_ready(ClientConfig::default(), Duration::from_secs(5)).await?;
    let mut events = client.subscribe();

    let providers = client.discover_providers().await?;
    println!("可用 Providers:");
    for p in &providers {
        println!("  - {:?}: available={} ({:?})", p.id, p.available, p.binary_path);
    }

    let project = client
        .create_project("client-smoke", "/tmp/agent-demo")
        .await?;
    let session = client
        .create_session(
            project.id.clone(),
            Some("Client 冒烟测试".into()),
            ProviderId::Mock,
            "mock-fast",
            None,
            "ask",
            false,
        )
        .await?;

    let turn = client
        .submit_turn(
            session.id.clone(),
            "检查客户端与断线重放是否就绪",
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
                ServerEvent::TurnUpdated { turn } if turn.status == TurnStatus::Completed => {
                    println!("Turn 完成! 当前客户端游标 last_seq={}", client.last_seq());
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