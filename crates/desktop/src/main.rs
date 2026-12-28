mod bridge;
mod file_types;
mod icons;
mod panes;
mod settings;
mod task_alerts;
mod workspace;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use agent_client::{ClientConfig, DaemonClient};
use agent_protocol::SessionId;
use gpui_kit::component::TitleBar;
use gpui_kit::*;
use tracing_subscriber::EnvFilter;

use crate::panes::sidebar::CancelRename;
use crate::settings::{CloseSettings, DesktopSettings};
use crate::workspace::{
    CancelActiveTurn, FocusComposer, NewTask, OpenSettings, ToggleContextPanel, WorkspaceView,
    HEADER_HEIGHT,
};

actions!(agent_orch, [Quit, CloseWindow]);

/// 应用在菜单栏和「退出」菜单项里显示的名字，与打包脚本里的 APP_NAME 保持一致
const APP_NAME: &str = "Agent Orch";
/// 与打包脚本里的 BUNDLE_ID 保持一致
const APP_ID: &str = "dev.agent-orch.desktop";

/// 关闭窗口不结束程序：把应用藏起来，点 Dock 图标（或再次打开应用）时系统会原样显示回来，
/// 输入到一半的内容、正在看的任务都还在。真正结束程序只有「退出」（⌘Q）。
/// 其他平台没有 Dock 这类入口，关掉唯一的窗口就是退出。
fn close_window(cx: &mut App) {
    if cfg!(target_os = "macos") {
        cx.hide();
    } else {
        cx.quit();
    }
}

/// 从访达 / Dock 启动的 .app 拿不到终端里的环境：PATH 只有系统目录，找不到装在用户目录下的
/// claude、codex，也没有在 shell 配置里设置的代理等变量。这里向登录 shell 要一份完整环境。
/// daemon 由本进程拉起，会继承这份环境。
///
/// 必须在创建任何线程之前调用（修改进程环境变量不是线程安全的）。
#[cfg(unix)]
fn adopt_login_shell_env() {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    // 从终端启动时环境本来就是完整的，不去动它
    let in_bundle = std::env::current_exe()
        .is_ok_and(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS/"));
    if !in_bundle {
        return;
    }

    const MARK: &str = "__AGENT_ORCH_ENV__";
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    // -i 让 shell 读交互式配置（很多人的 PATH 写在 .zshrc 里）；配置文件可能往标准输出打印别的
    // 内容，所以用标记把环境包起来。`env -0` 以 NUL 分隔，变量值里有换行也不会解析错。
    let script = format!("echo {MARK}; /usr/bin/env -0; echo {MARK}");
    let Ok(mut child) = Command::new(&shell)
        .args(["-ilc", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    // 另起线程读输出。shell 配置卡死、或它拉起的后台进程一直占着管道不放时，
    // 最多等 5 秒就放弃，不能让应用因此打不开。
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    let out = String::from_utf8_lossy(&out);

    let vars = shell_env_to_adopt(&out, MARK, |name| std::env::var(name).ok());
    for (name, value) in vars {
        // SAFETY: main 的第一件事就是调用本函数，此时还没有别的线程在读写环境变量。
        // 上面那个读输出的线程只碰管道；而且能走到这里说明它已经把结果交回来了。
        unsafe { std::env::set_var(name, value) };
    }
}

/// 从登录 shell 打印的环境里挑出要采用的变量。
/// 已经有值的变量保持不变（启动方显式传入的优先）；PATH 例外，要合并：
/// shell 里的目录在前，当前 PATH 里多出来的目录接在后面。
#[cfg(unix)]
fn shell_env_to_adopt(
    shell_output: &str,
    mark: &str,
    current: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    // 这些变量描述的是那个临时 shell 自己，不属于用户环境
    const SKIP: [&str; 4] = ["PWD", "OLDPWD", "SHLVL", "_"];
    let Some(body) = shell_output.split(mark).nth(1) else {
        return Vec::new();
    };
    body.split('\0')
        .filter_map(|entry| entry.trim_start_matches('\n').split_once('='))
        .filter(|(name, _)| !name.is_empty() && !SKIP.contains(name))
        .filter_map(|(name, value)| match (name, current(name)) {
            ("PATH", Some(existing)) => {
                let mut dirs: Vec<&str> = value.split(':').filter(|d| !d.is_empty()).collect();
                for dir in existing.split(':').filter(|d| !d.is_empty()) {
                    if !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
                let merged = dirs.join(":");
                (merged != existing).then(|| (name.to_string(), merged))
            }
            (_, Some(_)) => None,
            (_, None) => Some((name.to_string(), value.to_string())),
        })
        .collect()
}

/// 全局快捷键。写法不对时框架会直接崩溃，所以单独放出来让测试先建一遍
fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("cmd-l", FocusComposer, Some("Workspace")),
        KeyBinding::new("ctrl-l", FocusComposer, Some("Workspace")),
        KeyBinding::new("escape", CancelActiveTurn, Some("Workspace")),
        KeyBinding::new("cmd-n", NewTask, Some("Workspace")),
        KeyBinding::new("ctrl-n", NewTask, Some("Workspace")),
        KeyBinding::new("cmd-,", OpenSettings, Some("Workspace")),
        KeyBinding::new("ctrl-,", OpenSettings, Some("Workspace")),
        KeyBinding::new("cmd-u", ToggleContextPanel, Some("Workspace")),
        KeyBinding::new("ctrl-u", ToggleContextPanel, Some("Workspace")),
        KeyBinding::new("escape", CloseSettings, Some("Settings")),
        KeyBinding::new("escape", CancelRename, Some("TaskRename")),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
    ]
}

fn main() -> anyhow::Result<()> {
    #[cfg(unix)]
    adopt_login_shell_env();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let tokio_rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );

    let config = ClientConfig {
        client_name: "gpui-desktop".into(),
        ..Default::default()
    };
    // daemon 与桌面端同机运行，粘贴的图片落在共享数据目录里，按路径传给 daemon
    let attachments_dir = config.data_dir.join("attachments");
    let desktop_settings = DesktopSettings::load(&config.data_dir);
    let client = {
        let _guard = tokio_rt.enter();
        DaemonClient::start(config)
    };

    gpui_kit::application()
        .with_assets(icons::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // 系统通知要靠它知道是哪个应用发的
            cx.set_app_identity(APP_ID, APP_NAME);
            panes::model_picker::init(cx);
            cx.set_global(desktop_settings.clone());

            cx.bind_keys(key_bindings());
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_action(|_: &CloseWindow, cx| close_window(cx));
            // 第一个菜单是应用菜单，系统用应用名作标题
            cx.set_menus(vec![
                Menu::new(APP_NAME).items([
                    MenuItem::action("设置…", OpenSettings),
                    MenuItem::separator(),
                    MenuItem::action(format!("退出 {APP_NAME}"), Quit),
                ]),
                Menu::new("窗口").items([MenuItem::action("关闭窗口", CloseWindow)]),
            ]);

            // 应用没开着时点了某个任务的通知，系统会先打开应用，启动一完成就把这次点击送过来，
            // 那时窗口还没建好。先记下是哪个任务，窗口建好后由它自己接手
            let clicked_alert = Rc::new(RefCell::new(None));
            cx.on_system_notification_response({
                let clicked_alert = clicked_alert.clone();
                move |response, _| {
                    clicked_alert.replace(Some(SessionId(response.tag.into())));
                }
            });

            let bounds = Bounds::centered(None, size(px(1360.), px(860.)), cx);
            // 自绘标题栏：侧边栏通顶，红绿灯悬浮在侧边栏左上角并与标题栏垂直居中
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    traffic_light_position: Some(point(px(16.), (HEADER_HEIGHT - px(14.)) / 2.)),
                    ..TitleBar::title_bar_options()
                }),
                ..TitleBar::window_options()
            };

            let client_c = client.clone();
            let rt_c = tokio_rt.clone();
            let attachments_dir = attachments_dir.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                // 点窗口左上角的关闭按钮同样只是藏起来，返回 false 表示不销毁窗口
                if cfg!(target_os = "macos") {
                    window.on_window_should_close(cx, |_, cx| {
                        close_window(cx);
                        false
                    });
                }
                // 按保存的外观偏好设置主题；选了「跟随系统」时，系统切换深浅色后跟着变
                settings::apply_appearance(window, cx);
                window
                    .observe_window_appearance(settings::apply_appearance)
                    .detach();
                let clicked_alert = clicked_alert.take();
                cx.new(|cx| {
                    WorkspaceView::new(client_c, rt_c, attachments_dir, clicked_alert, window, cx)
                })
            })
            .detach();

            cx.activate(true);
        });

    Ok(())
}
#[cfg(all(test, unix))]
mod tests {
    use super::{key_bindings, shell_env_to_adopt};

    #[test]
    fn every_shortcut_is_written_in_a_form_the_framework_accepts() {
        assert!(!key_bindings().is_empty());
    }

    #[test]
    fn login_shell_env_fills_gaps_and_extends_path() {
        // rc 文件在标记前后都打印了杂项；变量值里带换行
        let out = "motd line\n__MARK__\nPATH=/Users/me/.local/bin:/usr/bin\0HTTP_PROXY=http://127.0.0.1:7890\0\
HOME=/Users/other\0MULTI=a\nb\0PWD=/Users/me\0SHLVL=2\0__MARK__\nbye\n";
        let current = |name: &str| match name {
            "PATH" => Some("/usr/bin:/bin:/custom".to_string()),
            "HOME" => Some("/Users/me".to_string()),
            _ => None,
        };
        let mut vars = shell_env_to_adopt(out, "__MARK__", current);
        vars.sort();
        assert_eq!(
            vars,
            [
                ("HTTP_PROXY".to_string(), "http://127.0.0.1:7890".to_string()),
                ("MULTI".to_string(), "a\nb".to_string()),
                // shell 的目录在前，当前环境里多出来的接在后面，不重复
                ("PATH".to_string(), "/Users/me/.local/bin:/usr/bin:/bin:/custom".to_string()),
            ]
        );

        // shell 没跑起来或输出里没有标记：什么都不改
        assert!(shell_env_to_adopt("garbage", "__MARK__", current).is_empty());
        // PATH 已经包含 shell 的全部目录且顺序一致：不重复设置
        let same = "__MARK__\nPATH=/usr/bin:/bin\0__MARK__";
        assert!(shell_env_to_adopt(same, "__MARK__", |_| Some("/usr/bin:/bin".into())).is_empty());
    }
}
