//! 输入框右下角的圆环：上下文窗口用了多少。鼠标停上去看百分比，点开（或按 ⌘U）看具体用量。
use agent_protocol::ContextUsage;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::progress::{Progress, ProgressCircle};

use super::*;

/// 用到这么多时圆环变黄、变红，提醒快满了
const WARN_PERCENT: f32 = 80.;
const FULL_PERCENT: f32 = 95.;

/// 「850」「25.4k」「258k」「1M」
fn format_tokens(tokens: u64) -> String {
    let short = |value: f64, unit: &str| {
        // 三位数以上时小数没有意义
        let digits = if value < 99.95 { 1 } else { 0 };
        let number = format!("{value:.digits$}");
        format!("{}{unit}", number.strip_suffix(".0").unwrap_or(&number))
    };
    match tokens {
        0..1_000 => tokens.to_string(),
        // 再大一点四舍五入就成了 1000k
        1_000..999_500 => short(tokens as f64 / 1e3, "k"),
        _ => short(tokens as f64 / 1e6, "M"),
    }
}

/// 鼠标停在圆环上时的提示
fn summary(usage: Option<ContextUsage>) -> String {
    match usage.map(|usage| (usage.percent(), usage.tokens)) {
        Some((Some(percent), _)) => format!("上下文窗口已使用 {percent:.0}% (⌘U)"),
        Some((None, tokens)) => format!("上下文已使用 {} token (⌘U)", format_tokens(tokens)),
        None => "上下文窗口用量 (⌘U)".into(),
    }
}

/// 面板里的数字，以及数字还不完整时的说明
fn details(usage: Option<ContextUsage>) -> (String, Option<&'static str>) {
    let Some(usage) = usage else {
        return ("—".into(), Some("Agent 下次回答时开始统计"));
    };
    let used = format_tokens(usage.tokens);
    match (usage.window, usage.percent()) {
        (Some(window), Some(percent)) => {
            (format!("{used} / {} ({percent:.0}%)", format_tokens(window)), None)
        }
        _ => (used, Some("这一轮结束后才知道窗口有多大")),
    }
}

impl TimelinePane {
    /// 打开或收起用量面板。新建任务页没有圆环，也就没有面板
    pub fn toggle_context_panel(&mut self, cx: &mut Context<Self>) {
        self.context_open = !self.context_open && self.session.is_some();
        cx.notify();
    }

    pub(super) fn render_context_meter(&self, usage: Option<ContextUsage>, cx: &mut Context<Self>) -> Popover {
        let percent = usage.and_then(|usage| usage.percent()).unwrap_or(0.);
        let color = match percent {
            FULL_PERCENT.. => cx.theme().danger,
            WARN_PERCENT.. => cx.theme().warning,
            _ => cx.theme().blue,
        };
        // 刚开始用时也留一小段看得见的弧
        let arc = if percent > 0. { percent.max(4.) } else { 0. };
        Popover::new("context-panel")
            .anchor(Anchor::BottomRight)
            .open(self.context_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.context_open = *open;
                cx.notify();
            }))
            .trigger(
                Button::new("context-meter")
                    .ghost()
                    .xsmall()
                    .tooltip(summary(usage))
                    .child(ProgressCircle::new("context-ring").size(px(14.)).color(color).value(arc)),
            )
            .content(move |_, _, cx| {
                let muted = cx.theme().muted_foreground;
                let (value, note) = details(usage);
                v_flex()
                    .w(px(260.))
                    .gap_2()
                    .text_sm()
                    .child(
                        h_flex()
                            .justify_between()
                            .child("上下文窗口")
                            .child(div().text_color(muted).child(value)),
                    )
                    .child(Progress::new("context-bar").h(px(6.)).color(color).value(arc))
                    .when_some(note, |el, note| el.child(div().text_xs().text_color(muted).child(note)))
            })
    }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::TestAppContext;

    use super::super::tests::{scratch_dir, session};
    use super::*;

    #[test]
    fn usage_reads_naturally() {
        let texts = [0, 999, 1_000, 16_255, 99_949, 99_950, 258_400, 999_499, 999_500, 1_000_000, 1_250_000]
            .map(format_tokens);
        assert_eq!(
            texts,
            ["0", "999", "1k", "16.3k", "99.9k", "100k", "258k", "999k", "1M", "1M", "1.2M"]
        );

        let usage = |tokens, window| Some(ContextUsage { tokens, window });
        assert_eq!(summary(usage(250_300, Some(1_000_000))), "上下文窗口已使用 25% (⌘U)");
        assert_eq!(details(usage(250_300, Some(1_000_000))), ("250k / 1M (25%)".into(), None));
        // 超出窗口时按用满算
        assert_eq!(summary(usage(300_000, Some(200_000))), "上下文窗口已使用 100% (⌘U)");
        // 数据不全时只说知道的
        assert_eq!(summary(usage(16_255, None)), "上下文已使用 16.3k token (⌘U)");
        assert_eq!(details(usage(16_255, None)).0, "16.3k");
        assert!(details(usage(16_255, None)).1.is_some());
        assert_eq!(summary(None), "上下文窗口用量 (⌘U)");
        assert!(details(None).1.is_some());
    }

    #[gpui_kit::test]
    fn the_ring_follows_the_task_and_opens_a_panel(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let ring = |cx: &mut TestAppContext, click: bool| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                if click {
                    window.click("context-meter", cx);
                    window.render_frame(cx);
                }
                window.try_find("context-meter").and_then(|el| el.label().map(str::to_string))
            })
            .unwrap()
        };

        // 新建任务页没有圆环，快捷键也不起作用
        assert_eq!(ring(cx, false), None);
        pane.update(cx, |pane, cx| pane.toggle_context_panel(cx));
        assert!(!pane.read_with(cx, |pane, _| pane.context_open));

        let mut task = session();
        pane.update(cx, |pane, cx| pane.set_session_snapshot(Some(task.clone()), vec![], vec![], cx));
        assert_eq!(ring(cx, false).unwrap(), "上下文窗口用量 (⌘U)");
        task.context_usage = Some(ContextUsage { tokens: 50_000, window: Some(200_000) });
        pane.update(cx, |pane, cx| pane.update_session_meta(task, cx));
        assert_eq!(ring(cx, false).unwrap(), "上下文窗口已使用 25% (⌘U)");

        ring(cx, true);
        assert!(pane.read_with(cx, |pane, _| pane.context_open));
        pane.update(cx, |pane, cx| pane.toggle_context_panel(cx));
        assert!(!pane.read_with(cx, |pane, _| pane.context_open));
    }
}
