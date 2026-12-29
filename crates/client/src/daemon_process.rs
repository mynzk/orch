//! 拉起 daemon，以及发现并替换旧版的。
//!
//! daemon 独立于桌面端常驻，应用升级（或重新打包）后它仍是旧程序，新功能就不会生效。
//! 所以握手时比较「正在运行的 daemon」和「应用自带的 daemon」两个可执行文件的指纹，
//! 不一致就把旧的停掉，由常规的自动拉起流程启动自带的那个。
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::process::{Child, Command};

use crate::logs;

/// daemon 启动后多久还连不上，就不能再说「正在启动」了
const SLOW_START: Duration = Duration::from_secs(10);
/// 找退出原因时最多往回看这么多日志
const LAST_WORDS_BYTES: u64 = 16 * 1024;

/// 由这个客户端拉起来的 daemon
pub struct SpawnedDaemon {
    child: Child,
    started_at: Instant,
    /// 它往哪个文件里写日志，从第几个字节开始是它写的；打不开日志时是原因
    log: Result<(PathBuf, u64), String>,
}

impl SpawnedDaemon {
    /// 启动 daemon，它的全部输出都写进日志
    pub fn spawn(bin: &Path, data_dir: &Path) -> Result<Self, String> {
        let mut cmd = Command::new(bin);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let path = logs::log_dir(data_dir).join(logs::DAEMON_LOG);
        let log = logs::open_log(data_dir, logs::DAEMON_LOG)
            .and_then(|file| {
                let start = file.metadata()?.len();
                cmd.stdout(file.try_clone()?).stderr(file);
                Ok((path.clone(), start))
            })
            .map_err(|e| format!("日志也写不进 {}：{e}", path.display()));
        // 故意不设置 kill_on_drop：Daemon 必须独立于客户端生命周期常驻
        let child = cmd.spawn().map_err(|e| format!("启动不了后台服务 {}：{e}", bin.display()))?;
        Ok(Self { child, started_at: Instant::now(), log })
    }

    /// 它已经退出的话，说说是怎么退出的
    pub fn exit_reason(&mut self) -> Option<String> {
        let status = self.child.try_wait().ok()??;
        let mut reason = format!("后台服务退出了（{}）", describe_exit(status));
        match &self.log {
            // 被信号结束的来不及留话，日志最后一行说的是别的事
            Ok((path, start)) if status.code().is_some() => {
                if let Some(words) = last_words(path, *start) {
                    reason.push_str(&format!("：{words}"));
                }
            }
            Ok(_) => {}
            Err(e) => reason.push_str(&format!("，{e}")),
        }
        Some(reason)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn is_slow(&self) -> bool {
        self.started_at.elapsed() > SLOW_START
    }
}

fn describe_exit(status: ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return format!("被信号 {signal} 结束");
    }
    status.code().map_or_else(|| status.to_string(), |code| format!("退出码 {code}"))
}

/// daemon 退出前说的最后一句话，它说明了为什么退出。`start` 之前是更早的 daemon 写的
fn last_words(path: &Path, start: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(start.max(len.saturating_sub(LAST_WORDS_BYTES)))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    // 崩溃时最后会附一句怎么打开调用栈，不是原因
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty() && !line.starts_with("note: "))?;
    Some(line.strip_prefix("Error: ").unwrap_or(line).to_string())
}

/// 应用自带的 daemon 与正在运行的那个是否不是同一个程序。
/// `bundled` 为 None（找不到自带的 daemon，例如直接连别人启动的服务）时不做判断；
/// `running` 为 None 说明对方是还不会上报指纹的旧版本。
pub fn daemon_is_outdated(bundled: Option<&str>, running: Option<&str>) -> bool {
    match bundled {
        Some(bundled) => running != Some(bundled),
        None => false,
    }
}

/// 应用自带 daemon 的指纹；在阻塞线程里读文件
pub async fn fingerprint(bin: &Path) -> Option<String> {
    let bin = bin.to_path_buf();
    tokio::task::spawn_blocking(move || agent_protocol::binary_fingerprint(&bin).ok())
        .await
        .ok()
        .flatten()
}

/// 从 `ws://127.0.0.1:17890` 这样的地址里取出 `127.0.0.1:17890`
pub fn socket_addr(ws_url: &str) -> Option<&str> {
    let rest = ws_url.strip_prefix("ws://")?;
    let addr = rest.split('/').next()?;
    (!addr.is_empty()).then_some(addr)
}

async fn stdout_of(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// 旧版 daemon 不上报自己的进程号，只能按它监听的端口去找。
/// 找到的进程必须确实叫 agent-daemon，免得误伤碰巧占了这个端口的别的程序。
#[cfg(unix)]
pub async fn find_daemon_by_port(port: u16) -> Option<u32> {
    let listening = stdout_of(
        "lsof",
        &["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"],
    )
    .await?;
    for line in listening.lines() {
        let Ok(pid) = line.trim().parse::<u32>() else {
            continue;
        };
        if is_agent_daemon(pid).await {
            return Some(pid);
        }
    }
    None
}

#[cfg(not(unix))]
pub async fn find_daemon_by_port(_port: u16) -> Option<u32> {
    None
}

#[cfg(unix)]
async fn is_agent_daemon(pid: u32) -> bool {
    stdout_of("ps", &["-p", &pid.to_string(), "-o", "comm="])
        .await
        .is_some_and(|command| {
            Path::new(&command)
                .file_name()
                .is_some_and(|name| name == "agent-daemon")
        })
}

/// 让 daemon 进程退出。它的数据都在 SQLite 里，随时结束都不会丢已落盘的内容。
pub async fn terminate(pid: u32) -> bool {
    let pid = pid.to_string();
    let mut command = if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &pid, "/F"]);
        c
    } else {
        let mut c = Command::new("kill");
        c.args(["-TERM", &pid]);
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// 等端口空出来（旧 daemon 真的退出了），最多等 `timeout`
pub async fn wait_until_closed(addr: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if TcpStream::connect(addr).await.is_err() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_different_or_unreported_build_counts_as_outdated() {
        assert!(!daemon_is_outdated(Some("10-ab"), Some("10-ab")));
        assert!(daemon_is_outdated(Some("10-ab"), Some("10-cd")));
        // 旧版本不上报指纹
        assert!(daemon_is_outdated(Some("10-ab"), None));
        // 应用没有自带 daemon：不管对方是什么版本都不动它
        assert!(!daemon_is_outdated(None, Some("10-cd")));
        assert!(!daemon_is_outdated(None, None));
    }

    /// 用 shell 脚本扮演 daemon，等它退出后看原因是怎么说的
    #[cfg(unix)]
    async fn reason_after(data_dir: &Path, script: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;

        let bin = std::env::temp_dir().join(format!("orch-fake-daemon-{}", uuid::Uuid::new_v4()));
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut daemon = SpawnedDaemon::spawn(&bin, data_dir).unwrap();
        let reason = loop {
            if let Some(reason) = daemon.exit_reason() {
                break reason;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        std::fs::remove_file(&bin).unwrap();
        reason
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_that_exits_is_quoted_from_its_log() {
        let data_dir = std::env::temp_dir().join(format!("orch-spawn-{}", uuid::Uuid::new_v4()));
        let failed = reason_after(&data_dir, "echo 启动中; echo 'Error: 打不开数据库' >&2; exit 1").await;
        assert_eq!(failed, "后台服务退出了（退出码 1）：打不开数据库");
        // 什么都没说：不能把上一个留下的话当成它的
        assert_eq!(reason_after(&data_dir, "exit 3").await, "后台服务退出了（退出码 3）");
        let panicked = "echo \"thread 'main' panicked at src/main.rs:1:1:\"; echo boom; echo 'note: run with x'; exit 101";
        assert_eq!(reason_after(&data_dir, panicked).await, "后台服务退出了（退出码 101）：boom");
        assert_eq!(reason_after(&data_dir, "echo 正常; kill -9 $$").await, "后台服务退出了（被信号 9 结束）");
        let log = std::fs::read_to_string(logs::log_dir(&data_dir).join(logs::DAEMON_LOG)).unwrap();
        assert!(log.contains("启动中") && log.contains("打不开数据库") && log.contains("正常"), "{log}");
        std::fs::remove_dir_all(&data_dir).unwrap();

        // 数据目录建不了：日志写不了，也要说清楚
        std::fs::write(&data_dir, "").unwrap();
        let reason = reason_after(&data_dir, "exit 1").await;
        assert!(reason.starts_with("后台服务退出了（退出码 1），日志也写不进 "), "{reason}");
        std::fs::remove_file(&data_dir).unwrap();

        let missing = SpawnedDaemon::spawn(&data_dir, &std::env::temp_dir().join("orch-spawn-none"));
        assert!(missing.err().unwrap().starts_with("启动不了后台服务 "));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("orch-spawn-none"));
    }

    #[test]
    fn socket_address_is_taken_from_the_websocket_url() {
        assert_eq!(socket_addr("ws://127.0.0.1:17890"), Some("127.0.0.1:17890"));
        assert_eq!(socket_addr("ws://127.0.0.1:17890/"), Some("127.0.0.1:17890"));
        assert_eq!(socket_addr("http://127.0.0.1:17890"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_listener_that_is_not_the_daemon_is_left_alone() {
        // 这个测试进程自己占着端口，它不叫 agent-daemon，不能被当成旧 daemon
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(find_daemon_by_port(port).await, None);
        assert!(!is_agent_daemon(std::process::id()).await);

        let addr = format!("127.0.0.1:{port}");
        assert!(!wait_until_closed(&addr, Duration::from_millis(200)).await);
        drop(listener);
        assert!(wait_until_closed(&addr, Duration::from_secs(2)).await);
    }
}
