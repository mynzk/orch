use std::time::Duration;

use agent_protocol::{
    AccessModeInfo, ApprovalDecision, DeltaField, ModelInfo, ProviderId, ProviderInfo,
    ReasoningEffortInfo,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::sync::watch;

use super::{AdapterContext, AgentAdapter, TurnEmitter};

pub struct MockAdapter;

#[async_trait]
impl AgentAdapter for MockAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::Mock
    }

    async fn discover(&self) -> ProviderInfo {
        ProviderInfo {
            id: ProviderId::Mock,
            display_name: "Mock".into(),
            available: true,
            binary_path: None,
            models: [("mock-fast", "Mock Fast", true), ("mock-reasoning", "Mock Reasoning", false)]
                .into_iter()
                .map(|(id, name, is_default)| ModelInfo {
                    id: id.into(),
                    display_name: name.into(),
                    description: "本地模拟，不调用任何模型".into(),
                    reasoning_efforts: ["low", "medium", "high"]
                        .into_iter()
                        .map(|e| ReasoningEffortInfo {
                            id: e.into(),
                            description: String::new(),
                        })
                        .collect(),
                    default_reasoning_effort: Some("medium".into()),
                    is_default,
                })
                .collect(),
            access_modes: vec![
                AccessModeInfo {
                    id: "ask".into(),
                    label: "需审批".into(),
                    description: "执行工具前先弹出审批".into(),
                },
                AccessModeInfo {
                    id: "auto".into(),
                    label: "全自动".into(),
                    description: "不询问，直接执行".into(),
                },
            ],
            default_access_mode: "ask".into(),
        }
    }

    async fn run_turn(
        &self,
        ctx: AdapterContext,
        emitter: TurnEmitter,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        if ctx.access_mode != "auto" {
            let decision = emitter
                .request_approval(
                    "shell_exec",
                    &format!("执行示例命令：检查 {} 目录状态", ctx.workdir.display()),
                    cancel_rx.clone(),
                )
                .await?;
            if decision == ApprovalDecision::Deny {
                emitter
                    .emit_notice("warn", "用户拒绝了工具审批，任务中止")
                    .await?;
                return Ok(());
            }
        }

        let item_id = emitter.start_assistant_text(String::new(), true).await?;
        let chunks = [
            "### 执行结果\n\n",
            &format!("- **指令**：`{}`\n", ctx.prompt),
            &format!("- **图片附件**：{} 张\n", ctx.attachments.len()),
            &format!("- **模型 / 推理**：`{}` / `{}`\n\n", ctx.model, ctx.reasoning_effort),
            "```rust\nfn main() {\n    println!(\"Agent Orchestrator Ready!\");\n}\n```\n",
        ];

        for (idx, chunk) in chunks.iter().enumerate() {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        emitter.finalize_text_item(&item_id, DeltaField::AssistantText).await?;
                        bail!("cancelled by user");
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
            let is_final = idx + 1 == chunks.len();
            emitter
                .append_delta(&item_id, DeltaField::AssistantText, (*chunk).to_string(), is_final)
                .await?;
        }
        Ok(())
    }
}