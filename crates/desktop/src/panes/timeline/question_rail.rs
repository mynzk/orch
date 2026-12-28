//! 对话左边缘的提问导航：每个问题一根短横条。鼠标停上去显示问题和回答的开头，
//! 点一下跳到那个问题；当前正在看的那个问题颜色更深。
use super::transcript::Block;
use super::*;

/// 每根横条占的高度。问题多到放不下时会一起压扁，保证每个都点得到
const ROW_HEIGHT: Pixels = px(12.);
/// 横条区域的宽度，也是鼠标停住的那根横条的长度加上一点余量
const RAIL_WIDTH: Pixels = px(36.);
const CARD_WIDTH: Pixels = px(320.);
const CARD_LINE_HEIGHT: Pixels = px(22.);
/// 跳到某个问题时，它上方留出的空白
const JUMP_MARGIN: Pixels = px(16.);
/// 问题的开头进入可视区顶部以下这么多之内，就算正在看它
const READING_LINE: Pixels = px(48.);
/// 卡片里最多只放得下几行，不必处理整段长文
const EXCERPT_CHARS: usize = 400;

/// 横条长度随着离鼠标的距离递减，`None` 表示鼠标不在这一列上
fn tick_width(distance: Option<usize>) -> Pixels {
    match distance {
        Some(0) => px(32.),
        Some(1) => px(22.),
        Some(2) => px(14.),
        _ => px(8.),
    }
}

/// 取开头一段，把换行和连续空白并成一个空格
fn excerpt(text: &str) -> String {
    let head: String = text.chars().take(EXCERPT_CHARS).collect();
    head.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 回答是 Markdown，卡片里只显示纯文字，去掉标题、列表、加粗和代码的标记
fn plain_excerpt(markdown: &str) -> String {
    let words: Vec<String> = excerpt(markdown)
        .split(' ')
        .map(|word| word.replace("**", "").replace('`', ""))
        .filter(|word| !word.chars().all(|c| "#-*>|".contains(c)))
        .collect();
    words.join(" ")
}

impl TimelinePane {
    /// 每个问题：是第几块内容、所属的轮次、问题原文
    pub(super) fn questions(&self, blocks: &[Block]) -> Vec<(usize, &TurnId, &str)> {
        blocks
            .iter()
            .enumerate()
            .filter_map(|(nth, block)| {
                let Block::Question(ix) = block else {
                    return None;
                };
                let item = &self.items[*ix];
                match &item.payload {
                    TimelineItemPayload::UserMessage { text, .. } => {
                        Some((nth, &item.turn_id, text.as_str()))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// 这一轮最后一段回答的开头；还没有回答时显示这一轮的状态。
    /// 按轮次找而不是往后找：排队的问题会夹在上一轮的输出中间。
    pub(super) fn answer_excerpt(&self, turn_id: &TurnId) -> String {
        self.items
            .iter()
            .rev()
            .filter(|item| &item.turn_id == turn_id)
            .find_map(|item| match &item.payload {
                TimelineItemPayload::AssistantText { text, .. } => {
                    Some(plain_excerpt(text)).filter(|text| !text.is_empty())
                }
                _ => None,
            })
            .or_else(|| self.turns.iter().find(|t| &t.id == turn_id).map(|t| self.turn_label(t)))
            .unwrap_or_default()
    }

    /// 正在看的是第几个问题
    pub(super) fn current_question(&self, questions: &[(usize, &TurnId, &str)]) -> usize {
        let last = questions.len().saturating_sub(1);
        if self.follow_bottom {
            return last;
        }
        let line = self.scroll_handle.bounds().top() - self.scroll_handle.offset().y + READING_LINE;
        questions
            .iter()
            .rposition(|(ix, ..)| {
                self.scroll_handle
                    .bounds_for_item(*ix)
                    .is_some_and(|bounds| bounds.top() <= line)
            })
            .unwrap_or(0)
    }

    fn jump_to_block(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(target) = self.scroll_handle.bounds_for_item(ix) else {
            return;
        };
        let top = self.scroll_handle.bounds().top();
        let mut offset = self.scroll_handle.offset();
        offset.y = (top + JUMP_MARGIN - target.top())
            .clamp(-self.scroll_handle.max_offset().y, px(0.));
        self.scroll_handle.set_offset(offset);
        // 停在这里，任务还在输出也不要被拉回底部
        self.follow_bottom = false;
        cx.notify();
    }

    pub(super) fn render_question_rail(
        &self,
        blocks: &[Block],
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let questions = self.questions(blocks);
        if questions.is_empty() {
            return None;
        }
        let current = self.current_question(&questions);
        let hovered = self.hovered_question;
        let foreground = cx.theme().foreground;
        let dimmed = cx.theme().muted_foreground.opacity(0.4);

        let ticks: Vec<_> = questions
            .iter()
            .enumerate()
            .map(|(nth, &(block_ix, turn_id, text))| {
                let is_hovered = hovered == Some(nth);
                let color = if is_hovered || nth == current { foreground } else { dimmed };
                h_flex()
                    .id(("question-tick", nth))
                    .test_support()
                    .role(Role::Button)
                    .aria_label(format!("跳到问题：{}", excerpt(text)))
                    .aria_selected(nth == current)
                    .relative()
                    .w_full()
                    .h(ROW_HEIGHT)
                    .min_h_0()
                    .items_center()
                    .cursor_pointer()
                    .on_hover(cx.listener(move |this, inside: &bool, _, cx| {
                        if *inside {
                            this.hovered_question = Some(nth);
                        } else if this.hovered_question == Some(nth) {
                            // 已经移到另一根上时，不要把它的状态清掉
                            this.hovered_question = None;
                        }
                        cx.notify();
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.jump_to_block(block_ix, cx)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .h(px(2.))
                            .w(tick_width(hovered.map(|h| h.abs_diff(nth))))
                            .rounded_full()
                            .bg(color),
                    )
                    .when(is_hovered, |el| {
                        el.child(self.render_question_card(text, turn_id, cx))
                    })
            })
            .collect();

        // 只占内容栏左边的空白。窗口窄、空白不够时缩到贴边，不盖住文字
        Some(
            h_flex()
                .absolute()
                .inset_0()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w(COLUMN_PADDING)
                        .h_full()
                        .child(div().w(px(16.)).min_w(px(4.)))
                        .child(
                            v_flex()
                                .w(RAIL_WIDTH)
                                .min_w_0()
                                .h_full()
                                .py_4()
                                .justify_center()
                                .children(ticks),
                        ),
                )
                .child(div().w(COLUMN_WIDTH - COLUMN_PADDING * 2.))
                .child(div().flex_1().min_w(COLUMN_PADDING)),
        )
    }

    /// 横条右边的卡片：问题，加上回答的开头
    fn render_question_card(&self, question: &str, turn_id: &TurnId, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let card = v_flex()
            .id("question-card")
            .test_support()
            .aria_label(excerpt(question))
            .w(CARD_WIDTH)
            .p_4()
            .gap_1p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .text_sm()
            .shadow_lg()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    // 不裁剪：省略号的位置也是估算的，可能超出几个像素，留给内边距
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(excerpt(question)),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    // 正好露出三行。不用 line_clamp：它按估算的字宽截断，中文的最后一行会超出右边界
                    .line_height(CARD_LINE_HEIGHT)
                    .max_h(CARD_LINE_HEIGHT * 3.)
                    .overflow_hidden()
                    .child(self.answer_excerpt(turn_id)),
            );
        div()
            .absolute()
            .left(RAIL_WIDTH + px(12.))
            .top(relative(0.5))
            .size_0()
            .child(deferred(
                anchored()
                    .anchor(Anchor::LeftCenter)
                    .snap_to_window_with_margin(px(8.))
                    .child(card),
            ))
    }
}
