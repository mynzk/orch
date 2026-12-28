//! 停止 Agent CLI，连同它正在运行的命令。
//!
//! Claude Code 和 Codex 都把每条命令放进单独的进程会话里，只结束 CLI 的话，
//! 命令会没人管地继续跑：测试还在占着 CPU，脚本还在改文件。

use std::time::Duration;

use tokio::process::Child;
use tokio::sync::watch;

/// 等 CLI 自己收尾。它最清楚手上有哪些命令，还会把「被打断」记进会话记录；
/// 遇到不理会 SIGTERM 的命令，Claude Code 要 1.5 秒左右才会强行结束它
const CLI_GRACE: Duration = Duration::from_secs(3);
/// CLI 没收拾掉的命令，给它们自己退出的时间，免得留下 `.git/index.lock` 这类半成品
const COMMAND_GRACE: Duration = Duration::from_secs(1);

/// 等到用户要求停止；一直没有的话就一直等
pub async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending().await
    }
}

/// 结束 `child` 和它正在运行的命令，全部退出后才返回。
///
/// 命令故意留在后台、自己已经先结束的（比如 `npm run dev &`）不在此列，那时它们已经和 CLI 没有关系了
pub async fn stop(child: &mut Child) {
    #[cfg(unix)]
    unix::stop(child, CLI_GRACE, COMMAND_GRACE).await;
    #[cfg(not(unix))]
    let _ = child.kill().await;
}

#[cfg(unix)]
mod unix {
    use std::collections::HashSet;

    use anyhow::{bail, Context, Result};
    use rustix::process::{getpgrp, kill_process, Pid, Signal};
    use tokio::process::Command;
    use tokio::time::{sleep, timeout, Instant};
    use tracing::warn;

    use super::*;

    /// 强行结束之后还等这么久。再不退出的多半是卡在系统调用里，等下去也没用
    const KILL_GRACE: Duration = Duration::from_secs(1);

    pub async fn stop(child: &mut Child, cli_grace: Duration, command_grace: Duration) {
        // 已经退出并收尾过的进程没有编号
        let Some(cli) = child.id().and_then(|id| i32::try_from(id).ok()) else {
            return;
        };
        // CLI 一退出，它的命令就查不出是谁启动的了，所以要先记下来
        let mut family = Family::of(cli);
        let mut commands = family.living().await;
        signal(cli, Signal::TERM);
        if timeout(cli_grace, child.wait()).await.is_err() {
            // 先停住它，免得在记下和结束之间又启动了新的命令
            signal(cli, Signal::STOP);
            commands = family.living().await;
            let _ = child.kill().await;
        }

        // 只请停止之前就在跑的那些退出：之后才出现的多半是它们在收尾，比如删掉临时文件
        let force_at = Instant::now() + command_grace;
        let mut living = family.living().await;
        for pid in living.iter().filter(|pid| commands.contains(pid)) {
            signal(*pid, Signal::TERM);
        }
        while !living.is_empty() {
            let now = Instant::now();
            if now >= force_at + KILL_GRACE {
                warn!("processes started by agent cli {cli} are still running: {living:?}");
                return;
            }
            if now >= force_at {
                living.iter().for_each(|pid| signal(*pid, Signal::KILL));
            }
            sleep(Duration::from_millis(50)).await;
            living = family.living().await;
        }
    }

    /// 发不出去说明它刚好退出了，或者不归我们管（比如 sudo 启动的），都没有别的办法
    fn signal(pid: i32, signal: Signal) {
        if let Some(pid) = Pid::from_raw(pid) {
            let _ = kill_process(pid, signal);
        }
    }

    struct Process {
        pid: i32,
        parent: i32,
        group: i32,
    }

    /// 由 CLI 直接或间接启动的进程
    struct Family {
        cli: i32,
        pids: HashSet<i32>,
        /// 命令所在的进程组。中间的进程退出后，靠它还能认出剩下的那些
        groups: HashSet<i32>,
    }

    impl Family {
        fn of(cli: i32) -> Self {
            Self { cli, pids: HashSet::from([cli]), groups: HashSet::new() }
        }

        /// 除 CLI 自己以外还活着的；顺便记下新出现的
        async fn living(&mut self) -> Vec<i32> {
            match processes().await {
                Ok(all) => self.pick(&all),
                Err(e) => {
                    warn!("could not list the processes started by agent cli {}: {e:#}", self.cli);
                    Vec::new()
                }
            }
        }

        fn pick(&mut self, all: &[Process]) -> Vec<i32> {
            // CLI 和 daemon 在同一个进程组里，那一组不能算进来
            let ours = getpgrp().as_raw_nonzero().get();
            loop {
                let known = self.pids.len();
                for p in all.iter().filter(|p| p.pid > 1) {
                    if self.pids.contains(&p.parent) || self.groups.contains(&p.group) {
                        self.pids.insert(p.pid);
                        // 正在退出的进程已经离开它的组，查出来是 0；1 是系统的。
                        // 都不是真正的命令组，算进来会牵连到不相干的进程
                        if p.group != ours && p.group > 1 {
                            self.groups.insert(p.group);
                        }
                    }
                }
                if self.pids.len() == known {
                    break;
                }
            }
            all.iter().map(|p| p.pid).filter(|pid| *pid != self.cli && self.pids.contains(pid)).collect()
        }
    }

    /// 系统里现在的所有进程，不含已经退出、只等父进程收尾的
    async fn processes() -> Result<Vec<Process>> {
        let ps = Command::new("/bin/ps")
            .args(["-axo", "pid=,ppid=,pgid=,stat="])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = timeout(Duration::from_secs(5), ps).await.context("ps timed out")??;
        if !out.status.success() {
            bail!("ps exited with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(parse).collect())
    }

    fn parse(line: &str) -> Option<Process> {
        let mut fields = line.split_whitespace();
        let mut number = || fields.next()?.parse().ok();
        let process = Process { pid: number()?, parent: number()?, group: number()? };
        (!fields.next()?.starts_with('Z')).then_some(process)
    }

    #[cfg(test)]
    mod tests {
        use std::process::Stdio;

        use rustix::process::test_kill_process;
        use tokio::io::{AsyncBufReadExt, BufReader};

        use super::*;

        /// 用 shell 脚本扮演 CLI；`set -m` 让它像真的那样，把后台命令各自放进单独的进程组。
        /// 脚本打印几个进程号，就等到几个
        async fn start<const N: usize>(script: &str) -> (Child, [i32; N]) {
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut pids = [0; N];
            for pid in &mut pids {
                *pid = lines.next_line().await.unwrap().unwrap().trim().parse().unwrap();
            }
            (child, pids)
        }

        fn alive(pid: i32) -> bool {
            test_kill_process(Pid::from_raw(pid).unwrap()).is_ok()
        }

        async fn stop_quickly(child: &mut Child) {
            stop(child, Duration::from_millis(300), Duration::from_millis(300)).await;
        }

        #[tokio::test]
        async fn the_running_command_stops_with_the_cli() {
            // 这个 CLI 收到信号就退出，不管它的命令；命令又启动了别的，中间那层已经退出
            let (mut child, pids) = start::<3>(
                "set -m; sh -c 'echo $$; (sleep 300 & echo $!); sleep 301 & echo $!; wait' & wait",
            )
            .await;
            // 同一个进程组里、和 CLI 没关系的进程
            let mut bystander = Command::new("sleep").arg("302").kill_on_drop(true).spawn().unwrap();
            assert!(pids.into_iter().all(alive), "{pids:?}");

            stop_quickly(&mut child).await;

            assert_eq!(pids.map(alive), [false; 3]);
            assert!(bystander.try_wait().unwrap().is_none(), "an unrelated process was stopped");
        }

        #[tokio::test]
        async fn whoever_ignores_the_request_is_killed() {
            // 忽略信号的设置会传给子进程：CLI 和命令都不理会 SIGTERM
            let (mut child, pids) =
                start::<1>("trap '' TERM INT HUP; set -m; sleep 300 & echo $!; while :; do sleep 1; done").await;

            stop_quickly(&mut child).await;

            assert!(child.id().is_none(), "the cli is still running");
            assert_eq!(pids.map(alive), [false]);
        }

        #[tokio::test]
        async fn a_command_gets_the_chance_to_clean_up() {
            let lock = std::env::temp_dir().join(format!("orch-lock-{}", uuid::Uuid::new_v4()));
            // 收尾要另外启动进程，还要花一点时间
            let script = format!(
                "set -m; sh -c 'touch {0}; trap \"(sleep 0.3 && rm {0}); exit\" TERM; echo $$; while :; do sleep 0.05; done' & wait",
                lock.display()
            );
            let (mut child, pids) = start::<1>(&script).await;
            assert!(lock.exists());

            // 退出了就不再等，所以时间可以给足，机器忙的时候也来得及
            stop(&mut child, Duration::from_millis(300), Duration::from_secs(20)).await;

            assert_eq!(pids.map(alive), [false]);
            assert!(!lock.exists(), "the command was killed before it could clean up");
        }

        #[test]
        fn a_command_on_its_way_out_does_not_drag_in_strangers() {
            let ours = getpgrp().as_raw_nonzero().get();
            let all: Vec<Process> = [
                // 系统进程，和两个与我们无关的应用；其中一个也正在退出，手上还有子进程
                (1, 0, 1),
                (500, 1, 500),
                (600, 1, 0),
                (601, 600, 601),
                // CLI，一条正在跑的命令，一条正在退出的，以及它启动后丢下的
                (700, ours, ours),
                (710, 700, 710),
                (711, 710, 710),
                (720, 700, 0),
                (712, 1, 710),
            ]
            .map(|(pid, parent, group)| Process { pid, parent, group })
            .into();
            assert_eq!(Family::of(700).pick(&all), [710, 711, 720, 712]);
        }

        #[tokio::test]
        async fn a_cli_that_already_exited_is_left_alone() {
            let (mut child, []) = start::<0>("exit 0").await;
            child.wait().await.unwrap();
            stop_quickly(&mut child).await;
        }
    }
}
