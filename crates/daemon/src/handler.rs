use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_protocol::{
    AgentMemory, DiffScope, ItemId, Project, DIFF_NOT_A_REPO, DIFF_NO_CHECKPOINT, ProjectId, RpcError, RpcMethod, RpcResponseData, RpcResult, ServerEvent,
    Session, SessionId, SessionStatus, SubmitMode, TimelineItem, TimelineItemPayload, Turn,
    TurnId, TurnStatus,
};

use crate::bus::EventBus;
use crate::db::{now_ms, Database};
use crate::git;
use crate::runner::TurnRunner;

#[derive(Clone)]
pub struct AppState {
    pub daemon_id: String,
    /// 本进程可执行文件在启动时的指纹，握手时告诉客户端自己是哪一版
    pub build: Option<String>,
    pub auth_token: String,
    pub data_dir: PathBuf,
    pub db: Database,
    pub bus: EventBus,
    pub runner: TurnRunner,
}

pub async fn dispatch(state: Arc<AppState>, method: RpcMethod) -> RpcResult {
    match dispatch_inner(state, method).await {
        Ok(data) => RpcResult::Ok { data },
        Err(error) => RpcResult::Err { error },
    }
}

/// 把这些任务的独立 Worktree 里还没提交的改动存成快照，返回快照的引用。
/// 有一个存不下来就报错，这时还什么都没删，调用方应当放弃移除。
async fn backup_worktrees(sessions: &[Session]) -> std::result::Result<Vec<String>, RpcError> {
    let mut backup_refs = Vec::new();
    for worktree in sessions.iter().filter_map(|s| s.worktree_path.as_deref()) {
        let backup = git::backup_worktree(Path::new(worktree))
            .await
            .map_err(|e| RpcError::internal(format!("没提交的改动备份失败：{e:#}")))?;
        backup_refs.extend(backup);
    }
    Ok(backup_refs)
}

/// 和 `session` 在同一个文件夹里工作、现在正在运行的其他任务的标题。
///
/// 两个项目的文件夹一个套着另一个时也算；独立 Worktree 里的任务谁也不影响
async fn others_at_work(
    state: &AppState,
    session: &Session,
    project: &Project,
) -> std::result::Result<Vec<String>, RpcError> {
    if session.worktree_path.is_some() {
        return Ok(Vec::new());
    }
    let internal = |e: anyhow::Error| RpcError::internal(e.to_string());
    let real = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let here = real(&project.root_path);
    let nearby: Vec<ProjectId> = state
        .db
        .list_projects()
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|other| {
            let there = real(&other.root_path);
            here.starts_with(&there) || there.starts_with(&here)
        })
        .map(|other| other.id)
        .collect();
    let mut titles = Vec::new();
    for other in state.db.list_sessions(None).await.map_err(internal)? {
        if other.id != session.id
            && other.worktree_path.is_none()
            && nearby.contains(&other.project_id)
            && state.runner.is_session_busy(&other.id).await
        {
            titles.push(if other.title.is_empty() { "新任务".into() } else { other.title });
        }
    }
    Ok(titles)
}

/// 仅清理工具在 data_dir/worktrees 下创建的隔离目录，绝不碰用户的 project.root_path。
/// 清理不掉（比如原仓库已经不在了）只是留下一个目录，不妨碍移除任务。
async fn remove_worktrees(project: &Project, sessions: &[Session]) {
    for worktree in sessions.iter().filter_map(|s| s.worktree_path.as_deref()) {
        let root = Path::new(&project.root_path);
        if let Err(e) = git::remove_worktree(root, Path::new(worktree)).await {
            tracing::warn!("failed to remove worktree {worktree}: {e:#}");
        }
    }
}

/// 在哪个目录里列指令：任务实际工作的目录，没有任务时是项目目录。
/// 目录已经不在了就用临时目录，这样至少能列出与项目无关的那些
async fn commands_workdir(
    state: &AppState,
    project_id: Option<ProjectId>,
    session_id: Option<SessionId>,
) -> std::result::Result<PathBuf, RpcError> {
    let internal = |e: anyhow::Error| RpcError::internal(e.to_string());
    let session = match session_id {
        Some(id) => state.db.get_session(id).await.map_err(internal)?,
        None => None,
    };
    let worktree = session.as_ref().and_then(|s| s.worktree_path.clone());
    let dir = match (worktree, session.map(|s| s.project_id).or(project_id)) {
        (Some(worktree), _) => Some(worktree),
        (None, Some(id)) => {
            let project = state.db.get_project(id).await.map_err(internal)?;
            project.map(|p| p.root_path)
        }
        (None, None) => None,
    };
    Ok(dir
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(std::env::temp_dir))
}

async fn dispatch_inner(
    state: Arc<AppState>,
    method: RpcMethod,
) -> std::result::Result<RpcResponseData, RpcError> {
    match method {
        RpcMethod::DiscoverProviders => {
            let providers = state.runner.discover_providers().await;
            Ok(RpcResponseData::Providers { providers })
        }

        RpcMethod::ListCommands {
            provider_id,
            project_id,
            session_id,
        } => {
            let workdir = commands_workdir(&state, project_id, session_id).await?;
            let commands = state
                .runner
                .list_commands(&provider_id, &workdir)
                .await
                .map_err(|e| RpcError::internal(format!("{e:#}")))?;
            Ok(RpcResponseData::Commands { commands })
        }

        RpcMethod::CreateProject { name, root_path } => {
            let project = Project {
                id: ProjectId::new(),
                name,
                root_path,
                created_at_ms: now_ms(),
            };
            let saved = state
                .db
                .insert_project(project)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Project { project: saved })
        }

        RpcMethod::DeleteProject { project_id } => {
            let Some(project) = state
                .db
                .get_project(project_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("project not found"));
            };

            let sessions = state
                .db
                .list_sessions(Some(project_id.clone()))
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;

            let all_idle = || async {
                for s in &sessions {
                    if state.runner.is_session_busy(&s.id).await {
                        return Err(RpcError::invalid_params(
                            "该项目中有正在运行的会话，请先停止任务后再移除",
                        ));
                    }
                }
                Ok(())
            };
            all_idle().await?;
            for s in &sessions {
                state.runner.stop_background(&s.id).await;
            }
            // 去停的时候，Agent 可能正好接着说起来了
            all_idle().await?;

            // 先全部备份好再开始删：有一个存不下来就整个放弃，不会只删掉一部分
            let backup_refs = backup_worktrees(&sessions).await?;
            remove_worktrees(&project, &sessions).await;

            state
                .db
                .delete_project(project_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Removed { backup_refs })
        }

        RpcMethod::ListProjects => {
            let projects = state
                .db
                .list_projects()
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Projects { projects })
        }

        RpcMethod::CreateSession {
            project_id,
            title,
            provider_id,
            model,
            reasoning_effort,
            access_mode,
            use_worktree,
        } => {
            let Some(project) = state
                .db
                .get_project(project_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("project not found"));
            };

            let session_id = SessionId::new();
            let worktree_path = if use_worktree {
                let wt = git::create_worktree(
                    Path::new(&project.root_path),
                    &state.data_dir,
                    session_id.as_str(),
                )
                .await
                .map_err(|e| RpcError::internal(format!("无法创建独立 Worktree：{e:#}")))?;
                Some(wt.to_string_lossy().to_string())
            } else {
                None
            };

            let now = now_ms();
            let session = Session {
                id: session_id,
                project_id,
                // 留空表示没有显式标题，读取时以第一个问题作为标题
                title: title.map(|t| t.trim().to_string()).unwrap_or_default(),
                provider_id,
                model,
                // 空串表示不指定，交给 Agent 用它自己的默认强度
                reasoning_effort: reasoning_effort.unwrap_or_default(),
                access_mode,
                worktree_path,
                provider_session_id: None,
                status: SessionStatus::Idle,
                context_usage: None,
                background: Vec::new(),
                created_at_ms: now,
                updated_at_ms: now,
            };
            let saved = state
                .db
                .insert_session(session)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            let _ = state
                .bus
                .emit(ServerEvent::SessionUpdated {
                    session: saved.clone(),
                })
                .await;
            Ok(RpcResponseData::Session { session: saved })
        }

        RpcMethod::UpdateSessionConfig {
            session_id,
            model,
            reasoning_effort,
            access_mode,
        } => {
            let Some(updated) = state
                .db
                .update_session_config(session_id, model, reasoning_effort, access_mode)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("session not found"));
            };
            state.runner.settings_changed(&updated.id).await;
            let _ = state
                .bus
                .emit(ServerEvent::SessionUpdated {
                    session: updated.clone(),
                })
                .await;
            Ok(RpcResponseData::Session { session: updated })
        }

        RpcMethod::RenameSession { session_id, title } => {
            let Some(renamed) = state
                .db
                .rename_session(session_id, title.trim().to_string())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("session not found"));
            };
            let _ = state
                .bus
                .emit(ServerEvent::SessionUpdated {
                    session: renamed.clone(),
                })
                .await;
            Ok(RpcResponseData::Session { session: renamed })
        }

        RpcMethod::DeleteSession { session_id } => {
            let Some(session) = state
                .db
                .get_session(session_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("session not found"));
            };
            state.runner.stop_background(&session_id).await;
            if state.runner.is_session_busy(&session_id).await {
                return Err(RpcError::invalid_params(
                    "任务正在运行，请先停止后再移除",
                ));
            }

            let sessions = std::slice::from_ref(&session);
            let backup_refs = backup_worktrees(sessions).await?;
            if let Ok(Some(project)) = state.db.get_project(session.project_id.clone()).await {
                remove_worktrees(&project, sessions).await;
            }

            state
                .db
                .delete_session(session_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Removed { backup_refs })
        }

        RpcMethod::ListSessions { project_id } => {
            let sessions = state
                .db
                .list_sessions(project_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Sessions { sessions })
        }

        RpcMethod::GetSessionTimeline { session_id } => {
            let (turns, items) = state
                .runner
                .session_timeline(session_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Timeline {
                turns,
                items,
                backup_ref: None,
                agent_memory: AgentMemory::default(),
            })
        }

        RpcMethod::GetSessionDiff { session_id, scope } => {
            let Some(session) = state
                .db
                .get_session(session_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("session not found"));
            };
            let Some(project) = state
                .db
                .get_project(session.project_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("project not found"));
            };

            let workdir = session
                .worktree_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&project.root_path));

            let diff = match scope {
                DiffScope::Uncommitted => git::get_working_diff(&workdir).await,
                // 找不到主分支（比如还没有任何提交）时，分支改动就是未提交的改动
                DiffScope::Branch => match git::branch_base(&workdir).await {
                    Some(base) => git::get_diff_since(&workdir, &base).await,
                    None => git::get_working_diff(&workdir).await,
                },
                DiffScope::LastTurn => {
                    let (turns, _) = state
                        .db
                        .get_session_timeline(session_id)
                        .await
                        .map_err(|e| RpcError::internal(e.to_string()))?;
                    match turns.iter().rev().find_map(|t| t.checkpoint_ref.as_deref()) {
                        Some(checkpoint) => git::get_diff_since(&workdir, checkpoint)
                            .await
                            // 检查点引用被清掉了，和没有检查点一样处理
                            .or_else(|_| Ok((Vec::new(), DIFF_NO_CHECKPOINT.into()))),
                        None if git::is_git_repo(&workdir).await => {
                            Ok((Vec::new(), DIFF_NO_CHECKPOINT.into()))
                        }
                        None => Ok((Vec::new(), DIFF_NOT_A_REPO.into())),
                    }
                }
                DiffScope::Turn(turn_id) => {
                    let turn = state
                        .db
                        .get_turn(turn_id.clone())
                        .await
                        .map_err(|e| RpcError::internal(e.to_string()))?
                        .filter(|turn| turn.session_id == session_id);
                    match turn.and_then(|turn| turn.checkpoint_ref) {
                        // 快照被清掉了，和没有检查点一样处理
                        Some(checkpoint) => {
                            git::get_turn_diff(&workdir, &checkpoint, turn_id.as_str())
                                .await
                                .or_else(|_| Ok((Vec::new(), DIFF_NO_CHECKPOINT.into())))
                        }
                        None => Ok((Vec::new(), DIFF_NO_CHECKPOINT.into())),
                    }
                }
            };
            let (files, summary) = diff.map_err(|e: anyhow::Error| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::SessionDiff { files, summary })
        }

        RpcMethod::SubmitTurn {
            session_id,
            prompt,
            attachments,
            mode,
        } => {
            let Some(session) = state
                .db
                .get_session(session_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("session not found"));
            };

            if mode == SubmitMode::SteerInterrupt {
                state.runner.cancel_active_turn(&session_id, None).await;
            }

            let now = now_ms();
            let turn = Turn {
                id: TurnId::new(),
                session_id: session_id.clone(),
                user_prompt: prompt.clone(),
                attachments: attachments.clone(),
                checkpoint_ref: None,
                provider_session_id: session.provider_session_id.clone(),
                status: TurnStatus::Queued,
                created_at_ms: now,
                finished_at_ms: None,
                changes: None,
            };
            let saved_turn = state
                .db
                .insert_turn(turn)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;

            let user_item = TimelineItem {
                id: ItemId::new(),
                session_id: session_id.clone(),
                turn_id: saved_turn.id.clone(),
                payload: TimelineItemPayload::UserMessage {
                    text: prompt,
                    attachments,
                },
                created_at_ms: now,
            };
            let _ = state.db.insert_timeline_item(user_item.clone()).await;
            let _ = state
                .bus
                .emit(ServerEvent::TimelineItemAdded { item: user_item })
                .await;
            let _ = state
                .bus
                .emit(ServerEvent::TurnUpdated {
                    turn: saved_turn.clone(),
                })
                .await;

            // 任务的第一个问题就是它的标题：标题此前为空时，把带新标题的会话推给客户端
            if session.title.is_empty() {
                if let Ok(Some(titled)) = state.db.get_session(session_id.clone()).await {
                    if !titled.title.is_empty() {
                        let _ = state
                            .bus
                            .emit(ServerEvent::SessionUpdated { session: titled })
                            .await;
                    }
                }
            }

            state.runner.ensure_scheduled(session_id).await;

            Ok(RpcResponseData::TurnAccepted { turn: saved_turn })
        }

        RpcMethod::CancelTurn {
            session_id,
            turn_id,
        } => {
            let cancelled = state
                .runner
                .cancel_active_turn(&session_id, Some(&turn_id))
                .await;
            if !cancelled {
                let dequeued = state
                    .db
                    .leave_queue(turn_id.clone(), TurnStatus::Cancelled, Some(now_ms()))
                    .await
                    .map_err(|e| RpcError::internal(e.to_string()))?;
                match dequeued {
                    Some(turn) => {
                        let _ = state.bus.emit(ServerEvent::TurnUpdated { turn }).await;
                    }
                    // 就在这一会儿轮到它执行了，或者它已经不在跑了
                    None => {
                        if !state.runner.cancel_active_turn(&session_id, Some(&turn_id)).await {
                            state
                                .runner
                                .close_stale_turn(session_id, turn_id)
                                .await
                                .map_err(|e| RpcError::internal(e.to_string()))?;
                        }
                    }
                }
            }
            Ok(RpcResponseData::Empty)
        }

        RpcMethod::RemoveQueuedTurn { session_id, turn_id } => {
            let removed = state
                .db
                .remove_queued_turn(session_id.clone(), turn_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            if !removed {
                return Err(RpcError::invalid_params("这条消息已经不在排队了"));
            }
            let _ = state
                .bus
                .emit(ServerEvent::TurnRemoved { session_id: session_id.clone(), turn_id })
                .await;
            // 任务的标题可能就是取自这条消息
            if let Ok(Some(session)) = state.db.get_session(session_id).await {
                let _ = state.bus.emit(ServerEvent::SessionUpdated { session }).await;
            }
            Ok(RpcResponseData::Empty)
        }

        RpcMethod::ResolveApproval {
            approval_id,
            reply,
        } => {
            state
                .runner
                .resolve_approval(approval_id, reply)
                .await
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            Ok(RpcResponseData::Empty)
        }

        RpcMethod::StopBackground { session_id } => {
            state.runner.stop_background(&session_id).await;
            Ok(RpcResponseData::Empty)
        }

        RpcMethod::RewindToTurn {
            session_id,
            turn_id,
            despite_others,
        } => {
            if state.runner.is_session_busy(&session_id).await {
                return Err(RpcError::invalid_params("任务正在运行，请先停止后再回退"));
            }
            let Some(session) = state
                .db
                .get_session(session_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("session not found"));
            };
            let Some(project) = state
                .db
                .get_project(session.project_id.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("project not found"));
            };
            let Some(target_turn) = state
                .db
                .get_turn(turn_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            else {
                return Err(RpcError::not_found("turn not found"));
            };
            if target_turn.session_id != session_id {
                return Err(RpcError::invalid_params("turn does not belong to session"));
            }

            // 目标可能是一条没轮到执行的消息：文件和 Agent 的记忆都以第一个真正执行过的轮次为准
            let start = state
                .db
                .first_start_from(&target_turn)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;

            let checkpoint = start.as_ref().and_then(|start| start.checkpoint_ref.as_deref());
            if checkpoint.is_some() && !despite_others {
                let others = others_at_work(&state, &session, &project).await?;
                if !others.is_empty() {
                    let names: Vec<String> = others.iter().map(|title| format!("「{title}」")).collect();
                    return Err(RpcError::invalid_params(format!(
                        "同一个文件夹里还有别的任务在运行：{}。回退会把它们改的文件一起还原，等它们做完或停止后再回退",
                        names.join("、")
                    )));
                }
            }

            // 后台的命令可能还在改文件；它们属于要回退掉的对话，Agent 之后也管不着了
            state.runner.stop_background(&session_id).await;
            if state.runner.is_session_busy(&session_id).await {
                return Err(RpcError::invalid_params("任务正在运行，请先停止后再回退"));
            }

            let mut backup_ref = None;
            if let Some(cp_ref) = checkpoint {
                let workdir = session
                    .worktree_path
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(&project.root_path));
                backup_ref = Some(
                    git::restore_checkpoint(&workdir, cp_ref)
                        .await
                        .map_err(|e| {
                            RpcError::internal(format!("checkpoint restore failed: {e:#}"))
                        })?,
                );
            }

            let (provider_session_id, agent_memory) = state
                .runner
                .forget_from(&session, start.as_ref())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;

            if let Some(updated_sess) = state
                .db
                .rewind_session_to_turn(session_id.clone(), target_turn, provider_session_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            {
                let _ = state
                    .bus
                    .emit(ServerEvent::SessionUpdated {
                        session: updated_sess,
                    })
                    .await;
            }

            let (turns, items) = state
                .db
                .get_session_timeline(session_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(RpcResponseData::Timeline {
                turns,
                items,
                backup_ref,
                agent_memory,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_protocol::ProviderId;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// 一个 daemon 状态、一个只有一次提交的仓库，以及在它上面登记的项目
    async fn setup() -> (PathBuf, Arc<AppState>, PathBuf, ProjectId) {
        let base = std::env::temp_dir().join(format!("orch-handler-{}", TurnId::new().as_str()));
        let (repo, data_dir) = (base.join("repo"), base.join("data"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let db = Database::open(&data_dir.join("state.db")).unwrap();
        let bus = EventBus::new(db.clone());
        let state = Arc::new(AppState {
            daemon_id: "test".into(),
            build: None,
            auth_token: "test".into(),
            data_dir,
            runner: TurnRunner::new(db.clone(), bus.clone()),
            db,
            bus,
        });
        let created = dispatch_inner(
            state.clone(),
            RpcMethod::CreateProject {
                name: "repo".into(),
                root_path: repo.to_string_lossy().into(),
            },
        )
        .await
        .unwrap();
        let RpcResponseData::Project { project } = created else {
            panic!("unexpected response: {created:?}")
        };
        (base, state, repo, project.id)
    }

    async fn worktree_task(state: &Arc<AppState>, project_id: &ProjectId) -> (SessionId, PathBuf) {
        let created = dispatch_inner(
            state.clone(),
            RpcMethod::CreateSession {
                project_id: project_id.clone(),
                title: None,
                provider_id: ProviderId::ClaudeCode,
                model: "opus".into(),
                reasoning_effort: None,
                access_mode: "manual".into(),
                use_worktree: true,
            },
        )
        .await
        .unwrap();
        let RpcResponseData::Session { session } = created else {
            panic!("unexpected response: {created:?}")
        };
        (session.id, session.worktree_path.unwrap().into())
    }

    async fn task_count(state: &AppState) -> usize {
        state.db.list_sessions(None).await.unwrap().len()
    }

    #[tokio::test]
    async fn commands_are_listed_where_the_agent_will_actually_run() {
        let (base, state, repo, project_id) = setup().await;
        let (task, worktree) = worktree_task(&state, &project_id).await;
        let project = Some(project_id);

        let dir = commands_workdir(&state, project.clone(), Some(task)).await.unwrap();
        assert_eq!(dir, worktree);
        let dir = commands_workdir(&state, project.clone(), None).await.unwrap();
        assert_eq!(dir, repo);
        assert_eq!(commands_workdir(&state, None, None).await.unwrap(), std::env::temp_dir());

        // 项目目录被移走了，仍然能列出与项目无关的
        std::fs::remove_dir_all(&base).unwrap();
        let dir = commands_workdir(&state, project, None).await.unwrap();
        assert_eq!(dir, std::env::temp_dir());
    }

    #[tokio::test]
    async fn removing_a_task_snapshots_its_uncommitted_worktree_changes() {
        let (base, state, repo, project_id) = setup().await;
        let (clean, clean_wt) = worktree_task(&state, &project_id).await;
        let (dirty, dirty_wt) = worktree_task(&state, &project_id).await;
        std::fs::write(dirty_wt.join("new.txt"), "agent work\n").unwrap();

        let mut removed = Vec::new();
        for session_id in [clean, dirty] {
            let result =
                dispatch_inner(state.clone(), RpcMethod::DeleteSession { session_id }).await;
            let Ok(RpcResponseData::Removed { backup_refs }) = result else {
                panic!("unexpected response: {result:?}")
            };
            removed.push(backup_refs);
        }
        assert!(removed[0].is_empty());
        let [backup] = removed[1].as_slice() else {
            panic!("expected one backup: {removed:?}")
        };
        assert!(!clean_wt.exists() && !dirty_wt.exists());
        assert_eq!(task_count(&state).await, 0);
        assert_eq!(git(&repo, &["show", &format!("{backup}:new.txt")]), "agent work");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn removing_a_project_deletes_nothing_when_one_worktree_cannot_be_saved() {
        let (base, state, repo, project_id) = setup().await;
        let (_, first) = worktree_task(&state, &project_id).await;
        let (_, second) = worktree_task(&state, &project_id).await;
        for wt in [&first, &second] {
            std::fs::write(wt.join("new.txt"), "agent work\n").unwrap();
        }
        // 其中一个里面嵌着另一个仓库，快照存不下它
        let inner = first.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "-q"]);
        git(&inner, &["commit", "-q", "--allow-empty", "-m", "inner"]);

        let delete = RpcMethod::DeleteProject { project_id };
        let err = dispatch_inner(state.clone(), delete.clone()).await.unwrap_err();
        assert!(err.message.contains("inner/"), "{}", err.message);
        assert!(first.join("new.txt").exists() && second.join("new.txt").exists());
        assert_eq!(task_count(&state).await, 2);

        // 处理掉嵌套的仓库之后就能移除了，两个任务的改动都有备份
        std::fs::remove_dir_all(&inner).unwrap();
        let result = dispatch_inner(state.clone(), delete).await;
        let Ok(RpcResponseData::Removed { backup_refs }) = result else {
            panic!("unexpected response: {result:?}")
        };
        assert_eq!(backup_refs.len(), 2);
        assert!(!first.exists() && !second.exists());
        assert_eq!(task_count(&state).await, 0);
        for backup in &backup_refs {
            assert_eq!(git(&repo, &["show", &format!("{backup}:new.txt")]), "agent work");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
