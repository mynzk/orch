//! Agent CLI 自己保存的会话记录。
//!
//! Claude Code 和 Codex 都把对话存成一个只往后追加的 JSONL 文件，续聊时从头读一遍。
//! 所以要让 Agent 忘掉某一刻之后的对话，就把那一刻之前的部分另存成一个新会话，之后从新会话接着聊。
//! 原来的文件不动。
//!
//! CLI 自带的分叉功能各有缺口：Claude 压缩过对话之后，更早的消息就不一定找得到了；
//! Codex 不肯从被强行停止的那一轮分叉。

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;
use uuid::Uuid;

pub struct SessionLog {
    pub path: PathBuf,
    /// 记录里写着会话 id 的字段，另存时要换成新的
    pub id_keys: &'static [&'static str],
}

/// 截到某一刻之后，该从哪个会话继续
#[derive(Debug, PartialEq, Eq)]
pub enum Kept {
    /// 那之后没有新内容，原来的会话就能接着用
    Same,
    /// 那之前什么都没说过，从新会话开始
    Nothing,
    /// 之前的部分另存成了这个会话
    Copy(String),
}

#[derive(Deserialize)]
struct Stamped {
    timestamp: Option<jiff::Timestamp>,
}

impl SessionLog {
    /// 只保留 `cutoff_ms` 之前的对话。`session_id` 是这份记录现在的会话 id
    pub fn keep_before(&self, session_id: &str, cutoff_ms: i64) -> Result<Kept> {
        let mut said_before = false;
        let mut kept = 0;
        let mut cut = false;
        let mut reader = BufReader::new(self.open()?);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            // 不是每种记录都带时间；不带的跟着它前面那条走
            if let Some(at) = parse(&line).and_then(|line| line.timestamp) {
                if at.as_millisecond() >= cutoff_ms {
                    cut = true;
                    break;
                }
                said_before = true;
            }
            kept += line.len() as u64;
            line.clear();
        }
        match (cut, said_before) {
            // 会话刚建好就被停掉时，记录里一句话都没有，CLI 也不肯再接着用它
            (_, false) => Ok(Kept::Nothing),
            (false, true) => Ok(Kept::Same),
            (true, true) => self.copy_prefix(session_id, kept).map(Kept::Copy),
        }
    }

    fn open(&self) -> Result<File> {
        File::open(&self.path).with_context(|| format!("could not read {}", self.path.display()))
    }

    /// 把开头 `len` 个字节另存成一个新会话，放在原来的文件旁边，返回新会话的 id
    fn copy_prefix(&self, session_id: &str, len: u64) -> Result<String> {
        let new_id = Uuid::new_v4().to_string();
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let path = self.path.with_file_name(name.replace(session_id, &new_id));
        let source = self.open()?;
        let copy = File::create_new(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        let written = (|| {
            // 对话内容只有用户自己能读，新文件也要一样
            copy.set_permissions(source.metadata()?.permissions())?;
            let ids: Vec<_> = self
                .id_keys
                .iter()
                .map(|key| (format!("\"{key}\":\"{session_id}\""), format!("\"{key}\":\"{new_id}\"")))
                .collect();
            let mut out = BufWriter::new(&copy);
            let mut reader = BufReader::new(std::io::Read::take(source, len));
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line)? > 0 {
                // CLI 被强行结束时可能留下写了一半的行，不带过去
                if parse(&line).is_some() {
                    let mut text = String::from_utf8_lossy(&line).into_owned();
                    for (old, new) in &ids {
                        text = text.replace(old, new);
                    }
                    out.write_all(text.as_bytes())?;
                }
                line.clear();
            }
            out.flush()
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&path);
            return Err(e).with_context(|| format!("could not write {}", path.display()));
        }
        Ok(new_id)
    }
}

fn parse(line: &[u8]) -> Option<Stamped> {
    serde_json::from_slice(line).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "0f7a4c52-6d0e-4b7e-9d55-0d8f3a1c2b3e";

    fn log(name: &str, id_keys: &'static [&'static str], lines: &[String]) -> SessionLog {
        let dir = std::env::temp_dir().join(format!("orch-log-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, lines.concat()).unwrap();
        SessionLog { path, id_keys }
    }

    fn at(seconds: i64) -> i64 {
        jiff::Timestamp::from_second(1_800_000_000 + seconds).unwrap().as_millisecond()
    }

    fn stamp(seconds: i64) -> String {
        jiff::Timestamp::from_millisecond(at(seconds)).unwrap().to_string()
    }

    fn claude(seconds: i64, text: &str) -> String {
        let ts = stamp(seconds);
        format!(r#"{{"type":"user","message":{{"content":"{text}"}},"timestamp":"{ts}","sessionId":"{OLD}"}}"#) + "\n"
    }

    #[test]
    fn claude_conversation_is_copied_up_to_the_cutoff() {
        let untimed = format!(r#"{{"type":"mode","sessionId":"{OLD}"}}"#) + "\n";
        // 正文里提到旧会话的文件（比如存在它目录下的长输出），那个文件没有搬家，不能改
        let mention = claude(20, &format!("see /p/{OLD}/tool-results/1.txt"));
        let lines = [
            untimed.clone(),
            claude(10, "one"),
            mention.clone(),
            untimed,
            "{\"type\":\"assist".to_string() + "\n",
            claude(30, "two"),
            claude(40, "three"),
        ];
        let log = log(&format!("{OLD}.jsonl"), &["sessionId"], &lines);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&log.path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let Kept::Copy(new) = log.keep_before(OLD, at(30)).unwrap() else { panic!() };
        let path = log.path.with_file_name(format!("{new}.jsonl"));
        let copy = std::fs::read_to_string(&path).unwrap();
        let moved = |line: &String| {
            line.replace(&format!(r#""sessionId":"{OLD}""#), &format!(r#""sessionId":"{new}""#))
        };
        assert_eq!(copy, [&lines[0], &lines[1], &mention, &lines[3]].map(moved).concat());
        assert!(copy.contains(&format!("/p/{OLD}/tool-results")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        // 原来的会话一个字都没变
        assert_eq!(std::fs::read_to_string(&log.path).unwrap(), lines.concat());

        assert_eq!(log.keep_before(OLD, at(41)).unwrap(), Kept::Same);
        assert_eq!(log.keep_before(OLD, at(10)).unwrap(), Kept::Nothing);
        assert_eq!(std::fs::read_dir(log.path.parent().unwrap()).unwrap().count(), 2);
        std::fs::remove_dir_all(log.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn codex_thread_gets_a_new_id_in_its_name_and_header() {
        let event = |seconds, kind: &str| {
            format!(r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"{kind}"}}}}"#, stamp(seconds)) + "\n"
        };
        let header = |id: &str| {
            format!(r#"{{"timestamp":"{}","type":"session_meta","payload":{{"session_id":"{id}","id":"{id}"}}}}"#, stamp(1)) + "\n"
        };
        let lines = [header(OLD), event(2, "task_started"), event(9, "task_started")];
        let log = log(&format!("rollout-2027-01-15T08-00-00-{OLD}.jsonl"), &["session_id", "id"], &lines);
        let Kept::Copy(new) = log.keep_before(OLD, at(5)).unwrap() else { panic!() };
        let copy = log.path.with_file_name(format!("rollout-2027-01-15T08-00-00-{new}.jsonl"));
        assert_eq!(std::fs::read_to_string(copy).unwrap(), [header(&new), lines[1].clone()].concat());
        std::fs::remove_dir_all(log.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_session_stopped_before_it_said_anything_is_not_reused() {
        for lines in [vec![], vec![format!(r#"{{"type":"mode","sessionId":"{OLD}"}}"#) + "\n"]] {
            let log = log(&format!("{OLD}.jsonl"), &["sessionId"], &lines);
            assert_eq!(log.keep_before(OLD, at(1)).unwrap(), Kept::Nothing);
            std::fs::remove_dir_all(log.path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn a_missing_log_is_an_error_not_an_empty_conversation() {
        let log = SessionLog { path: std::env::temp_dir().join(format!("{OLD}.jsonl")), id_keys: &[] };
        assert!(log.keep_before(OLD, 0).is_err());
    }
}
