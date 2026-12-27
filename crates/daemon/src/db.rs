use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_protocol::{
    EventEnvelope, ItemId, Project, ProjectId, ProviderId, ServerEvent, Session,
    SessionId, SessionStatus, TimelineItem, TimelineItemPayload, Turn, TurnId, TurnStatus,
};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

const SESSION_COLS: &str = "id, project_id, title, provider_json, model, reasoning_effort, access_mode_json, worktree_path, provider_session_id, status_json, created_at_ms, updated_at_ms";
/// 读取会话时多带一列：第一条带文字的提问，用来给没有显式标题的任务生成标题
const SESSION_SELECT: &str = "id, project_id, title, provider_json, model, reasoning_effort, access_mode_json, worktree_path, provider_session_id, status_json, created_at_ms, updated_at_ms, (SELECT user_prompt FROM turns WHERE turns.session_id = sessions.id AND trim(user_prompt, char(32, 9, 10, 13)) <> '' ORDER BY created_at_ms, turns.rowid LIMIT 1)";
const TURN_COLS: &str = "id, session_id, user_prompt, checkpoint_ref, provider_session_id, status_json, created_at_ms, finished_at_ms, attachments_json";

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db at {}", path.display()))?;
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
                project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                title TEXT NOT NULL,
                provider_json TEXT NOT NULL,
                model TEXT NOT NULL,
                reasoning_effort TEXT NOT NULL DEFAULT '',
                access_mode_json TEXT NOT NULL,
                worktree_path TEXT,
                provider_session_id TEXT,
                status_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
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
                attachments_json TEXT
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
        ensure_column(&conn, "sessions", "reasoning_effort", "TEXT DEFAULT ''")?;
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
            let seq: Option<i64> =
                conn.query_row("SELECT MAX(seq) FROM event_log", [], |r| r.get(0))?;
            Ok(seq.unwrap_or(0) as u64)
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
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
                ),
                params![
                    s.id.as_str(),
                    s.project_id.as_str(),
                    s.title,
                    serde_json::to_string(&s.provider_id)?,
                    s.model,
                    s.reasoning_effort,
                    serde_json::to_string(&s.access_mode)?,
                    s.worktree_path,
                    s.provider_session_id,
                    serde_json::to_string(&s.status)?,
                    s.created_at_ms,
                    s.updated_at_ms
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
                    "UPDATE sessions SET model = ?1, updated_at_ms = ?2 WHERE id = ?3",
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

    pub async fn insert_turn(&self, turn: Turn) -> Result<Turn> {
        let t = turn.clone();
        self.run_blocking(move |conn| {
            conn.execute(
                &format!(
                    "INSERT INTO turns ({TURN_COLS})
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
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
                    serde_json::to_string(&t.attachments)?
                ],
            )?;
            Ok(t)
        })
        .await
    }

    pub async fn get_turn(&self, turn_id: TurnId) -> Result<Option<Turn>> {
        self.run_blocking(move |conn| {
            query_turn_by_id(conn, &turn_id)
        })
        .await
    }

    pub async fn next_queued_turn(&self, session_id: SessionId) -> Result<Option<Turn>> {
        let queued_json = serde_json::to_string(&TurnStatus::Queued)?;
        self.run_blocking(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {TURN_COLS}
                 FROM turns
                 WHERE session_id = ?1 AND status_json = ?2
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

    pub async fn update_turn_checkpoint(
        &self,
        turn_id: TurnId,
        checkpoint_ref: String,
    ) -> Result<()> {
        self.run_blocking(move |conn| {
            conn.execute(
                "UPDATE turns SET checkpoint_ref = ?1 WHERE id = ?2",
                params![checkpoint_ref, turn_id.as_str()],
            )?;
            Ok(())
        })
        .await
    }

    /// Rewind 时删除目标 Turn 及之后的轮次（级联删除对应的 timeline_items），并还原 provider_session_id
    pub async fn rewind_session_to_turn(
        &self,
        session_id: SessionId,
        target_turn: Turn,
    ) -> Result<Option<Session>> {
        let ts = now_ms();
        self.run_blocking(move |conn| {
            conn.execute(
                "DELETE FROM turns WHERE session_id = ?1 AND created_at_ms >= ?2",
                params![session_id.as_str(), target_turn.created_at_ms],
            )?;
            conn.execute(
                "UPDATE sessions SET provider_session_id = ?1, status_json = ?2, updated_at_ms = ?3 WHERE id = ?4",
                params![
                    target_turn.provider_session_id,
                    serde_json::to_string(&SessionStatus::Idle)?,
                    ts,
                    session_id.as_str()
                ],
            )?;
            query_session_by_id(conn, &session_id)
        })
        .await
    }

    // ==================== Timeline Items ====================

    pub async fn insert_timeline_item(&self, item: TimelineItem) -> Result<TimelineItem> {
        let it = item.clone();
        self.run_blocking(move |conn| {
            conn.execute(
                "INSERT INTO timeline_items (id, session_id, turn_id, payload_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    it.id.as_str(),
                    it.session_id.as_str(),
                    it.turn_id.as_str(),
                    serde_json::to_string(&it.payload)?,
                    it.created_at_ms
                ],
            )?;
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
                .query_map(params![session_id.as_str()], |row| {
                    let payload_json: String = row.get(3)?;
                    let payload: TimelineItemPayload = serde_json::from_str(&payload_json)
                        .map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })?;
                    Ok(TimelineItem {
                        id: ItemId(row.get(0)?),
                        session_id: SessionId(row.get(1)?),
                        turn_id: TurnId(row.get(2)?),
                        payload,
                        created_at_ms: row.get(4)?,
                    })
                })?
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
            .get::<_, Option<String>>(12)?
            .map(|prompt| agent_protocol::title_from_prompt(&prompt))
            .unwrap_or_default();
    }
    Ok(Session {
        id: SessionId(row.get(0)?),
        project_id: ProjectId(row.get(1)?),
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
    })
}

fn parse_turn_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
    let status: TurnStatus = from_json_col(5, row.get(5)?)?;
    // 旧库迁移过来的行该列为 NULL
    let attachments = match row.get::<_, Option<String>>(8)? {
        Some(raw) => from_json_col(8, raw)?,
        None => Vec::new(),
    };
    Ok(Turn {
        id: TurnId(row.get(0)?),
        session_id: SessionId(row.get(1)?),
        user_prompt: row.get(2)?,
        attachments,
        checkpoint_ref: row.get(3)?,
        provider_session_id: row.get(4)?,
        status,
        created_at_ms: row.get(6)?,
        finished_at_ms: row.get(7)?,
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
            project_id: project_id.clone(),
            title: title.into(),
            provider_id: ProviderId::ClaudeCode,
            model: "opus".into(),
            reasoning_effort: String::new(),
            access_mode: "manual".into(),
            worktree_path: None,
            provider_session_id: None,
            status: SessionStatus::Idle,
            created_at_ms: 1,
            updated_at_ms: 1,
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
            finished_at_ms: None,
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
        db.rewind_session_to_turn(untitled.id.clone(), first.clone())
            .await
            .unwrap();
        assert_eq!(title_of(&untitled.id).await, "");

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
