//! 用户在终端里用的环境变量。
//!
//! 从访达 / Dock 打开的应用拿不到它们：PATH 只有系统目录，找不到装在用户目录下的 claude、codex，
//! 也没有在 shell 配置里设置的代理等变量。daemon 由应用拉起，也是这样，所以启动后向登录 shell 要一份，
//! 之后启动的程序都带上它。有的 shell 配置要好几秒（比如加载 nvm），放在这里等，应用的窗口不用跟着等。
//!
//! daemon 会一直运行，这期间用户可能装了新的 CLI、改了代理，所以应用再打开时要重新问一次。
use std::ffi::OsStr;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::sync::{watch, Mutex, MutexGuard};
use tokio::time::{timeout, Instant};
use tracing::{info, warn};

type Vars = Arc<Vec<(String, String)>>;
/// 要来的变量，和什么时候要到的。还在等 shell、先用猜的，没有时间
type Answer = Option<(Vars, Option<Instant>)>;

/// 这么久还没要到，就先用猜的，不让用户一直等。要比客户端等一个请求的时间短
const PATIENCE: Duration = Duration::from_secs(20);
/// 之后再等这么久。还没有答复就当它卡死了
const LIMIT: Duration = Duration::from_secs(300);
/// 刚问过没多久的不用再问
const FRESH: Duration = Duration::from_secs(10);
const MARK: &str = "__AGENT_ORCH_ENV__";

/// 向登录 shell 要来的环境
struct ShellEnv {
    shell: String,
    known: watch::Sender<Answer>,
    /// 重新问的时候一直锁着，不会同时问好几次
    asking: Mutex<()>,
}

/// 从终端启动时环境本来就是完整的，不去动它，返回 None
fn shell_env() -> Option<&'static ShellEnv> {
    static ENV: OnceLock<Option<ShellEnv>> = OnceLock::new();
    ENV.get_or_init(|| {
        let in_bundle =
            std::env::current_exe().is_ok_and(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS/"));
        in_bundle.then(|| {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
            let known = look_up(shell.clone(), PATIENCE, LIMIT, process_var);
            ShellEnv { shell, known, asking: Mutex::default() }
        })
    })
    .as_ref()
}

fn process_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// 要给启动的程序补上的变量。shell 答复之前会等着
pub async fn vars() -> Vars {
    match shell_env() {
        Some(env) => latest(env.known.subscribe()).await,
        None => Vars::default(),
    }
}

/// 再问一次 shell，把变了的换上。返回有没有变
pub async fn refresh() -> bool {
    match shell_env() {
        Some(env) => env.refresh(PATIENCE, FRESH, process_var).await,
        None => false,
    }
}

/// 同上，但不等它问完
pub fn refresh_in_background() {
    if let Some(env) = shell_env() {
        // 在这里就占住，紧接着来等的才等得到。占不住就是已经在问了
        if let Ok(asking) = env.asking.try_lock() {
            tokio::spawn(env.ask_again(asking, PATIENCE, FRESH, process_var));
        }
    }
}

/// 正在重新问的话，等它问完
pub async fn settled() {
    if let Some(env) = shell_env() {
        drop(env.asking.lock().await);
    }
}

impl ShellEnv {
    async fn refresh(&self, patience: Duration, fresh: Duration, current: impl Fn(&str) -> Option<String>) -> bool {
        let before = latest(self.known.subscribe()).await;
        self.ask_again(self.asking.lock().await, patience, fresh, current).await;
        *latest(self.known.subscribe()).await != *before
    }

    async fn ask_again(
        &self,
        _asking: MutexGuard<'_, ()>,
        patience: Duration,
        fresh: Duration,
        current: impl Fn(&str) -> Option<String>,
    ) {
        // 第一次还没问完，等它就好
        let mut known = self.known.subscribe();
        latest(known.clone()).await;
        if known.borrow_and_update().as_ref().is_some_and(|(_, at)| at.is_some_and(|at| at.elapsed() < fresh)) {
            return;
        }
        let printed = tokio::select! {
            printed = timeout(patience, ask(&self.shell)) => printed.context("it is taking too long").flatten(),
            // 第一次问的这时才答复，同样是刚要到的
            _ = known.changed() => return,
        };
        match printed {
            Ok(printed) => {
                self.known.send_replace(answer(vars_to_add(&printed, current)));
            }
            Err(e) => {
                warn!("could not refresh the environment from {}: {e:#}", self.shell);
                // 之前要到的还能用，也不用马上再问
                self.known.send_modify(|known| {
                    if let Some((_, at)) = known {
                        *at = Some(Instant::now());
                    }
                });
            }
        }
    }
}

/// 用户环境里的一个变量
pub async fn var(name: &str) -> Option<String> {
    let vars = vars().await;
    let added = vars.iter().find(|(added, _)| added == name).map(|(_, value)| value.clone());
    added.or_else(|| std::env::var(name).ok())
}

/// 同上，给 `spawn_blocking` 里的代码用
pub fn var_blocking(name: &str) -> Option<String> {
    tokio::runtime::Handle::current().block_on(var(name))
}

/// 在用户的环境里启动一个程序
pub async fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.envs(vars().await.iter().map(|(name, value)| (name, value)));
    command
}

async fn latest(mut known: watch::Receiver<Answer>) -> Vars {
    match known.wait_for(Option::is_some).await {
        Ok(answer) => answer.as_ref().map(|(vars, _)| vars.clone()).unwrap_or_default(),
        Err(_) => Vars::default(),
    }
}

fn answer(vars: Vec<(String, String)>) -> Answer {
    Some((Arc::new(vars), Some(Instant::now())))
}

/// 去问 shell。等得太久就先给出猜的，它答复之后再换成真的
fn look_up(
    shell: String,
    patience: Duration,
    limit: Duration,
    current: impl Fn(&str) -> Option<String> + Send + 'static,
) -> watch::Sender<Answer> {
    let (known, _) = watch::channel(None);
    let sender = known.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let asking = ask(&shell);
        tokio::pin!(asking);
        let mut guess = None;
        let printed = match timeout(patience, &mut asking).await {
            Ok(printed) => printed,
            Err(_) => {
                warn!("{shell} is taking long to start, guessing its environment for now");
                guess = Some((Arc::new(usual_places(&current)), None));
                known.send_replace(guess.clone());
                timeout(limit, asking).await.context("it never finished starting").flatten()
            }
        };
        let found = match printed {
            Ok(printed) => {
                info!("got the environment from {shell} in {:.1?}", started.elapsed());
                answer(vars_to_add(&printed, &current))
            }
            Err(e) => {
                warn!("could not get the environment from {shell}: {e:#}");
                if guess.is_some() {
                    return;
                }
                answer(usual_places(&current))
            }
        };
        // 等得太久的话，这期间可能已经重新问过、要到了。那份更新，不能拿这份换掉
        known.send_if_modified(|known| {
            let vars = |answer: &Answer| answer.as_ref().map(|(vars, _)| Arc::as_ptr(vars));
            let untouched = vars(known) == vars(&guess);
            if untouched {
                *known = found;
            }
            untouched
        });
    });
    sender
}

/// 让登录 shell 把它的环境打印出来
async fn ask(shell: &str) -> Result<String> {
    // -i 让 shell 读交互式配置（很多人的 PATH 写在 .zshrc 里）；配置文件可能往标准输出打印别的
    // 内容，所以用标记把环境包起来。`env -0` 以 NUL 分隔，变量值里有换行也不会解析错。
    let script = format!("echo {MARK}; /usr/bin/env -0; echo {MARK}");
    let mut child = Command::new(shell)
        .args(["-ilc", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().context("missing shell stdout")?;
    let mut printed = Vec::new();
    // 看到后一个标记就够了。配置文件拉起的后台进程可能一直占着管道，等不到它关闭
    loop {
        let text = String::from_utf8_lossy(&printed);
        if text.matches(MARK).count() >= 2 {
            return Ok(text.into_owned());
        }
        if stdout.read_buf(&mut printed).await? == 0 {
            bail!("it exited without printing its environment");
        }
    }
}

/// 从登录 shell 打印的内容里挑出要补上的变量。
/// 已经有值的保持不变（启动方显式传入的优先）；PATH 例外，要合并
fn vars_to_add(printed: &str, current: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    // 这些变量描述的是那个临时 shell 自己，不属于用户环境
    const SKIP: [&str; 4] = ["PWD", "OLDPWD", "SHLVL", "_"];
    let Some(body) = printed.split(MARK).nth(1) else {
        return Vec::new();
    };
    body.split('\0')
        .filter_map(|entry| entry.trim_start_matches('\n').split_once('='))
        .filter(|(name, _)| !name.is_empty() && !SKIP.contains(name))
        .filter_map(|(name, value)| match (name, current(name)) {
            ("PATH", Some(existing)) => {
                let merged = join_paths(value, &existing);
                (merged != existing).then(|| (name.to_string(), merged))
            }
            (_, Some(_)) => None,
            (_, None) => Some((name.to_string(), value.to_string())),
        })
        .collect()
}

/// 没要到的时候，至少到通常装命令行工具的几个地方去找
fn usual_places(current: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let home = current("HOME").unwrap_or_default();
    let places = format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin");
    vec![("PATH".into(), join_paths(&places, &current("PATH").unwrap_or_default()))]
}

/// `first` 里的目录在前，`then` 里多出来的接在后面
fn join_paths(first: &str, then: &str) -> String {
    let mut dirs: Vec<&str> = Vec::new();
    for dir in first.split(':').chain(then.split(':')) {
        if !dir.is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.join(":")
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn current(name: &str) -> Option<String> {
        match name {
            "PATH" => Some("/usr/bin:/bin:/custom".into()),
            "HOME" => Some("/Users/me".into()),
            _ => None,
        }
    }

    #[test]
    fn the_shell_fills_gaps_and_extends_the_path() {
        // 配置文件在标记前后都打印了杂项；变量值里带换行
        let printed = format!(
            "motd line\n{MARK}\nPATH=/Users/me/.local/bin:/usr/bin\0HTTP_PROXY=http://127.0.0.1:7890\0\
             HOME=/Users/other\0MULTI=a\nb\0PWD=/Users/me\0SHLVL=2\0{MARK}\nbye\n"
        );
        let mut vars = vars_to_add(&printed, current);
        vars.sort();
        let expected = [
            ("HTTP_PROXY", "http://127.0.0.1:7890"),
            ("MULTI", "a\nb"),
            // shell 的目录在前，当前环境里多出来的接在后面，不重复
            ("PATH", "/Users/me/.local/bin:/usr/bin:/bin:/custom"),
        ];
        assert_eq!(vars, expected.map(|(name, value)| (name.to_string(), value.to_string())));

        // PATH 已经包含 shell 的全部目录且顺序一致：不重复设置
        let same = format!("{MARK}\nPATH=/usr/bin:/bin\0{MARK}");
        assert_eq!(vars_to_add(&same, |_| Some("/usr/bin:/bin".into())), []);

        // 没要到：到通常的地方去找
        let usual = "/Users/me/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/custom";
        assert_eq!(usual_places(current), [("PATH".to_string(), usual.to_string())]);
    }

    #[tokio::test]
    async fn a_slow_shell_is_waited_for_but_does_not_hold_everything_up() {
        let dir = std::env::temp_dir().join(format!("orch-shell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // 收到的参数是 -ilc 和要执行的脚本
        let shell = |name: &str, config: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{config}\neval \"$2\"\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        let long = Duration::from_secs(20);
        let short = Duration::from_millis(100);
        let from_config = ("FROM_CONFIG".to_string(), "1".to_string());
        let guess = usual_places(current);

        // 启动慢，还留下一个占着管道不放的后台进程
        let config = "echo hi; sleep 0.5; export FROM_CONFIG=1; sleep 30 & echo $! > \"$0.pid\"";
        let started = Instant::now();
        let vars = latest(look_up(shell("slow", config), long, long, current).subscribe()).await;
        assert!(vars.contains(&from_config));
        assert!(started.elapsed() < long, "waited for the background process");
        let left = std::fs::read_to_string(dir.join("slow.pid")).unwrap();
        let _ = std::process::Command::new("kill").arg(left.trim()).status();

        // 太慢了：先用猜的，答复之后换成真的
        let slower = shell("slower", "sleep 1; export FROM_CONFIG=1");
        let mut answer = look_up(slower, short, long, current).subscribe();
        assert_eq!(*latest(answer.clone()).await, guess);
        let real = |known: &Answer| known.as_ref().is_some_and(|(vars, _)| vars.contains(&from_config));
        assert!(answer.wait_for(real).await.is_ok());

        // 卡死的、什么也没说就退出的、根本不存在的：一直用猜的
        for shell in [shell("stuck", "exec sleep 30"), shell("broken", "exit 1"), "/no/such/shell".into()] {
            let mut answer = look_up(shell, short, short, current).subscribe();
            while answer.changed().await.is_ok() {}
            assert_eq!(*latest(answer).await, guess);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_shell_that_was_slow_once_does_not_spoil_later_answers() {
        let dir = std::env::temp_dir().join(format!("orch-shell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // 第一次启动做 `first`，之后做 `later`；每启动一次记一笔
        let start = |name: &str, first: &str, later: &str, patience: u64, limit: u64| {
            let path = dir.join(name);
            let config = format!("if mkdir \"$0.first\" 2>/dev/null; then {first}; else {later}; fi; export PROXY; echo >> \"$0.starts\"");
            std::fs::write(&path, format!("#!/bin/sh\n[ $# = 0 ] && exit\n{config}\neval \"$2\"\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            // macOS 头一次启动一个新写的脚本可能要好几秒，先空跑一次，不算在下面的时间里
            assert!(std::process::Command::new(&path).status().unwrap().success());
            let path = path.to_string_lossy().into_owned();
            let known = look_up(path.clone(), Duration::from_millis(patience), Duration::from_millis(limit), current);
            ShellEnv { shell: path, known, asking: Mutex::default() }
        };
        let proxy = async |env: &ShellEnv| {
            let vars = latest(env.known.subscribe()).await;
            vars.iter().find(|(name, _)| name == "PROXY").map(|(_, value)| value.clone())
        };
        let long = Duration::from_secs(20);
        // 第一次的真的开始了，再去重新问
        let started = async |name: &str| {
            for _ in 0..2000 {
                if dir.join(format!("{name}.first")).exists() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("{name} never started");
        };

        // 等不及先用猜的，重新问到了。第一次的后来才放弃，或者才答复，都不能把新的换掉
        for (name, first) in [("stuck", "exec sleep 30"), ("late", "sleep 2; PROXY=first")] {
            let env = start(name, first, "PROXY=later", 100, 3000);
            assert_eq!(proxy(&env).await, None);
            started(name).await;
            // 猜的不算刚问过，马上就要重新问
            assert!(env.refresh(long, long, current).await);
            assert_eq!(proxy(&env).await.as_deref(), Some("later"));
            tokio::time::sleep(Duration::from_millis(3500)).await;
            assert_eq!(proxy(&env).await.as_deref(), Some("later"), "{name}");
        }

        // 每次启动都很慢的：重新问的还没答复，第一次的先到了，就用它，不接着等
        let env = start("slower", "sleep 1; PROXY=first", "exec sleep 30", 100, 20_000);
        assert_eq!(proxy(&env).await, None);
        started("slower").await;
        let asked = Instant::now();
        assert!(env.refresh(long, long, current).await);
        assert!(asked.elapsed() < long / 2, "waited for the second one too");
        assert_eq!(proxy(&env).await.as_deref(), Some("first"));

        // 启动本来就慢的，刚答复完也算刚问过，不会马上又启动一次
        let env = start("slow", "sleep 1; PROXY=first", "PROXY=later", 20_000, 20_000);
        assert!(!env.refresh(long, Duration::from_millis(900), current).await);
        assert_eq!(proxy(&env).await.as_deref(), Some("first"));
        assert_eq!(std::fs::read_to_string(dir.join("slow.starts")).unwrap().lines().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn what_changed_in_the_shell_config_is_picked_up_later() {
        let dir = std::env::temp_dir().join(format!("orch-shell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shell = dir.join("shell");
        let configure = |config: &str| {
            std::fs::write(&shell, format!("#!/bin/sh\n{config}\neval \"$2\"\n")).unwrap();
            std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let (long, short) = (Duration::from_secs(20), Duration::from_millis(100));
        configure("export PROXY=old");
        let path = shell.to_string_lossy().into_owned();
        let known = look_up(path.clone(), long, long, current);
        let env = ShellEnv { shell: path, known, asking: Mutex::default() };
        let proxy = async || {
            let vars = latest(env.known.subscribe()).await;
            vars.iter().find(|(name, _)| name == "PROXY").map(|(_, value)| value.clone())
        };
        assert_eq!(proxy().await.as_deref(), Some("old"));

        configure("export PROXY=new");
        // 刚问过，不用再问
        assert!(!env.refresh(long, long, current).await);
        assert_eq!(proxy().await.as_deref(), Some("old"));
        assert!(env.refresh(long, Duration::ZERO, current).await);
        assert_eq!(proxy().await.as_deref(), Some("new"));
        // 在后台问的时候，要等的就等它问完
        configure("sleep 0.3; export PROXY=newer");
        let asking = env.ask_again(env.asking.try_lock().unwrap(), long, Duration::ZERO, current);
        let waiting = async {
            drop(env.asking.lock().await);
            proxy().await
        };
        assert_eq!(tokio::join!(asking, waiting).1.as_deref(), Some("newer"));
        configure("export PROXY=new");
        assert!(env.refresh(long, Duration::ZERO, current).await);
        // 这次没要到，之前的接着用
        for config in ["exit 1", "exec sleep 30"] {
            configure(config);
            assert!(!env.refresh(short, Duration::ZERO, current).await);
            assert_eq!(proxy().await.as_deref(), Some("new"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
