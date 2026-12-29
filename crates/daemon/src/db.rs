use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_protocol::{
    BackgroundTask, ContextUsage, DeltaField, EventEnvelope, ItemId, Project, ProjectId, ProviderId, ServerEvent, Session,
    SessionId, SessionStatus, TimelineItem, TimelineItemPayload, Turn, TurnChanges, TurnId, TurnStatus,
};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

const SESSION_COLS: &str = "id, project_id, title, provider_json, model, reasoning_effort, access_mode_json, worktree_path, provider_session_id, status_json, created_at_ms, updated_at_ms, worktree_subdir";
/// 读取会话时多带几列：第一条带文字的提问，用来给没有显式标题的任务生成标题；
/// 是不是有排队的消息停住了，队列里没有东西时不算
const SESSION_SELECT: &str = "id, project_id, title, provider_json, model, reasoning_effort, access_mode_json, worktree_path, provider_session_id, status_json, created_at_ms, updated_at_ms, context_tokens, context_window, (SELECT user_prompt FROM turns WHERE turns.session_id = sessions.id AND trim(user_prompt, char(32, 9, 10, 13)) <> '' ORDER BY created_at_ms, turns.rowid LIMIT 1), background_json, (queue_held AND EXISTS (SELECT 1 FROM turns WHERE turns.session_id = sessions.id AND status_json = '\"queued\"')), worktree_subdir";
const TURN_COLS: &str = "id, session_id, user_prompt, checkpoint_ref, provider_session_id, status_json, created_at_ms, finished_at_ms, attachments_json, changes_json, started_at_ms";

/// 后台退出时正在进行的那一轮
const INTERRUPTED: &str = "已中断：后台服务在这一轮做完之前退出了。已有的改动都还在，可以发消息让它接着做。";
/// 后台退出时还没轮到的消息
const NEVER_STARTED: &str = "没有执行：后台服务退出时这条还没开始。需要的话请重新发送。";

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// 事件至少留这么多条。客户端落后超过一千条就不靠它补了
const KEPT_EVENTS: u64 = 10_000;
/// 删旧事件时一批最多删这么多条，不让别的操作等太久
const TRIM_BATCH: i64 = 20_000;

/// 一轮开始执行时的情形，回退到它之前要用
#[derive(Debug, Clone)]
pub struct TurnStart {
    pub at_ms: i64,
    /// 当时工作区的检查点；项目不是 Git 仓库时没有
    pub checkpoint_ref: Option<String>,
    /// 当时 Agent 在哪个会话里
    pub provider_session_id: Option<String>,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                root_path TEXT NOT NULL UNIQUE,
                created_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
                title TEXT NOT NULL,
                provider_json TEXT NOT NULL,
                model TEXT NOT NULL,
                reasoning_effort TEXT NOT NULL DEFAULT '',
                access_mode_json TEXT NOT NULL,
                worktree_path TEXT,
                provider_session_id TEXT,
                status_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                context_tokens INTEGER,
                context_window INTEGER
            );

            CREATE TABLE IF NOT EXISTS turns (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                user_prompt TEXT NOT NULL,
                checkpoint_ref TEXT,
                provider_session_id TEXT,
                status_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                finished_at_ms INTEGER,
                attachments_json TEXT,
                changes_json TEXT,
                started_at_ms INTEGER
            );

            CREATE TABLE IF NOT EXISTS timeline_items (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
                payload_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_timeline_session
                ON timeline_items(session_id, created_at_ms);
            -- 删掉一轮、一个任务时要靠它们找到下面的内容。没有的话每删一轮都要把全部对话翻一遍，
            -- 这期间所有任务都得等着
            CREATE INDEX IF NOT EXISTS idx_timeline_turn ON timeline_items(turn_id);
            CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id, created_at_ms);

            CREATE TABLE IF NOT EXISTS event_log (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_ms INTEGER NOT NULL,
                event_json TEXT NOT NULL
            );
            ",
        )?;

        // 无损兼容旧版 state.db 的增量列迁移
        ensure_column(&conn, "turns", "provider_session_id", "TEXT")?;
        ensure_column(&conn, "turns", "attachments_json", "TEXT")?;
        ensure_column(&conn, "turns", "changes_json", "TEXT")?;
        ensure_column(&conn, "turns", "started_at_ms", "INTEGER")?;
        ensure_column(&conn, "turns", "interrupts", "INTEGER NOT NULL DEFAULT 0")?;
        // 旧版没记开始时间，补上最早的可能：提交之后，并且前面的轮次都已结束。
        // 没有正常结束的要留下过检查点或内容才算执行过，否则还没开始就取消或中断了。
        // 后台退出时没轮到的那些没有结束时间，多出来的一条内容是我们加的说明。
        // 每次打开都查一遍：新旧版本可能交替运行
        conn.execute(
            "UPDATE turns SET started_at_ms = MAX(created_at_ms, COALESCE(
                 (SELECT MAX(prev.finished_at_ms) FROM turns prev
                  WHERE prev.session_id = turns.session_id AND prev.created_at_ms < turns.created_at_ms),
                 0))
             WHERE started_at_ms IS NULL AND (
                 status_json IN (?1, ?2)
                 OR checkpoint_ref IS NOT NULL
                 OR ((status_json != ?3 OR finished_at_ms IS NOT NULL)
                     AND (SELECT COUNT(*) FROM timeline_items item
                          WHERE item.session_id = turns.session_id AND item.turn_id = turns.id) > 1))",
            params![
                serde_json::to_string(&TurnStatus::Completed)?,
                serde_json::to_string(&TurnStatus::Failed)?,
                serde_json::to_string(&TurnStatus::Cancelled)?
            ],
        )?;
        ensure_column(&conn, "sessions", "reasoning_effort", "TEXT DEFAULT ''")?;
        ensure_column(&conn, "sessions", "context_tokens", "INTEGER")?;
        ensure_column(&conn, "sessions", "context_window", "INTEGER")?;
        ensure_column(&conn, "sessions", "background_json", "TEXT")?;
        ensure_column(&conn, "sessions", "queue_held", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "sessions", "worktree_subdir", "TEXT")?;
        ensure_nullable_project_id(&conn)?;
        // 旧版给没起名的任务存了占位标题；清空后读取时会改用第一个问题
        conn.execute("UPDATE sessions SET title = '' WHERE title = 'New Agent Task'", [])?;
        // 旧版内置的模拟 Agent 已移除。用它建的任务改记为自定义 Agent，仍然可以查看和移除；
        // 不改的话这个取值解析不了，整个任务列表都会读取失败
        conn.execute(
            r#"UPDATE sessions SET provider_json = '{"custom":"mock"}' WHERE provider_json = '"mock"'"#,
            [],
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    async fn run_blocking<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
            f(&mut guard)
        })
        .await?
    }

    // ==================== Event Log ====================

    pub async fn append_event(&self, event: ServerEvent) -> Result<EventEnvelope> {
        let ts = now_ms();
        let event_json = serde_json::to_string(&event)?;
        self.run_blocking(move |conn| {
            conn.execute(
                "INSERT INTO event_log (timestamp_ms, event_json) VALUES (?1, ?2)",
                params![ts, event_json],
            )?;
            let seq = conn.last_insert_rowid() as u64;
            Ok(EventEnvelope {
                seq,
                timestamp_ms: ts,
                event,
            })
        })
        .await
    }

    pub async fn current_seq(&self) -> Result<u64> {
        self.run_blocking(|conn| {
            // 最后几条可能随任务一起删掉了，不能看表里还剩的最大是多少
            let seq: Option<i64> = conn
                .query_row("SELECT seq FROM sqlite_sequence WHERE name = 'event_log'", [], |r| r.get(0))
                .optional()?;
            Ok(seq.unwrap_or(0) as u64)
        })
        .await
    }

    /// 删掉用不上的旧事件，返回删了多少条。
    ///
    /// 事件只用来让断线的客户端补上错过的，落后太多的会整个重新加载；对话本身另外存着。
    /// 没做完的轮次例外：后台意外退出后，要靠它们找回输出到一半的文字。
    pub async fn trim_events(&self) -> Result<usize> {
        let newest = self.current_seq().await?;
        let Some(last) = newest.checked_sub(KEPT_EVENTS) else {
            return Ok(0);
        };
        let mut trimmed = 0;
        // 第一次可能有上百万条。分批删，中间让别的操作也能用数据库
        loop {
            let deleted = self
                .run_blocking(move |conn| {
                    let Some(first) = conn.query_row("SELECT MIN(seq) FROM event_log", [], |r| r.get::<_, Option<i64>>(0))?
                    else {
                        return Ok(0);
                    };
                    let unfinished = params![
                        serde_json::to_string(&TurnStatus::Running)?,
                        serde_json::to_string(&TurnStatus::WaitingApproval)?
                    ];
                    let since: Option<i64> = conn.query_row(
                        "SELECT MIN(created_at_ms) FROM turns WHERE status_json IN (?1, ?2)",
                        unfinished,
                        |r| r.get(0),
                    )?;
                    Ok(conn.execute(
                        "DELETE FROM event_log WHERE seq <= ?1 AND timestamp_ms < ?2",
                        params![(last as i64).min(first + TRIM_BATCH), since.unwrap_or(i64::MAX)],
                    )?)
                })
                .await?;
            trimmed += deleted;
            if deleted == 0 {
                return Ok(trimmed);
            }
        }
    }

    /// 删掉的内容多过留下的时，把空出来的地方还给磁盘。期间别的操作都要等着，只在刚启动时调用
    pub async fn shrink(&self) -> Result<()> {
        self.run_blocking(|conn| {
            let pragma = |name: &str| conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0));
            let (free, total, size) = (pragma("freelist_count")?, pragma("page_count")?, pragma("page_size")?);
            if free * 2 > total && free * size > 16 * 1024 * 1024 {
                conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
            }
            Ok(())
        })
        .await
    }

    /// 任务移除之后，把它们留在事件里的对话也删掉
    pub async fn forget_events(&self, sessions: Vec<SessionId>) -> Result<()> {
        // 先删旧的，剩下的不多，逐条找也很快
        self.trim_events().await?;
        self.run_blocking(move |conn| {
            let tx = conn.transaction()?;
            for id in sessions {
                tx.execute("DELETE FROM event_log WHERE instr(event_json, ?1) > 0", params![id.as_str()])?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// 这些文件里，没有任何一条消息用到的那些
    pub async fn unused_attachments(&self, files: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        self.run_blocking(move |conn| {
            let mut used = conn.prepare("SELECT 1 FROM turns WHERE instr(attachments_json, ?1) > 0 LIMIT 1")?;
            let mut unused = Vec::new();
            for file in files {
                // 文件名是随机生成的，按它认就够了，不受数据目录换过写法的影响
                let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !used.exists(params![name])? {
                    unused.push(file);
                }
            }
            Ok(unused)
        })
        .await
    }

    pub async fn replay_events_since(
        &self,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<EventEnvelope>> {
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, timestamp_ms, event_json
                 FROM event_log
                 WHERE seq > ?1
                 ORDER BY seq ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![after_seq as i64, limit as i64], |row| {
                let seq: i64 = row.get(0)?;
                let timestamp_ms: i64 = row.get(1)?;
                let event_json: String = row.get(2)?;
                Ok((seq as u64, timestamp_ms, event_json))
            })?;

            let mut out = Vec::new();
            for row in rows {
                let (seq, timestamp_ms, event_json) = row?;
                let event: ServerEvent = serde_json::from_str(&event_json)?;
                out.push(EventEnvelope {
                    seq,
                    timestamp_ms,
                    event,
                });
            }
            Ok(out)
        })
        .await
    }

    // ==================== Projects ====================
    pub async fn delete_project(&self, project_id: ProjectId) -> Result<bool> {
        self.run_blocking(move |conn| {
            let affected = conn.execute(
                "DELETE FROM projects WHERE id = ?1",
                params![project_id.as_str()],
            )?;
            Ok(affected > 0)
        })
        .await
    }

    /// 幂等绑定目录：如果同一个 root_path 已经存在，直接返回原有 Project
    pub async fn insert_project(&self, project: Project) -> Result<Project> {
        let p = project.clone();
        self.run_blocking(move |conn| {
            conn.execute(
                "INSERT INTO projects (id, name, root_path, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(root_path) DO UPDATE SET name = excluded.name",
                params![p.id.as_str(), p.name, p.root_path, p.created_at_ms],
            )?;
            let saved = conn.query_row(
                "SELECT id, name, root_path, created_at_ms FROM projects WHERE root_path = ?1",
                params![p.root_path],
                |row| {
                    Ok(Project {
                        id: ProjectId(row.get(0)?),
                        name: row.get(1)?,
                        root_path: row.get(2)?,
                        created_at_ms: row.get(3)?,
                    })
                },
            )?;
            Ok(saved)
        })
        .await
    }

    pub async fn get_project(&self, project_id: ProjectId) -> Result<Option<Project>> {
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, root_path, created_at_ms FROM projects WHERE id = ?1",
            )?;
            stmt.query_row(params![project_id.as_str()], |row| {
                Ok(Project {
                    id: ProjectId(row.get(0)?),
                    name: row.get(1)?,
                    root_path: row.get(2)?,
                    created_at_ms: row.get(3)?,
                })
            })
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        self.run_blocking(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, root_path, created_at_ms FROM projects ORDER BY created_at_ms DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(Project {
                    id: ProjectId(row.get(0)?),
                    name: row.get(1)?,
                    root_path: row.get(2)?,
                    created_at_ms: row.get(3)?,
                })
            })?;
            let mut list = Vec::new();
            for r in rows {
                list.push(r?);
            }
            Ok(list)
        })
        .await
    }

    // ==================== Sessions ====================

    pub async fn insert_session(&self, session: Session) -> Result<Session> {
        let s = session.clone();
        self.run_blocking(move |conn| {
            conn.execute(
                &format!(
                    "INSERT INTO sessions ({SESSION_COLS})
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
                ),
                params![
                    s.id.as_str(),
                    s.project_id.as_ref().map(ProjectId::as_str),
                    s.title,
                    serde_json::to_string(&s.provider_id)?,
                    s.model,
                    s.reasoning_effort,
                    serde_json::to_string(&s.access_mode)?,
                    s.worktree_path,
                    s.provider_session_id,
                    serde_json::to_string(&s.status)?,
                    s.created_at_ms,
                    s.updated_at_ms,
                    s.worktree_subdir
                ],
            )?;
            Ok(s)
        })
        .await
    }

    pub async fn get_session(&self, session_id: SessionId) -> Result<Option<Session>> {
        self.run_blocking(move |conn| {
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    pub async fn update_session_status(
        &self,
        session_id: SessionId,
        status: SessionStatus,
    ) -> Result<Option<Session>> {
        let ts = now_ms();
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE sessions SET status_json = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![serde_json::to_string(&status)?, ts, session_id.as_str()],
            )?;
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    pub async fn update_session_provider_session_id(
        &self,
        session_id: SessionId,
        provider_session_id: String,
    ) -> Result<Option<Session>> {
        let ts = now_ms();
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE sessions SET provider_session_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![provider_session_id, ts, session_id.as_str()],
            )?;
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    /// 更新上下文窗口的占用，没给的那一项保持不变。没有变化时返回 None。
    ///
    /// 新任务的第一轮还不知道窗口多大，先沿用同一个模型在别的任务里报告过的。
    pub async fn update_session_context(
        &self,
        session_id: SessionId,
        tokens: Option<u64>,
        window: Option<u64>,
    ) -> Result<Option<Session>> {
        self.run_blocking(move |conn| {
            let changed = conn.execute(
                "WITH next AS (
                     SELECT coalesce(?2, s.context_tokens) AS tokens,
                            coalesce(?3, s.context_window, (
                                SELECT o.context_window FROM sessions o
                                WHERE o.provider_json = s.provider_json AND o.model = s.model
                                  AND o.context_window IS NOT NULL
                                ORDER BY o.updated_at_ms DESC LIMIT 1
                            )) AS window
                     FROM sessions s WHERE s.id = ?1
                 )
                 UPDATE sessions
                 SET context_tokens = (SELECT tokens FROM next), context_window = (SELECT window FROM next)
                 WHERE id = ?1 AND (context_tokens IS NOT (SELECT tokens FROM next)
                                    OR context_window IS NOT (SELECT window FROM next))",
                params![
                    session_id.as_str(),
                    tokens.map(|tokens| tokens as i64),
                    window.map(|window| window as i64)
                ],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    /// 更新 Agent 留在后台的事情。没有变化时返回 None
    pub async fn update_session_background(
        &self,
        session_id: SessionId,
        tasks: Vec<BackgroundTask>,
    ) -> Result<Option<Session>> {
        self.run_blocking(move |conn| {
            let tasks = (!tasks.is_empty()).then(|| serde_json::to_string(&tasks)).transpose()?;
            let changed = conn.execute(
                "UPDATE sessions SET background_json = ?1 WHERE id = ?2 AND background_json IS NOT ?1",
                params![tasks, session_id.as_str()],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    /// 停住队列：排队的消息留着，但不再轮到它们执行
    pub async fn hold_queue(&self, session_id: SessionId) -> Result<()> {
        self.run_blocking(move |conn| {
            conn.execute("UPDATE sessions SET queue_held = 1 WHERE id = ?1", params![session_id.as_str()])?;
            Ok(())
        })
        .await
    }

    /// 停住的队列可以接着执行了。本来就没停住时返回 None
    pub async fn release_queue(&self, session_id: SessionId) -> Result<Option<Session>> {
        self.run_blocking(move |conn| {
            let changed = conn.execute(
                "UPDATE sessions SET queue_held = 0 WHERE id = ?1 AND queue_held",
                params![session_id.as_str()],
            )?;
            if changed == 0 { Ok(None) } else { query_session_by_id(conn, &session_id) }
        })
        .await
    }

    pub async fn update_session_config(
        &self,
        session_id: SessionId,
        model: Option<String>,
        reasoning_effort: Option<String>,
        access_mode: Option<String>,
    ) -> Result<Option<Session>> {
        let ts = now_ms();
        self.run_blocking(move |conn| {
            if let Some(m) = model {
                conn.execute(
                    // 不同模型的窗口大小可能不同，换了就重新认
                    "UPDATE sessions SET model = ?1, updated_at_ms = ?2, context_window = CASE
                         WHEN model = ?1 THEN context_window
                         ELSE (SELECT o.context_window FROM sessions o
                               WHERE o.provider_json = sessions.provider_json AND o.model = ?1
                                 AND o.context_window IS NOT NULL
                               ORDER BY o.updated_at_ms DESC LIMIT 1)
                     END WHERE id = ?3",
                    params![m, ts, session_id.as_str()],
                )?;
            }
            if let Some(eff) = reasoning_effort {
                conn.execute(
                    "UPDATE sessions SET reasoning_effort = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![eff, ts, session_id.as_str()],
                )?;
            }
            if let Some(am) = access_mode {
                conn.execute(
                    "UPDATE sessions SET access_mode_json = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![serde_json::to_string(&am)?, ts, session_id.as_str()],
                )?;
            }
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    /// 改标题。空标题即取消自定义名字，读取时重新以第一个问题作为标题。
    /// 不更新活动时间：改名不该让任务在列表里跳到最前面。
    pub async fn rename_session(
        &self,
        session_id: SessionId,
        title: String,
    ) -> Result<Option<Session>> {
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![title, session_id.as_str()],
            )?;
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    /// 删除任务；它的各轮对话和时间线条目随外键级联一并删除
    pub async fn delete_session(&self, session_id: SessionId) -> Result<bool> {
        self.run_blocking(move |conn| {
            let affected = conn.execute(
                "DELETE FROM sessions WHERE id = ?1",
                params![session_id.as_str()],
            )?;
            Ok(affected > 0)
        })
        .await
    }

    pub async fn list_sessions(&self, project_id: Option<ProjectId>) -> Result<Vec<Session>> {
        self.run_blocking(move |conn| {
            let mut list = Vec::new();
            if let Some(pid) = project_id {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SESSION_SELECT} FROM sessions WHERE project_id = ?1 ORDER BY updated_at_ms DESC"
                ))?;
                let rows = stmt.query_map(params![pid.as_str()], parse_session_row)?;
                for r in rows {
                    list.push(r?);
                }
            } else {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SESSION_SELECT} FROM sessions ORDER BY updated_at_ms DESC"
                ))?;
                let rows = stmt.query_map([], parse_session_row)?;
                for r in rows {
                    list.push(r?);
                }
            }
            Ok(list)
        })
        .await
    }

    // ==================== Turns & Rewind ====================

    /// 存下新的一轮，排在最后。提交时间会和同一个任务里别的轮次错开，返回存下的样子
    pub async fn insert_turn(&self, mut turn: Turn) -> Result<Turn> {
        self.run_blocking(move |conn| {
            insert_turn_row(conn, &mut turn)?;
            Ok(turn)
        })
        .await
    }

    /// 新的一轮是打断纠偏。`ahead` 时排到普通的前面，返回往后挪了的那些轮次和它们的内容；
    /// 不然就排在最后，之后再有纠偏时才跟着一起往前。
    ///
    /// 上一次纠偏还没轮到的话（正在执行的那一轮停下来要一会儿），排在它后面：后说的要后做，才算数。
    /// 对话的先后、回退到哪里都看提交时间，所以挪的是时间：新的是现在，还在排队的依次排在它后面
    pub async fn insert_interruption(&self, mut turn: Turn, ahead: bool) -> Result<(Turn, Vec<Turn>, Vec<TimelineItem>)> {
        self.run_blocking(move |conn| {
            let tx = conn.transaction()?;
            let queued: Vec<TurnId> = tx
                .prepare("SELECT id FROM turns WHERE session_id = ?1 AND status_json = ?2 AND NOT interrupts AND ?3
                          ORDER BY created_at_ms, rowid")?
                .query_map(
                    params![turn.session_id.as_str(), serde_json::to_string(&TurnStatus::Queued)?, ahead],
                    |row| row.get(0).map(TurnId),
                )?
                .collect::<rusqlite::Result<_>>()?;
            insert_turn_row(&tx, &mut turn)?;
            tx.execute("UPDATE turns SET interrupts = 1 WHERE id = ?1", params![turn.id.as_str()])?;
            let (mut turns, mut items) = (Vec::new(), Vec::new());
            for (id, at) in queued.iter().zip(turn.created_at_ms + 1..) {
                tx.execute("UPDATE turns SET created_at_ms = ?1 WHERE id = ?2", params![at, id.as_str()])?;
                tx.execute("UPDATE timeline_items SET created_at_ms = ?1 WHERE turn_id = ?2", params![at, id.as_str()])?;
                turns.extend(query_turn_by_id(&tx, id)?);
                let mut stmt = tx.prepare(
                    "SELECT id, session_id, turn_id, payload_json, created_at_ms
                     FROM timeline_items WHERE turn_id = ?1 ORDER BY rowid",
                )?;
                for item in stmt.query_map(params![id.as_str()], parse_item_row)? {
                    items.push(item?);
                }
            }
            tx.commit()?;
            Ok((turn, turns, items))
        })
        .await
    }

    /// 这些任务的全部轮次
    pub async fn turns_of(&self, sessions: Vec<SessionId>) -> Result<Vec<Turn>> {
        self.run_blocking(move |conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {TURN_COLS} FROM turns WHERE session_id = ?1 ORDER BY created_at_ms"))?;
            let mut turns = Vec::new();
            for id in sessions {
                for turn in stmt.query_map(params![id.as_str()], parse_turn_row)? {
                    turns.push(turn?);
                }
            }
            Ok(turns)
        })
        .await
    }

    /// 在这一轮之前最近执行过的一轮有没有存下检查点。之前没有执行过时返回 `None`
    pub async fn had_checkpoint_before(&self, turn: &Turn) -> Result<Option<bool>> {
        let (session_id, created_at_ms) = (turn.session_id.clone(), turn.created_at_ms);
        self.run_blocking(move |conn| {
            conn.query_row(
                "SELECT checkpoint_ref IS NOT NULL FROM turns
                 WHERE session_id = ?1 AND created_at_ms < ?2 AND started_at_ms IS NOT NULL
                 ORDER BY created_at_ms DESC LIMIT 1",
                params![session_id.as_str(), created_at_ms],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    pub async fn get_turn(&self, turn_id: TurnId) -> Result<Option<Turn>> {
        self.run_blocking(move |conn| {
            query_turn_by_id(conn, &turn_id)
        })
        .await
    }

    /// 接下来该执行哪一轮。队列停住时没有
    pub async fn next_queued_turn(&self, session_id: SessionId) -> Result<Option<Turn>> {
        let queued_json = serde_json::to_string(&TurnStatus::Queued)?;
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {TURN_COLS}
                 FROM turns
                 WHERE session_id = ?1 AND status_json = ?2
                   AND NOT (SELECT queue_held FROM sessions WHERE sessions.id = ?1)
                 ORDER BY created_at_ms ASC
                 LIMIT 1"
            ))?;
            stmt.query_row(params![session_id.as_str(), queued_json], parse_turn_row)
                .optional()
                .map_err(Into::into)
        })
        .await
    }

    pub async fn update_turn_status(
        &self,
        turn_id: TurnId,
        status: TurnStatus,
        finished_at_ms: Option<i64>,
    ) -> Result<Option<Turn>> {
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE turns SET status_json = ?1, finished_at_ms = ?2 WHERE id = ?3",
                params![
                    serde_json::to_string(&status)?,
                    finished_at_ms,
                    turn_id.as_str()
                ],
            )?;
            query_turn_by_id(conn, &turn_id)
        })
        .await
    }

    /// 排队中的一轮改成 `status`；它已经不在排队了就什么都不做，返回 `None`。
    ///
    /// 轮到它执行和用户取消它可能同时发生，都走这里，就只有一边能成。
    /// 队列停住时、或者刚有别的排到了它前面时，它不能开始执行，也返回 `None`；取消不受影响
    pub async fn leave_queue(
        &self,
        turn_id: TurnId,
        status: TurnStatus,
        finished_at_ms: Option<i64>,
    ) -> Result<Option<Turn>> {
        self.run_blocking(move |conn| {
            let changed = conn.execute(
                "UPDATE turns SET status_json = ?1, finished_at_ms = ?2 WHERE id = ?3 AND status_json = ?4
                   AND (?5 OR NOT (SELECT queue_held FROM sessions WHERE sessions.id = turns.session_id)
                          AND NOT EXISTS (SELECT 1 FROM turns AS ahead
                                          WHERE ahead.session_id = turns.session_id AND ahead.status_json = ?4
                                            AND ahead.created_at_ms < turns.created_at_ms))",
                params![
                    serde_json::to_string(&status)?,
                    finished_at_ms,
                    turn_id.as_str(),
                    serde_json::to_string(&TurnStatus::Queued)?,
                    status != TurnStatus::Running
                ],
            )?;
            if changed == 0 { Ok(None) } else { query_turn_by_id(conn, &turn_id) }
        })
        .await
    }

    /// 把还在排队的一轮连同它的内容一起删掉。它已经不在排队了就什么都不做，返回 `false`
    pub async fn remove_queued_turn(&self, session_id: SessionId, turn_id: TurnId) -> Result<bool> {
        self.run_blocking(move |conn| {
            let removed = conn.execute(
                "DELETE FROM turns WHERE id = ?1 AND session_id = ?2 AND status_json = ?3",
                params![
                    turn_id.as_str(),
                    session_id.as_str(),
                    serde_json::to_string(&TurnStatus::Queued)?
                ],
            )?;
            Ok(removed > 0)
        })
        .await
    }

    /// 一轮真正开始时，记下回退要用的东西：开始的时间、工作区的检查点，和 Agent 此刻在哪个会话里。
    ///
    /// 提交时记的会话可能已经过时：排队期间，前一轮可能才刚建好会话，或者用 `/clear` 换了一个。
    pub async fn update_turn_start(
        &self,
        turn_id: TurnId,
        checkpoint_ref: Option<String>,
        provider_session_id: Option<String>,
    ) -> Result<()> {
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE turns SET checkpoint_ref = ?1, provider_session_id = ?2, started_at_ms = ?3
                 WHERE id = ?4",
                params![checkpoint_ref, provider_session_id, now_ms(), turn_id.as_str()],
            )?;
            Ok(())
        })
        .await
    }

    /// 从 `turn` 起（含它）第一个真正开始执行的轮次是在什么情形下开始的。
    /// 排队时就被取消的不算；一个都没执行过时返回 `None`
    pub async fn first_start_from(&self, turn: &Turn) -> Result<Option<TurnStart>> {
        let (session_id, created_at_ms) = (turn.session_id.clone(), turn.created_at_ms);
        self.run_blocking(move |conn| {
            conn.query_row(
                "SELECT started_at_ms, checkpoint_ref, provider_session_id FROM turns
                 WHERE session_id = ?1 AND created_at_ms >= ?2 AND started_at_ms IS NOT NULL
                 ORDER BY started_at_ms LIMIT 1",
                params![session_id.as_str(), created_at_ms],
                |row| {
                    Ok(TurnStart {
                        at_ms: row.get(0)?,
                        checkpoint_ref: row.get(1)?,
                        provider_session_id: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    /// 记下这一轮改动了哪些文件
    pub async fn update_turn_changes(&self, turn_id: TurnId, changes: Option<TurnChanges>) -> Result<()> {
        self.run_blocking(move |conn| {
            let changes = changes.map(|changes| serde_json::to_string(&changes)).transpose()?;
            conn.execute(
                "UPDATE turns SET changes_json = ?1 WHERE id = ?2",
                params![changes, turn_id.as_str()],
            )?;
            Ok(())
        })
        .await
    }

    /// 上一个 daemon 退出时没做完的轮次，不会再有谁来推进它们，这里统一收尾。返回要通知客户端的变化。
    ///
    /// 排队的消息只标记为没有执行，不替用户接着跑：离上次可能已经过了很久，
    /// 前一轮又没做完，这时自己动手改文件会让人意外。
    pub async fn close_unfinished(&self) -> Result<Vec<ServerEvent>> {
        self.run_blocking(|conn| {
            let tx = conn.transaction()?;
            let mut events = Vec::new();

            let unfinished = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {TURN_COLS} FROM turns WHERE status_json IN (?1, ?2, ?3)
                     ORDER BY created_at_ms, rowid"
                ))?;
                let statuses = params![
                    serde_json::to_string(&TurnStatus::Queued)?,
                    serde_json::to_string(&TurnStatus::Running)?,
                    serde_json::to_string(&TurnStatus::WaitingApproval)?
                ];
                let rows = stmt.query_map(statuses, parse_turn_row)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for mut turn in unfinished {
                // 领走之后、存检查点的时候就退出的，Agent 也没见过它
                let started = tx.query_row(
                    "SELECT started_at_ms IS NOT NULL FROM turns WHERE id = ?1",
                    params![turn.id.as_str()],
                    |row| row.get::<_, bool>(0),
                )?;
                let message = if !started {
                    turn.status = TurnStatus::Cancelled;
                    NEVER_STARTED
                } else {
                    let (last_seen_ms, items) = recover_items(&tx, &turn)?;
                    events.extend(items.into_iter().map(|item| ServerEvent::TimelineItemUpdated { item }));
                    turn.status = TurnStatus::Failed;
                    // 退出的确切时间没人记下，以这一轮最后一次有动静为准，不能算到现在
                    turn.finished_at_ms = Some(last_seen_ms);
                    INTERRUPTED
                };
                tx.execute(
                    "UPDATE turns SET status_json = ?1, finished_at_ms = ?2 WHERE id = ?3",
                    params![serde_json::to_string(&turn.status)?, turn.finished_at_ms, turn.id.as_str()],
                )?;
                let item = TimelineItem {
                    id: ItemId::new(),
                    session_id: turn.session_id.clone(),
                    turn_id: turn.id.clone(),
                    payload: TimelineItemPayload::SystemNotice {
                        level: "error".into(),
                        message: message.into(),
                    },
                    created_at_ms: now_ms(),
                };
                insert_item_row(&tx, &item)?;
                events.push(ServerEvent::TimelineItemAdded { item });
                events.push(ServerEvent::TurnUpdated { turn });
            }

            let idle = serde_json::to_string(&SessionStatus::Idle)?;
            let busy = params![
                serde_json::to_string(&SessionStatus::Running)?,
                serde_json::to_string(&SessionStatus::WaitingApproval)?
            ];
            // 后台的命令也没有人管着了；排队的都收尾了，没有什么要停住的
            let stuck = tx
                .prepare(
                    "SELECT id FROM sessions
                     WHERE status_json IN (?1, ?2) OR background_json IS NOT NULL OR queue_held",
                )?
                .query_map(busy, |row| row.get(0).map(SessionId))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in stuck {
                // 不更新活动时间：任务没有新进展，不该在列表里跳到最前面
                tx.execute(
                    "UPDATE sessions SET status_json = ?1, background_json = NULL, queue_held = 0 WHERE id = ?2",
                    params![idle, id.as_str()],
                )?;
                if let Some(session) = query_session_by_id(&tx, &id)? {
                    events.push(ServerEvent::SessionUpdated { session });
                }
            }

            tx.commit()?;
            Ok(events)
        })
        .await
    }

    /// Rewind 时删除目标 Turn 及之后的轮次（级联删除对应的 timeline_items），
    /// 之后 Agent 从 `provider_session_id` 这个会话继续。
    ///
    /// 删掉的里面批准过方案的话，回到「计划」模式：是那次批准换走的，不换回来，重新发一遍就直接动手了
    pub async fn rewind_session_to_turn(
        &self,
        session_id: SessionId,
        target_turn: Turn,
        provider_session_id: Option<String>,
    ) -> Result<Option<Session>> {
        let ts = now_ms();
        self.run_blocking(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE sessions SET access_mode_json = ?1 WHERE id = ?2 AND EXISTS (
                     SELECT 1 FROM timeline_items i JOIN turns t ON t.id = i.turn_id
                     WHERE t.session_id = ?2 AND t.created_at_ms >= ?3
                       AND json_extract(i.payload_json, '$.plan.choose_mode') = 1
                       AND json_extract(i.payload_json, '$.decision') IN ('allow_once', 'allow_session'))",
                params![serde_json::to_string("plan")?, session_id.as_str(), target_turn.created_at_ms],
            )?;
            tx.execute(
                "DELETE FROM turns WHERE session_id = ?1 AND created_at_ms >= ?2",
                params![session_id.as_str(), target_turn.created_at_ms],
            )?;
            tx.execute(
                // 换了 Agent 会话，现在的占用就不作数了，等它下次调用模型再说
                "UPDATE sessions SET provider_session_id = ?1, status_json = ?2, updated_at_ms = ?3,
                     context_tokens = CASE WHEN provider_session_id IS ?1 THEN context_tokens END
                 WHERE id = ?4",
                params![
                    provider_session_id,
                    serde_json::to_string(&SessionStatus::Idle)?,
                    ts,
                    session_id.as_str()
                ],
            )?;
            tx.commit()?;
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    // ==================== Timeline Items ====================

    pub async fn insert_timeline_item(&self, item: TimelineItem) -> Result<TimelineItem> {
        let it = item.clone();
        self.run_blocking(move |conn| {
            insert_item_row(conn, &it)?;
            Ok(it)
        })
        .await
    }

    pub async fn update_timeline_payload(
        &self,
        item_id: ItemId,
        payload: TimelineItemPayload,
    ) -> Result<()> {
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE timeline_items SET payload_json = ?1 WHERE id = ?2",
                params![serde_json::to_string(&payload)?, item_id.as_str()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_session_timeline(
        &self,
        session_id: SessionId,
    ) -> Result<(Vec<Turn>, Vec<TimelineItem>)> {
        self.run_blocking(move |conn| {
            let mut t_stmt = conn.prepare(&format!(
                "SELECT {TURN_COLS} FROM turns WHERE session_id = ?1 ORDER BY created_at_ms ASC"
            ))?;
            let turns = t_stmt
                .query_map(params![session_id.as_str()], parse_turn_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut i_stmt = conn.prepare(
                "SELECT id, session_id, turn_id, payload_json, created_at_ms
                 FROM timeline_items WHERE session_id = ?1 ORDER BY created_at_ms ASC",
            )?;
            let items = i_stmt
                .query_map(params![session_id.as_str()], parse_item_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            Ok((turns, items))
        })
        .await
    }
}

// ==================== Helpers ====================

fn ensure_column(conn: &Connection, table: &str, column: &str, col_type: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !cols.iter().any(|c| c == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {col_type}"),
            [],
        )?;
    }
    Ok(())
}

/// 旧版里每个任务都得属于一个项目。SQLite 去不掉一列的 NOT NULL，只能建一张新表，
/// 把任务搬过去再换上。以后新加的列要写在这一步后面，写在前面的会在搬的时候丢掉
fn ensure_nullable_project_id(conn: &Connection) -> Result<()> {
    let required: bool = conn.query_row(
        "SELECT \"notnull\" FROM pragma_table_info('sessions') WHERE name = 'project_id'",
        [],
        |row| row.get(0),
    )?;
    if !required {
        return Ok(());
    }
    // 外键开着的话，删掉旧表会连带删掉所有对话。它在事务里关不掉，所以要先关
    conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    // 中途退出就当什么都没发生，下次打开再来
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE sessions_new (
             id TEXT PRIMARY KEY,
             project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
             title TEXT NOT NULL,
             provider_json TEXT NOT NULL,
             model TEXT NOT NULL,
             reasoning_effort TEXT NOT NULL DEFAULT '',
             access_mode_json TEXT NOT NULL,
             worktree_path TEXT,
             provider_session_id TEXT,
             status_json TEXT NOT NULL,
             created_at_ms INTEGER NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             context_tokens INTEGER,
             context_window INTEGER,
             background_json TEXT,
             queue_held INTEGER NOT NULL DEFAULT 0,
             worktree_subdir TEXT
         );
         -- 更早的版本里没有推理强度，后来补上的那一列可以是空的
         INSERT INTO sessions_new
             SELECT id, project_id, title, provider_json, model, COALESCE(reasoning_effort, ''),
                 access_mode_json, worktree_path, provider_session_id, status_json, created_at_ms,
                 updated_at_ms, context_tokens, context_window, background_json, queue_held, worktree_subdir
             FROM sessions ORDER BY rowid;
         DROP TABLE sessions;
         ALTER TABLE sessions_new RENAME TO sessions;",
    )?;
    tx.commit()?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    Ok(())
}

fn query_session_by_id(conn: &Connection, session_id: &SessionId) -> Result<Option<Session>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SESSION_SELECT} FROM sessions WHERE id = ?1"
    ))?;
    stmt.query_row(params![session_id.as_str()], parse_session_row)
        .optional()
        .map_err(Into::into)
}

fn query_turn_by_id(conn: &Connection, turn_id: &TurnId) -> Result<Option<Turn>> {
    let mut stmt = conn.prepare(&format!("SELECT {TURN_COLS} FROM turns WHERE id = ?1"))?;
    stmt.query_row(params![turn_id.as_str()], parse_turn_row)
        .optional()
        .map_err(Into::into)
}

/// 存下一轮。对话的先后只看提交时间，所以不能和同一个任务里别的轮次相同
fn insert_turn_row(conn: &Connection, t: &mut Turn) -> Result<()> {
    let last: Option<i64> = conn.query_row(
        "SELECT MAX(created_at_ms) FROM turns WHERE session_id = ?1",
        params![t.session_id.as_str()],
        |row| row.get(0),
    )?;
    if let Some(last) = last {
        t.created_at_ms = t.created_at_ms.max(last + 1);
    }
    conn.execute(
        &format!(
            "INSERT INTO turns ({TURN_COLS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
        ),
        params![
            t.id.as_str(),
            t.session_id.as_str(),
            t.user_prompt,
            t.checkpoint_ref,
            t.provider_session_id,
            serde_json::to_string(&t.status)?,
            t.created_at_ms,
            t.finished_at_ms,
            serde_json::to_string(&t.attachments)?,
            t.changes.as_ref().map(serde_json::to_string).transpose()?,
            t.started_at_ms
        ],
    )?;
    Ok(())
}

fn insert_item_row(conn: &Connection, item: &TimelineItem) -> Result<()> {
    conn.execute(
        "INSERT INTO timeline_items (id, session_id, turn_id, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            item.id.as_str(),
            item.session_id.as_str(),
            item.turn_id.as_str(),
            serde_json::to_string(&item.payload)?,
            item.created_at_ms
        ],
    )?;
    Ok(())
}

/// 正文和思考要等一段输出完才整段落盘，中途退出时库里只有开头。
/// 已经输出的部分在事件日志里都有，从那里补回来。说着「正在重试」的提示也收尾。
/// 返回这一轮最后一次有动静的时间，以及改过的条目。
fn recover_items(conn: &Connection, turn: &Turn) -> Result<(i64, Vec<TimelineItem>)> {
    let mut open = conn
        .prepare(
            "SELECT id, session_id, turn_id, payload_json, created_at_ms
             FROM timeline_items WHERE turn_id = ?1 ORDER BY created_at_ms, rowid",
        )?
        .query_map(params![turn.id.as_str()], parse_item_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    open.retain_mut(|item| {
        crate::adapters::is_open_text(&item.payload)
            || crate::adapters::settle_left_over_retry(&mut item.payload)
    });

    let mut last_seen_ms = turn.created_at_ms;
    let mut stmt = conn.prepare(
        "SELECT timestamp_ms, event_json FROM event_log WHERE instr(event_json, ?1) > 0 ORDER BY seq",
    )?;
    let mut rows = stmt.query(params![turn.id.as_str()])?;
    while let Some(row) = rows.next()? {
        last_seen_ms = row.get(0)?;
        let raw: String = row.get(1)?;
        let Ok(ServerEvent::TimelineItemDelta { item_id, field, delta, .. }) = serde_json::from_str(&raw)
        else {
            continue;
        };
        let Some(item) = open.iter_mut().find(|item| item.id == item_id) else {
            continue;
        };
        match (&mut item.payload, field) {
            (TimelineItemPayload::Thinking { text, .. }, DeltaField::ThinkingText)
            | (TimelineItemPayload::AssistantText { text, .. }, DeltaField::AssistantText) => {
                text.push_str(&delta)
            }
            _ => {}
        }
    }

    for item in &mut open {
        match &mut item.payload {
            TimelineItemPayload::Thinking { is_streaming, duration_ms, .. } => {
                *is_streaming = false;
                *duration_ms = Some(last_seen_ms - item.created_at_ms);
            }
            TimelineItemPayload::AssistantText { is_streaming, .. } => *is_streaming = false,
            _ => {}
        }
        conn.execute(
            "UPDATE timeline_items SET payload_json = ?1 WHERE id = ?2",
            params![serde_json::to_string(&item.payload)?, item.id.as_str()],
        )?;
    }
    Ok((last_seen_ms, open))
}

fn from_json_col<T: serde::de::DeserializeOwned>(idx: usize, raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let provider_id: ProviderId = from_json_col(3, row.get(3)?)?;
    let access_mode: String = from_json_col(6, row.get(6)?)?;
    // 旧库里存的是固定三档枚举，这里换算成各 Provider 的原生模式
    let access_mode = crate::adapters::migrate_legacy_access_mode(&provider_id, access_mode);
    let status: SessionStatus = from_json_col(9, row.get(9)?)?;
    // 没有显式标题的任务，以第一个问题作为标题（回退到第一轮之前时自动恢复为空）
    let mut title: String = row.get(2)?;
    if title.trim().is_empty() {
        title = row
            .get::<_, Option<String>>(14)?
            .map(|prompt| agent_protocol::title_from_prompt(&prompt))
            .unwrap_or_default();
    }
    Ok(Session {
        id: SessionId(row.get(0)?),
        project_id: row.get::<_, Option<String>>(1)?.map(ProjectId),
        title,
        provider_id,
        model: row.get(4)?,
        reasoning_effort: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        access_mode,
        worktree_path: row.get(7)?,
        provider_session_id: row.get(8)?,
        status,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
        context_usage: match row.get::<_, Option<i64>>(12)? {
            Some(tokens) => Some(ContextUsage {
                tokens: tokens.max(0) as u64,
                window: row.get::<_, Option<i64>>(13)?.map(|window| window.max(0) as u64),
            }),
            None => None,
        },
        background: match row.get::<_, Option<String>>(15)? {
            Some(raw) => from_json_col(15, raw)?,
            None => Vec::new(),
        },
        queue_held: row.get(16)?,
        worktree_subdir: row.get(17)?,
    })
}

fn parse_item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TimelineItem> {
    Ok(TimelineItem {
        id: ItemId(row.get(0)?),
        session_id: SessionId(row.get(1)?),
        turn_id: TurnId(row.get(2)?),
        payload: from_json_col(3, row.get(3)?)?,
        created_at_ms: row.get(4)?,
    })
}

fn parse_turn_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
    let status: TurnStatus = from_json_col(5, row.get(5)?)?;
    // 旧库迁移过来的行该列为 NULL
    let attachments = match row.get::<_, Option<String>>(8)? {
        Some(raw) => from_json_col(8, raw)?,
        None => Vec::new(),
    };
    let changes = row
        .get::<_, Option<String>>(9)?
        .map(|raw| from_json_col(9, raw))
        .transpose()?;
    Ok(Turn {
        id: TurnId(row.get(0)?),
        session_id: SessionId(row.get(1)?),
        user_prompt: row.get(2)?,
        attachments,
        checkpoint_ref: row.get(3)?,
        provider_session_id: row.get(4)?,
        status,
        created_at_ms: row.get(6)?,
        started_at_ms: row.get(10)?,
        finished_at_ms: row.get(7)?,
        changes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (Database, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("orch-db-{}.db", SessionId::new().as_str()));
        (Database::open(&path).unwrap(), path)
    }

    fn session(project_id: &ProjectId, title: &str) -> Session {
        Session {
            id: SessionId::new(),
            project_id: Some(project_id.clone()),
            title: title.into(),
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            worktree_path: None,
            worktree_subdir: None,
            provider_session_id: None,
            status: SessionStatus::Idle,
            created_at_ms: 1,
            updated_at_ms: 1,
            context_usage: None,
            background: Vec::new(),
            queue_held: false,
        }
    }

    fn turn(session_id: &SessionId, prompt: &str, created_at_ms: i64) -> Turn {
        Turn {
            id: TurnId::new(),
            session_id: session_id.clone(),
            user_prompt: prompt.into(),
            attachments: Vec::new(),
            checkpoint_ref: None,
            provider_session_id: None,
            status: TurnStatus::Queued,
            created_at_ms,
            started_at_ms: None,
            finished_at_ms: None,
            changes: None,
        }
    }

    #[tokio::test]
    async fn untitled_sessions_are_titled_by_their_first_question() {
        let (db, path) = temp_db();
        let project = db
            .insert_project(Project {
                id: ProjectId::new(),
                name: "p".into(),
                root_path: "/tmp/p".into(),
                created_at_ms: 1,
            })
            .await
            .unwrap();

        let untitled = db.insert_session(session(&project.id, "")).await.unwrap();
        let named = db.insert_session(session(&project.id, "手动起的名字")).await.unwrap();
        let title_of = |id: &SessionId| {
            let (db, id) = (db.clone(), id.clone());
            async move { db.get_session(id).await.unwrap().unwrap().title }
        };

        // 还没提问：没有标题
        assert_eq!(title_of(&untitled.id).await, "");

        // 只带图片、没有文字的一轮不算问题；第一条有文字的才是标题，后面的不会改掉它
        db.insert_turn(turn(&untitled.id, "", 10)).await.unwrap();
        let first = db
            .insert_turn(turn(&untitled.id, "深圳今天天气\n适合出游吗？", 20))
            .await
            .unwrap();
        db.insert_turn(turn(&untitled.id, "那明天呢", 30)).await.unwrap();
        db.insert_turn(turn(&named.id, "随便问问", 20)).await.unwrap();
        assert_eq!(title_of(&untitled.id).await, "深圳今天天气 适合出游吗？");
        assert_eq!(title_of(&named.id).await, "手动起的名字");

        let listed = db.list_sessions(Some(project.id.clone())).await.unwrap();
        let listed_title = |id: &SessionId| {
            listed.iter().find(|s| &s.id == id).unwrap().title.clone()
        };
        assert_eq!(listed_title(&untitled.id), "深圳今天天气 适合出游吗？");
        assert_eq!(listed_title(&named.id), "手动起的名字");

        // 回退到第一个问题之前：标题跟着消失，等待新的第一个问题
        db.rewind_session_to_turn(untitled.id.clone(), first.clone(), None)
            .await
            .unwrap();
        assert_eq!(title_of(&untitled.id).await, "");

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn context_usage_is_merged_and_forgotten_when_it_no_longer_applies() {
        let (db, path) = temp_db();
        let project = Project {
            id: ProjectId::new(),
            name: "p".into(),
            root_path: "/tmp/p".into(),
            created_at_ms: 1,
        };
        db.insert_project(project.clone()).await.unwrap();
        let known = db.insert_session(session(&project.id, "旧任务")).await.unwrap();
        let sess = db.insert_session(session(&project.id, "新任务")).await.unwrap();
        let other_agent = Session { provider_id: ProviderId::Codex, ..session(&project.id, "别的 Agent") };
        db.insert_session(other_agent.clone()).await.unwrap();
        assert_eq!(sess.context_usage, None);
        let usage = |tokens, window| Some(ContextUsage { tokens, window });
        let report = |id: &SessionId, tokens, window| {
            let (db, id) = (db.clone(), id.clone());
            async move { db.update_session_context(id, tokens, window).await.unwrap() }
        };

        // 两项分开报告，后来的不会冲掉先来的；没有变化就不用通知界面
        assert_eq!(report(&known.id, Some(5000), None).await.unwrap().context_usage, usage(5000, None));
        let updated = report(&known.id, None, Some(1_000_000)).await.unwrap();
        assert_eq!(updated.context_usage, usage(5000, Some(1_000_000)));
        assert_eq!(updated.updated_at_ms, known.updated_at_ms);
        assert!(report(&known.id, Some(5000), Some(1_000_000)).await.is_none());

        // 同一个 Agent 的同一个模型，窗口大小是一样的
        assert_eq!(report(&sess.id, Some(100), None).await.unwrap().context_usage, usage(100, Some(1_000_000)));
        assert_eq!(report(&other_agent.id, Some(100), None).await.unwrap().context_usage, usage(100, None));

        // 换成没见过的模型：占用不变，窗口大小要重新认；换回来又知道了
        let switch = |model: &str| db.update_session_config(sess.id.clone(), Some(model.into()), None, None);
        assert_eq!(switch("haiku").await.unwrap().unwrap().context_usage, usage(100, None));
        assert_eq!(switch("opus").await.unwrap().unwrap().context_usage, usage(100, Some(1_000_000)));

        // 回退后还是同一个 Agent 会话，占用没变；换了会话就不知道了
        db.update_session_provider_session_id(sess.id.clone(), "s2".into()).await.unwrap();
        let rewind = |to: Option<&str>| {
            db.rewind_session_to_turn(sess.id.clone(), turn(&sess.id, "问题", 10), to.map(str::to_string))
        };
        let rewound = rewind(Some("s2")).await.unwrap().unwrap();
        assert_eq!(rewound.context_usage, usage(100, Some(1_000_000)));
        let rewound = rewind(Some("s3")).await.unwrap().unwrap();
        assert_eq!((rewound.provider_session_id.as_deref(), rewound.context_usage), (Some("s3"), None));

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn turns_from_an_older_version_get_an_estimated_start() {
        let (db, path) = temp_db();
        let project = Project { id: ProjectId::new(), name: "p".into(), root_path: "/tmp/p".into(), created_at_ms: 1 };
        let project = db.insert_project(project).await.unwrap();
        let sess = db.insert_session(session(&project.id, "")).await.unwrap();
        // 依次是：做完的、排队等它做完才开始的、daemon 退出时还在排队的、执行到一半停下的、
        // 旧版退出时正在执行的、等它的时候就被用户取消的、刚要开始后台就退出了的
        let turns = [
            (10, TurnStatus::Completed, Some(50)),
            (20, TurnStatus::Failed, Some(70)),
            (30, TurnStatus::Cancelled, None),
            (80, TurnStatus::Cancelled, Some(85)),
            (90, TurnStatus::Running, None),
            (95, TurnStatus::Cancelled, Some(97)),
            (99, TurnStatus::Running, None),
        ]
        .map(|(created_at_ms, status, finished_at_ms)| Turn {
            status,
            finished_at_ms,
            provider_session_id: Some(format!("s{created_at_ms}")),
            ..turn(&sess.id, "问题", created_at_ms)
        });
        for turn in &turns {
            db.insert_turn(turn.clone()).await.unwrap();
        }
        // 每一条都有用户的消息；执行到一半的还有 Agent 说的话
        for turn in turns.iter().chain([&turns[3], &turns[4]]) {
            let item = TimelineItem {
                id: ItemId::new(),
                session_id: sess.id.clone(),
                turn_id: turn.id.clone(),
                payload: TimelineItemPayload::UserMessage { text: "问题".into(), attachments: vec![] },
                created_at_ms: turn.created_at_ms,
            };
            db.insert_timeline_item(item).await.unwrap();
        }

        // 旧版的表里没有这一列；也可能新版已经加上了，之后又用旧版跑了几轮
        let mut db = db;
        for older in [
            "ALTER TABLE turns DROP COLUMN started_at_ms",
            "UPDATE turns SET started_at_ms = NULL",
        ] {
            db.run_blocking(move |conn| Ok(conn.execute(older, [])?)).await.unwrap();
            drop(db);
            db = Database::open(&path).unwrap();
            let mut starts = Vec::new();
            for turn in &turns {
                let start = db.first_start_from(turn).await.unwrap();
                starts.push(start.map(|start| (start.at_ms, start.provider_session_id.unwrap())));
            }
            let start = |at_ms, session: &str| Some((at_ms, session.to_string()));
            // 从没执行过的不算，看它后面的
            let expected = [
                start(10, "s10"), start(50, "s20"), start(80, "s80"), start(80, "s80"), start(90, "s90"), None, None,
            ];
            assert_eq!(starts, expected, "{older}");
        }
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn renaming_overrides_the_first_question_until_the_name_is_cleared() {
        let (db, path) = temp_db();
        let project = db
            .insert_project(Project {
                id: ProjectId::new(),
                name: "p".into(),
                root_path: "/tmp/p".into(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let sess = db.insert_session(session(&project.id, "")).await.unwrap();
        db.insert_turn(turn(&sess.id, "第一个问题", 10)).await.unwrap();

        let renamed = db
            .rename_session(sess.id.clone(), "我起的名字".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(renamed.title, "我起的名字");
        // 改名不改变任务在列表里的位置
        assert_eq!(renamed.updated_at_ms, sess.updated_at_ms);

        let cleared = db
            .rename_session(sess.id.clone(), String::new())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleared.title, "第一个问题");

        assert!(db
            .rename_session(SessionId::new(), "x".into())
            .await
            .unwrap()
            .is_none());

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn deleting_a_session_removes_its_history_and_nothing_else() {
        let (db, path) = temp_db();
        let project = db
            .insert_project(Project {
                id: ProjectId::new(),
                name: "p".into(),
                root_path: "/tmp/p".into(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let doomed = db.insert_session(session(&project.id, "")).await.unwrap();
        let kept = db.insert_session(session(&project.id, "")).await.unwrap();
        let doomed_turn = db.insert_turn(turn(&doomed.id, "要删的", 10)).await.unwrap();
        let kept_turn = db.insert_turn(turn(&kept.id, "要留的", 10)).await.unwrap();
        for t in [&doomed_turn, &kept_turn] {
            db.insert_timeline_item(TimelineItem {
                id: ItemId::new(),
                session_id: t.session_id.clone(),
                turn_id: t.id.clone(),
                payload: TimelineItemPayload::UserMessage {
                    text: t.user_prompt.clone(),
                    attachments: Vec::new(),
                },
                created_at_ms: 10,
            })
            .await
            .unwrap();
        }

        assert!(db.delete_session(doomed.id.clone()).await.unwrap());
        assert!(db.get_session(doomed.id.clone()).await.unwrap().is_none());
        assert!(db.get_turn(doomed_turn.id.clone()).await.unwrap().is_none());
        let (turns, items) = db.get_session_timeline(doomed.id.clone()).await.unwrap();
        assert!(turns.is_empty() && items.is_empty());

        // 同项目的其他任务、项目本身都不受影响
        let (turns, items) = db.get_session_timeline(kept.id.clone()).await.unwrap();
        assert_eq!((turns.len(), items.len()), (1, 1));
        assert!(db.get_project(project.id.clone()).await.unwrap().is_some());
        // 再删一次：已经不存在
        assert!(!db.delete_session(doomed.id.clone()).await.unwrap());

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn old_events_go_but_what_is_still_needed_stays() {
        let (db, path) = temp_db();
        let project =
            Project { id: ProjectId::new(), name: "p".into(), root_path: "/tmp/p".into(), created_at_ms: 1 };
        let project = db.insert_project(project).await.unwrap();
        let running = db.insert_session(session(&project.id, "")).await.unwrap();
        let gone = db.insert_session(session(&project.id, "")).await.unwrap();
        let half_done = Turn { status: TurnStatus::Running, ..turn(&running.id, "没做完", 500) };
        let half_done = db.insert_turn(half_done).await.unwrap();

        // 第 n 条发生在第 n 毫秒；最后一条是要移除的那个任务的
        let event = |session: &Session| {
            serde_json::to_string(&ServerEvent::SessionUpdated { session: session.clone() }).unwrap()
        };
        let (json, last) = (event(&running), event(&gone));
        let total = 30_000;
        db.run_blocking(move |conn| {
            let tx = conn.transaction()?;
            for n in 1..=total {
                let json = if n == total { &last } else { &json };
                tx.execute("INSERT INTO event_log (event_json, timestamp_ms) VALUES (?1, ?2)", params![json, n])?;
            }
            Ok(tx.commit()?)
        })
        .await
        .unwrap();
        let first = async || {
            let first = |conn: &mut Connection| Ok(conn.query_row("SELECT MIN(seq) FROM event_log", [], |r| r.get::<_, i64>(0))?);
            db.run_blocking(first).await.unwrap()
        };

        // 没做完的那一轮，从它开始的都留着：后台意外退出后要靠它们找回输出到一半的文字
        assert_eq!(db.trim_events().await.unwrap(), 499);
        assert_eq!(first().await, 500);
        db.update_turn_status(half_done.id, TurnStatus::Completed, Some(600)).await.unwrap();
        assert_eq!(db.trim_events().await.unwrap() as i64, total - KEPT_EVENTS as i64 - 499);
        assert_eq!(first().await, total - KEPT_EVENTS as i64 + 1);
        assert_eq!(db.trim_events().await.unwrap(), 0);
        db.shrink().await.unwrap();

        // 任务移除后，事件里也没有它了；编号接着往下，不会退回去让客户端以为换了数据库
        db.forget_events(vec![gone.id.clone()]).await.unwrap();
        assert_eq!(db.replay_events_since(total as u64 - 2, 10).await.unwrap().len(), 1);
        assert_eq!(db.current_seq().await.unwrap(), total as u64);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn nothing_starts_while_something_is_ahead_of_it() {
        let (db, path) = temp_db();
        let project =
            Project { id: ProjectId::new(), name: "p".into(), root_path: "/tmp/p".into(), created_at_ms: 1 };
        let project = db.insert_project(project).await.unwrap();
        let task = db.insert_session(session(&project.id, "")).await.unwrap();
        // 同一毫秒提交的也分得出先后
        let first = db.insert_turn(turn(&task.id, "一", 10)).await.unwrap();
        let second = db.insert_turn(turn(&task.id, "二", 10)).await.unwrap();
        assert!(first.created_at_ms < second.created_at_ms);
        let item = TimelineItem {
            id: ItemId::new(),
            session_id: task.id.clone(),
            turn_id: first.id.clone(),
            payload: TimelineItemPayload::UserMessage { text: "一".into(), attachments: Vec::new() },
            created_at_ms: first.created_at_ms,
        };
        db.insert_timeline_item(item).await.unwrap();

        // 轮到第一条了，正要开始，这时有一条插到了最前面
        let next = db.next_queued_turn(task.id.clone()).await.unwrap().unwrap();
        assert_eq!(next.id, first.id);
        let (urgent, _, _) = db.insert_interruption(turn(&task.id, "急", 5), true).await.unwrap();
        // 紧接着又来一条：在上一条后面，还是在普通的前面
        let (_, moved, items) = db.insert_interruption(turn(&task.id, "更急", 5), true).await.unwrap();
        assert!(db.leave_queue(next.id, TurnStatus::Running, None).await.unwrap().is_none());
        let next = db.next_queued_turn(task.id.clone()).await.unwrap().unwrap();
        assert_eq!(next.id, urgent.id);
        assert!(db.leave_queue(next.id, TurnStatus::Running, None).await.unwrap().is_some());

        // 往后挪了的，连同各自的消息，先后不变
        let order = |turns: &[Turn]| turns.iter().map(|turn| turn.user_prompt.clone()).collect::<Vec<_>>();
        assert_eq!(order(&moved), ["一", "二"]);
        assert_eq!((items.len(), items[0].created_at_ms), (1, moved[0].created_at_ms));
        let (turns, _) = db.get_session_timeline(task.id.clone()).await.unwrap();
        assert_eq!(order(&turns), ["急", "更急", "一", "二"]);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn tasks_survive_the_move_from_a_version_that_required_a_project() {
        let path = std::env::temp_dir().join(format!("orch-db-{}.db", SessionId::new().as_str()));
        // 最早的版本建的表。推理强度是后来补上的一列，可以是空的
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            r#"
            CREATE TABLE projects (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, root_path TEXT NOT NULL UNIQUE, created_at_ms INTEGER NOT NULL);
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                title TEXT NOT NULL, provider_json TEXT NOT NULL, model TEXT NOT NULL, access_mode_json TEXT NOT NULL,
                worktree_path TEXT, provider_session_id TEXT, status_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, reasoning_effort TEXT DEFAULT '');
            CREATE TABLE turns (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                user_prompt TEXT NOT NULL, checkpoint_ref TEXT, status_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL, finished_at_ms INTEGER);
            CREATE TABLE timeline_items (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
                payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
            INSERT INTO projects VALUES ('p', 'p', '/tmp/p', 1);
            INSERT INTO sessions VALUES
                ('a', 'p', '甲', '"claude_code"', 'opus', '"manual"', '/tmp/wt', 's1', '"idle"', 1, 9, 'high'),
                ('b', 'p', '', '"codex"', 'gpt', '"read-only"', NULL, NULL, '"idle"', 2, 8, NULL);
            INSERT INTO turns VALUES
                ('ta', 'a', '问甲', 'ref', '"completed"', 10, 20), ('tb', 'b', '问乙', NULL, '"completed"', 11, 21);
            INSERT INTO timeline_items VALUES
                ('ia', 'a', 'ta', '{"kind":"user_message","text":"问甲","attachments":[]}', 10),
                ('ib', 'b', 'tb', '{"kind":"user_message","text":"问乙","attachments":[]}', 11);
            "#,
        )
        .unwrap();
        drop(old);

        // 只有第一次打开要搬
        for _ in 0..2 {
            let db = Database::open(&path).unwrap();
            let tasks = db.list_sessions(None).await.unwrap();
            let seen: Vec<_> = tasks
                .iter()
                .filter(|task| task.project_id.is_some())
                .map(|task| {
                    let project = task.project_id.as_ref().unwrap().as_str();
                    (task.id.as_str(), project, task.title.as_str(), task.reasoning_effort.as_str(), task.updated_at_ms)
                })
                .collect();
            assert_eq!(seen, [("a", "p", "甲", "high", 9), ("b", "p", "问乙", "", 8)]);
            assert_eq!(tasks.iter().find(|task| task.id.as_str() == "a").unwrap().worktree_path.as_deref(), Some("/tmp/wt"));
            for task in ["a", "b"] {
                let (turns, items) = db.get_session_timeline(SessionId(task.into())).await.unwrap();
                assert_eq!((turns.len(), items.len()), (1, 1), "{task}");
            }
            // 现在可以不属于任何项目了
            let loose = Session { project_id: None, ..session(&ProjectId::new(), "不使用项目") };
            db.insert_session(loose).await.unwrap();
        }

        // 移除时照样连同对话一起删；不属于任何项目的不受影响
        let db = Database::open(&path).unwrap();
        db.delete_session(SessionId("a".into())).await.unwrap();
        assert_eq!(db.turns_of(vec![SessionId("a".into())]).await.unwrap().len(), 0);
        assert!(db.delete_project(ProjectId("p".into())).await.unwrap());
        let left = db.list_sessions(None).await.unwrap();
        assert_eq!(left.iter().map(|task| task.title.as_str()).collect::<Vec<_>>(), ["不使用项目"; 2]);
        let orphans = |conn: &mut Connection| {
            let count = "SELECT (SELECT COUNT(*) FROM turns) + (SELECT COUNT(*) FROM timeline_items)";
            Ok(conn.query_row(count, [], |row| row.get::<_, i64>(0))?)
        };
        assert_eq!(db.run_blocking(orphans).await.unwrap(), 0);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn placeholder_titles_from_older_versions_are_replaced() {
        let (db, path) = temp_db();
        let project = db
            .insert_project(Project {
                id: ProjectId::new(),
                name: "p".into(),
                root_path: "/tmp/p".into(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let old = db
            .insert_session(session(&project.id, "New Agent Task"))
            .await
            .unwrap();
        db.insert_turn(turn(&old.id, "修一下登录页的样式", 10)).await.unwrap();
        drop(db);

        // 重新打开数据库即完成迁移
        let db = Database::open(&path).unwrap();
        let reopened = db.get_session(old.id.clone()).await.unwrap().unwrap();
        assert_eq!(reopened.title, "修一下登录页的样式");

        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn tasks_of_the_removed_mock_agent_stay_listed_and_removable() {
        let (db, path) = temp_db();
        let project = db
            .insert_project(Project {
                id: ProjectId::new(),
                name: "p".into(),
                root_path: "/tmp/p".into(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let old = db.insert_session(session(&project.id, "旧任务")).await.unwrap();
        db.insert_session(session(&project.id, "正常任务")).await.unwrap();
        db.run_blocking({
            let id = old.id.clone();
            move |conn| {
                conn.execute(
                    r#"UPDATE sessions SET provider_json = '"mock"' WHERE id = ?1"#,
                    params![id.as_str()],
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();
        // 不迁移的话，这一条会让整个列表都读不出来
        assert!(db.list_sessions(None).await.is_err());
        drop(db);

        let db = Database::open(&path).unwrap();
        let mut listed: Vec<_> = db
            .list_sessions(None)
            .await
            .unwrap()
            .into_iter()
            .map(|s| (s.title, s.provider_id))
            .collect();
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            listed,
            [
                ("旧任务".to_string(), ProviderId::Custom("mock".into())),
                ("正常任务".to_string(), ProviderId::ClaudeCode),
            ]
        );
        assert!(db.delete_session(old.id).await.unwrap());

        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
