//! 发现并替换旧版 daemon。
//!
//! daemon 独立于桌面端常驻，应用升级（或重新打包）后它仍是旧程序，新功能就不会生效。
//! 所以握手时比较「正在运行的 daemon」和「应用自带的 daemon」两个可执行文件的指纹，
//! 不一致就把旧的停掉，由常规的自动拉起流程启动自带的那个。
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::process::Command;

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
