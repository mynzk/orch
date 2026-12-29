use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_protocol::{
    AgentMemory, DiffScope, ItemId, Project, DIFF_NOT_A_REPO, DIFF_NO_CHECKPOINT, ProjectId, RpcError, RpcMethod, RpcResponseData, RpcResult, ServerEvent,
    Session, SessionId, SessionStatus, SubmitMode, TimelineItem, TimelineItemPayload, Turn,
    TurnId, TurnStatus,
};

use tokio::sync::RwLock;

use crate::bus::EventBus;
use crate::db::{now_ms, Database};
use crate::git;
use crate::runner::TurnRunner;

pub struct AppState {
    pub daemon_id: String,
    /// 本进程可执行文件在启动时的指纹，握手时告诉客户端自己是哪一版
    pub build: Option<String>,
    pub auth_token: String,
    pub data_dir: PathBuf,
    pub db: Database,
    pub bus: EventBus,
    pub runner: TurnRunner,
    /// 正在移除的项目和任务、正在回退的任务的 id，和正在做的是哪一样。备份、还原文件、删 Worktree 要花时间，
    /// 这期间不能再有新的任务和消息进来：记录随后就删掉了，Agent 却还在跑，用户看不到它，也停不了它。
    /// 拿着读锁时，不会有移除和回退从中间开始
    pub closed: RwLock<Closed>,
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
/// 两个任务的文件夹一个套着另一个时也算；独立 Worktree 里的任务谁也不影响
async fn others_at_work(
    state: &AppState,
    session: &Session,
) -> std::result::Result<Vec<String>, RpcError> {
    if session.worktree_path.is_some() {
        return Ok(Vec::new());
    }
    let internal = |e: anyhow::Error| RpcError::internal(e.to_string());
    let real = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let here = real(state.runner.folder_of(session).await.map_err(internal)?);
    let mut titles = Vec::new();
    for other in state.db.list_sessions(None).await.map_err(internal)? {
        if other.id == session.id
            || other.worktree_path.is_some()
            || !state.runner.is_session_busy(&other.id).await
        {
            continue;
        }
        let there = real(state.runner.folder_of(&other).await.map_err(internal)?);
        if here.starts_with(&there) || there.starts_with(&here) {
            titles.push(if other.title.is_empty() { "新任务".into() } else { other.title });
        }
    }
    Ok(titles)
}

/// 仅清理工具在 data_dir/worktrees 下创建的隔离目录，绝不碰任务的文件夹 `folder`。
/// 清理不掉（比如原仓库已经不在了）只是留下一个目录，不妨碍移除任务。
async fn remove_worktrees(folder: &Path, sessions: &[Session]) {
    for worktree in sessions.iter().filter_map(|s| s.worktree_path.as_deref()) {
        if let Err(e) = git::remove_worktree(folder, Path::new(worktree)).await {
            tracing::warn!("failed to remove worktree {worktree}: {e:#}");
        }
    }
}

/// 任务移除后还留在别处的东西：仓库里的快照、粘贴的图片、事件记录里的对话
struct Traces {
    repo: PathBuf,
    sessions: Vec<SessionId>,
    turns: Vec<Turn>,
}

impl Traces {
    /// 任务删掉之后就查不到了，要在那之前记下
    async fn of(state: &AppState, repo: PathBuf, sessions: &[Session]) -> Self {
        let sessions: Vec<SessionId> = sessions.iter().map(|session| session.id.clone()).collect();
        let turns = state.db.turns_of(sessions.clone()).await.unwrap_or_default();
        Self { repo, sessions, turns }
    }

    /// 清不掉也不影响使用，记一笔就行
    async fn wipe(self, state: Arc<AppState>) {
        forget_snapshots(&self.repo, &self.turns).await;
        let images = self.turns.iter().flat_map(|turn| &turn.attachments).map(PathBuf::from).collect();
        remove_unused_images(&state, images).await;
        if let Err(e) = state.db.forget_events(self.sessions).await {
            tracing::warn!("could not remove the events of removed tasks: {e:#}");
        }
    }
}

type Closed = HashMap<String, &'static str>;
const REMOVING: &str = "正在移除";
const REWINDING: &str = "正在回退";

/// 任务要用的、或者要移除的项目。没有、或者正在移除时说明原因
async fn open_project(state: &AppState, closed: &Closed, project_id: ProjectId) -> std::result::Result<Project, RpcError> {
    if let Some(doing) = closed.get(project_id.as_str()) {
        return Err(RpcError::not_found(format!("这个项目{doing}")));
    }
    let found = state.db.get_project(project_id).await.map_err(|e| RpcError::internal(e.to_string()))?;
    found.ok_or_else(|| RpcError::not_found("这个项目已经移除了"))
}

/// 要发消息、移除或回退的任务。没有、或者它和它的项目正在移除或回退时说明原因
async fn open_session(state: &AppState, closed: &Closed, session_id: &SessionId) -> std::result::Result<Session, RpcError> {
    let found = state.db.get_session(session_id.clone()).await.map_err(|e| RpcError::internal(e.to_string()))?;
    let session = found.ok_or_else(|| RpcError::not_found("session not found"))?;
    let ids = [Some(session.id.as_str()), session.project_id.as_ref().map(|id| id.as_str())];
    if let Some(doing) = ids.into_iter().flatten().find_map(|id| closed.get(id)) {
        return Err(RpcError::invalid_params(format!("这个任务{doing}")));
    }
    Ok(session)
}

/// 开始移除或回退一个任务。做完之后，不管成没成，都要从 `closed` 里去掉
async fn close_session(
    state: &AppState,
    session_id: &SessionId,
    doing: &'static str,
) -> std::result::Result<Session, RpcError> {
    let mut closed = state.closed.write().await;
    let session = open_session(state, &closed, session_id).await?;
    closed.insert(session_id.as_str().into(), doing);
    Ok(session)
}

async fn remove_project(state: &Arc<AppState>, project: Project) -> std::result::Result<RpcResponseData, RpcError> {
    let sessions = state
        .db
        .list_sessions(Some(project.id.clone()))
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;

    let all_idle = || async {
        for s in &sessions {
            if let Some(doing) = state.closed.read().await.get(s.id.as_str()) {
                return Err(RpcError::invalid_params(format!("该项目中有任务{doing}，请等它完成后再移除")));
            }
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
    let folder = PathBuf::from(project.root_path);
    remove_worktrees(&folder, &sessions).await;
    let traces = Traces::of(state, folder, &sessions).await;

    state
        .db
        .delete_project(project.id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    tokio::spawn(traces.wipe(state.clone()));
    Ok(RpcResponseData::Removed { backup_refs })
}

async fn rewind(
    state: &Arc<AppState>,
    session: Session,
    turn_id: TurnId,
    despite_others: bool,
) -> std::result::Result<RpcResponseData, RpcError> {
    if state.runner.is_session_busy(&session.id).await {
        return Err(RpcError::invalid_params("任务正在运行，请先停止后再回退"));
    }
    let folder = state
        .runner
        .folder_of(&session)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let Some(target_turn) = state
        .db
        .get_turn(turn_id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
    else {
        return Err(RpcError::not_found("turn not found"));
    };
    if target_turn.session_id != session.id {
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
        let others = others_at_work(state, &session).await?;
        if !others.is_empty() {
            let names: Vec<String> = others.iter().map(|title| format!("「{title}」")).collect();
            return Err(RpcError::invalid_params(format!(
                "同一个文件夹里还有别的任务在运行：{}。回退会把它们改的文件一起还原，等它们做完或停止后再回退",
                names.join("、")
            )));
        }
    }

    // 后台的命令可能还在改文件；它们属于要回退掉的对话，Agent 之后也管不着了
    state.runner.stop_background(&session.id).await;
    if state.runner.is_session_busy(&session.id).await {
        return Err(RpcError::invalid_params("任务正在运行，请先停止后再回退"));
    }

    let mut backup_ref = None;
    if let Some(cp_ref) = checkpoint {
        let workdir = session.checkout(&folder);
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

    let mut gone = state
        .db
        .turns_of(vec![session.id.clone()])
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    gone.retain(|turn| turn.created_at_ms >= target_turn.created_at_ms);
    if let Some(updated_sess) = state
        .db
        .rewind_session_to_turn(session.id.clone(), target_turn, provider_session_id)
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
    forget_snapshots(&folder, &gone).await;

    let (turns, items) = state
        .db
        .get_session_timeline(session.id)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(RpcResponseData::Timeline {
        turns,
        items,
        backup_ref,
        agent_memory,
    })
}

async fn remove_session(state: &Arc<AppState>, session: Session) -> std::result::Result<RpcResponseData, RpcError> {
    state.runner.stop_background(&session.id).await;
    if state.runner.is_session_busy(&session.id).await {
        return Err(RpcError::invalid_params(
            "任务正在运行，请先停止后再移除",
        ));
    }

    let sessions = std::slice::from_ref(&session);
    let backup_refs = backup_worktrees(sessions).await?;
    let mut traces = None;
    if let Ok(folder) = state.runner.folder_of(&session).await {
        remove_worktrees(&folder, sessions).await;
        traces = Some(Traces::of(state, folder, sessions).await);
    }

    state
        .db
        .delete_session(session.id.clone())
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    // 任务自己的文件夹里要是有东西，那是做出来的成果，留给用户；空的才删得掉
    if session.project_id.is_none() {
        let _ = std::fs::remove_dir(session.own_folder(&state.data_dir));
    }
    if let Some(traces) = traces {
        tokio::spawn(traces.wipe(state.clone()));
    }
    Ok(RpcResponseData::Removed { backup_refs })
}

async fn forget_snapshots(repo: &Path, turns: &[Turn]) {
    let checkpointed = turns.iter().filter(|turn| turn.checkpoint_ref.is_some());
    if let Err(e) = git::forget_turns(repo, checkpointed.map(|turn| turn.id.as_str())).await {
        tracing::warn!("could not remove the snapshots of removed turns in {}: {e:#}", repo.display());
    }
}

/// 删掉没有消息用到的图片。只动粘贴时存进数据目录的，用户自己的文件不碰
async fn remove_unused_images(state: &AppState, images: Vec<PathBuf>) {
    let Ok(dir) = state.data_dir.join("attachments").canonicalize() else {
        return;
    };
    let ours = |image: &PathBuf| image.parent().and_then(|dir| dir.canonicalize().ok()).is_some_and(|parent| parent == dir);
    let images = images.into_iter().filter(ours).collect();
    match state.db.unused_attachments(images).await {
        Ok(unused) => {
            for image in unused {
                let _ = std::fs::remove_file(image);
            }
        }
        Err(e) => tracing::warn!("could not look for unused images: {e:#}"),
    }
}

/// 草稿里的图片还没有消息用到，要过这么久才当它没人要了
const UNUSED_IMAGE_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// 一直开着的后台服务定期收拾：用不上的旧事件，以及没有消息用到的图片
pub async fn keep_tidy(state: Arc<AppState>) {
    let mut first = true;
    loop {
        match state.db.trim_events().await {
            Ok(0) => {}
            Ok(events) => tracing::info!("removed {events} old events"),
            Err(e) => tracing::warn!("could not remove old events: {e:#}"),
        }
        if std::mem::take(&mut first) {
            if let Err(e) = state.db.shrink().await {
                tracing::warn!("could not shrink the database: {e:#}");
            }
        }
        let old = |image: &PathBuf| {
            let age = image.metadata().and_then(|meta| meta.modified()).ok().and_then(|at| at.elapsed().ok());
            age.is_some_and(|age| age > UNUSED_IMAGE_AGE)
        };
        let images = std::fs::read_dir(state.data_dir.join("attachments")).into_iter().flatten().flatten();
        remove_unused_images(&state, images.map(|entry| entry.path()).filter(old).collect()).await;
        tokio::time::sleep(Duration::from_secs(3600)).await;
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
    let dir = match (session, project_id) {
        (Some(session), _) => {
            let folder = state.runner.folder_of(&session).await.map_err(internal)?;
            Some(session.workdir(folder))
        }
        (None, Some(id)) => {
            let project = state.db.get_project(id).await.map_err(internal)?;
            project.map(|project| PathBuf::from(project.root_path))
        }
        (None, None) => None,
    };
    Ok(dir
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
            let mut closed = state.closed.write().await;
            let project = open_project(&state, &closed, project_id.clone()).await?;
            closed.insert(project_id.as_str().into(), REMOVING);
            drop(closed);
            let removed = remove_project(&state, project).await;
            state.closed.write().await.remove(project_id.as_str());
            removed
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
            let project = match project_id.clone() {
                Some(id) => {
                    let closed = state.closed.read().await;
                    Some(open_project(&state, &closed, id).await?)
                }
                None => None,
            };

            let session_id = SessionId::new();
            let (worktree_path, worktree_subdir) = if use_worktree {
                let Some(project) = &project else {
                    return Err(RpcError::invalid_params("独立 Worktree 要从一个项目创建，请先选择项目"));
                };
                let (wt, subdir) = git::create_worktree(
                    Path::new(&project.root_path),
                    &state.data_dir,
                    session_id.as_str(),
                )
                .await
                .map_err(|e| RpcError::internal(format!("无法创建独立 Worktree：{e:#}")))?;
                (Some(wt.to_string_lossy().to_string()), subdir)
            } else {
                (None, None)
            };

            let now = now_ms();
            let session = Session {
                id: session_id,
                project_id: project_id.clone(),
                // 留空表示没有显式标题，读取时以第一个问题作为标题
                title: title.map(|t| t.trim().to_string()).unwrap_or_default(),
                provider_id,
                model,
                // 空串表示不指定，交给 Agent 用它自己的默认强度
                reasoning_effort: reasoning_effort.unwrap_or_default(),
                access_mode,
                worktree_path,
                worktree_subdir,
                provider_session_id: None,
                status: SessionStatus::Idle,
                context_usage: None,
                background: Vec::new(),
                queue_held: false,
                created_at_ms: now,
                updated_at_ms: now,
            };
            // 建 Worktree 的这一会儿，项目可能已经移除了，或者正在移除
            let closed = state.closed.read().await;
            let still_there = match project_id {
                Some(id) => open_project(&state, &closed, id).await.map(|_| ()),
                None => Ok(()),
            };
            let worktree = session.worktree_path.clone();
            let saved = match still_there {
                Ok(()) => state.db.insert_session(session).await.map_err(|e| RpcError::internal(e.to_string())),
                Err(gone) => Err(gone),
            };
            drop(closed);
            if let (Err(_), Some(project), Some(worktree)) = (&saved, &project, worktree) {
                git::discard_worktree(Path::new(&project.root_path), Path::new(&worktree)).await;
            }
            let saved = saved?;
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
            let session = close_session(&state, &session_id, REMOVING).await?;
            let removed = remove_session(&state, session).await;
            state.closed.write().await.remove(session_id.as_str());
            removed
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
            let folder = state
                .runner
                .folder_of(&session)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;

            let workdir = session.checkout(folder);
            if !session.may_use_git(&workdir) {
                return Ok(RpcResponseData::SessionDiff { files: Vec::new(), summary: DIFF_NOT_A_REPO.into() });
            }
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
            // 一直拿到排好队、开始执行为止
            let closed = state.closed.read().await;
            let session = open_session(&state, &closed, &session_id).await?;

            // 打断纠偏说的是眼下这件事，不能等排队的都做完才轮到它。
            // 没有在执行的，或者已经停住了，就和普通消息一样排在后面
            let steers = mode == SubmitMode::SteerInterrupt;
            let interrupts = steers
                && !session.queue_held
                && state.runner.is_session_busy(&session_id).await;
            // 之前点过停止的话，发新消息就是接着做：停住的排在它前面，按顺序执行
            state
                .runner
                .release_queue(&session_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;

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
                started_at_ms: None,
                finished_at_ms: None,
                changes: None,
            };
            let inserted = if steers {
                state.db.insert_interruption(turn, interrupts).await
            } else {
                state.db.insert_turn(turn).await.map(|turn| (turn, Vec::new(), Vec::new()))
            };
            let (saved_turn, moved_turns, moved_items) =
                inserted.map_err(|e| RpcError::internal(e.to_string()))?;

            let user_item = TimelineItem {
                id: ItemId::new(),
                session_id: session_id.clone(),
                turn_id: saved_turn.id.clone(),
                payload: TimelineItemPayload::UserMessage {
                    text: prompt,
                    attachments,
                },
                created_at_ms: saved_turn.created_at_ms,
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
            for turn in moved_turns {
                let _ = state.bus.emit(ServerEvent::TurnUpdated { turn }).await;
            }
            for item in moved_items {
                let _ = state.bus.emit(ServerEvent::TimelineItemUpdated { item }).await;
            }
            // 排好了才打断，不然空出来的那一下可能轮到别的
            if interrupts {
                state.runner.make_way_for(&session_id, &saved_turn.id).await;
            }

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
            if !state.runner.stop_turn(&session_id, &turn_id).await {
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
                        if !state.runner.stop_turn(&session_id, &turn_id).await {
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

        RpcMethod::ResumeQueue { session_id } => {
            let closed = state.closed.read().await;
            open_session(&state, &closed, &session_id).await?;
            state
                .runner
                .release_queue(&session_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            state.runner.ensure_scheduled(session_id).await;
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
            let session = close_session(&state, &session_id, REWINDING).await?;
            let rewound = rewind(&state, session, turn_id, despite_others).await;
            state.closed.write().await.remove(session_id.as_str());
            rewound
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
            runner: TurnRunner::new(db.clone(), bus.clone(), data_dir.clone()),
            data_dir,
            db,
            bus,
            closed: Default::default(),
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
                project_id: Some(project_id.clone()),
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
    async fn a_task_without_a_project_has_nothing_to_do_with_any_project() {
        let (base, state, _, project_id) = setup().await;
        let create = |use_worktree: bool| {
            let create = RpcMethod::CreateSession {
                project_id: None,
                title: None,
                provider_id: ProviderId::ClaudeCode,
                model: "opus".into(),
                reasoning_effort: None,
                access_mode: "manual".into(),
                use_worktree,
            };
            dispatch_inner(state.clone(), create)
        };
        // 没有项目就没有可以建 Worktree 的仓库
        let refused = create(true).await.unwrap_err();
        assert!(refused.message.contains("请先选择项目"), "{}", refused.message);
        assert_eq!(task_count(&state).await, 0);
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let RpcResponseData::Session { session } = create(false).await.unwrap() else { panic!() };
            assert_eq!((&session.project_id, &session.worktree_path), (&None, &None));
            tasks.push(session);
        }
        let [made, empty] = tasks.as_slice() else { panic!() };

        // 指令在它自己的文件夹里找，窗口里正选着别的项目也一样；文件夹还没建时只列与目录无关的
        let listed_in = || commands_workdir(&state, Some(project_id.clone()), Some(made.id.clone()));
        assert_eq!(listed_in().await.unwrap(), std::env::temp_dir());
        let folder = |task: &Session| task.own_folder(&state.data_dir);
        for task in &tasks {
            std::fs::create_dir_all(folder(task)).unwrap();
        }
        assert_eq!(listed_in().await.unwrap(), folder(made));

        // 移除项目，不影响它
        dispatch_inner(state.clone(), RpcMethod::DeleteProject { project_id }).await.unwrap();
        assert_eq!(task_count(&state).await, 2);
        // 移除任务，做出来的文件还在；什么都没有的文件夹才一起删掉
        std::fs::write(folder(made).join("report.md"), "done\n").unwrap();
        for task in &tasks {
            dispatch_inner(state.clone(), RpcMethod::DeleteSession { session_id: task.id.clone() }).await.unwrap();
        }
        assert_eq!(task_count(&state).await, 0);
        assert!(folder(made).join("report.md").exists() && !folder(empty).exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_worktree_task_works_in_the_same_subfolder_as_its_project() {
        let (base, state, repo, _) = setup().await;
        std::fs::create_dir_all(repo.join("app/inner")).unwrap();
        std::fs::write(repo.join("app/inner/b.txt"), "b\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "app"]);
        std::fs::create_dir_all(repo.join("fresh")).unwrap();
        let open = async |folder: &str| {
            let root_path = repo.join(folder).to_string_lossy().into_owned();
            let create = RpcMethod::CreateProject { name: folder.into(), root_path };
            let RpcResponseData::Project { project } = dispatch_inner(state.clone(), create).await.unwrap() else { panic!() };
            project
        };

        let app = open("app/inner").await;
        let (id, checkout) = worktree_task(&state, &app.id).await;
        let task = state.db.get_session(id.clone()).await.unwrap().unwrap();
        assert_eq!(task.workdir(&app.root_path), checkout.join("app/inner"));
        assert_eq!(commands_workdir(&state, None, Some(id.clone())).await.unwrap(), checkout.join("app/inner"));

        // 改动和移除管的还是整个 Worktree
        std::fs::write(checkout.join("app/inner/new.txt"), "new\n").unwrap();
        std::fs::write(checkout.join("a.txt"), "two\n").unwrap();
        let diff = RpcMethod::GetSessionDiff { session_id: id.clone(), scope: DiffScope::Uncommitted };
        let RpcResponseData::SessionDiff { files, .. } = dispatch_inner(state.clone(), diff).await.unwrap() else { panic!() };
        let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "app/inner/new.txt"]);
        let removed = dispatch_inner(state.clone(), RpcMethod::DeleteSession { session_id: id }).await.unwrap();
        let RpcResponseData::Removed { backup_refs } = removed else { panic!() };
        assert!(!checkout.exists());
        assert_eq!(git(&repo, &["show", &format!("{}:app/inner/new.txt", backup_refs[0])]), "new");

        // 还没提交过的文件夹，Worktree 里没有，从最上层开始
        let fresh = open("fresh").await;
        let (id, checkout) = worktree_task(&state, &fresh.id).await;
        let task = state.db.get_session(id).await.unwrap().unwrap();
        assert_eq!(task.workdir(&fresh.root_path), checkout);
        std::fs::remove_dir_all(&base).unwrap();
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

    #[tokio::test]
    async fn nothing_new_gets_in_while_something_is_being_removed() {
        let (base, state, repo, project_id) = setup().await;
        let (task, worktree) = worktree_task(&state, &project_id).await;
        let ask = |method| {
            let state = state.clone();
            async move { dispatch_inner(state, method).await.map_err(|e| e.message) }
        };
        let submit = || RpcMethod::SubmitTurn {
            session_id: task.clone(),
            prompt: "看看".into(),
            attachments: vec![],
            mode: SubmitMode::NormalOrQueue,
        };
        let create = || RpcMethod::CreateSession {
            project_id: Some(project_id.clone()),
            title: None,
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: None,
            access_mode: "manual".into(),
            use_worktree: true,
        };
        let remove_task = || RpcMethod::DeleteSession { session_id: task.clone() };
        let remove_project = || RpcMethod::DeleteProject { project_id: project_id.clone() };
        let rewind = || RpcMethod::RewindToTurn { session_id: task.clone(), turn_id: TurnId::new(), despite_others: true };
        for (id, doing) in [(project_id.as_str(), REMOVING), (task.as_str(), REMOVING), (task.as_str(), REWINDING)] {
            state.closed.write().await.insert(id.into(), doing);
            for method in [submit(), RpcMethod::ResumeQueue { session_id: task.clone() }, remove_task(), rewind()] {
                assert_eq!(ask(method).await.unwrap_err(), format!("这个任务{doing}"));
            }
            let reason = ask(remove_project()).await.unwrap_err();
            if id == task.as_str() {
                assert_eq!(reason, format!("该项目中有任务{doing}，请等它完成后再移除"));
            } else {
                assert_eq!((reason.as_str(), ask(create()).await.unwrap_err().as_str()), ("这个项目正在移除", "这个项目正在移除"));
            }
            // 没做成的，不影响正在做的那一样
            assert_eq!(state.closed.write().await.drain().collect::<Vec<_>>(), [(id.to_string(), doing)]);
        }
        assert_eq!((task_count(&state).await, worktree.exists()), (1, true));

        // 正在签出文件时，项目被移除了：说明原因，不留下 Worktree 和它的分支
        let (hook, started) = (repo.join(".git/hooks/post-checkout"), base.join("started"));
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\necho > '{}'\nsleep 1\n", started.display())).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let creating = tokio::spawn(ask(create()));
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ask(remove_project()).await.unwrap();
        assert_eq!(creating.await.unwrap().unwrap_err(), "这个项目已经移除了");
        assert_eq!(task_count(&state).await, 0);
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
        // 移除了的任务，分支留着：里面可能有提交
        let branches = git(&repo, &["branch", "--list", "agent-orch/*"]);
        assert_eq!(branches.trim(), format!("agent-orch/{}", &task.as_str()[..8]));
        // 移除完了，就不再记着
        assert!(state.closed.read().await.is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_request_from_a_newer_app_is_answered() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;

        let (base, state, ..) = setup().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(crate::server::run(listener, state));
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let hello = serde_json::json!({
            "type": "hello", "protocol_version": agent_protocol::PROTOCOL_VERSION, "token": "test", "client_name": "t", "last_seq": null
        });
        // 没有 id 的没法答复，也不能因此断开
        for message in [hello.to_string(), "{}".into(), r#"{"type":"request","id":"7","method":"from_the_future"}"#.into()] {
            ws.send(Message::Text(message.into())).await.unwrap();
        }
        let answer = async {
            loop {
                let Message::Text(text) = ws.next().await.unwrap().unwrap() else { continue };
                let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                if message["type"] == "response" {
                    return message;
                }
            }
        };
        let answer = tokio::time::timeout(Duration::from_secs(10), answer).await.unwrap();
        assert_eq!((answer["id"].as_str(), answer["result"]["ok"].as_str()), (Some("7"), Some("err")), "{answer}");
        assert!(answer.to_string().contains("版本不一样"), "{answer}");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
