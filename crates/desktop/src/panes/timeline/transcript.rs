//! 对话内容的排版。同一轮的内容放在一起：先是问题，然后是 Agent 做的事和说的话。
//!
//! - 正文之间连续的思考和工具调用并成一组，只占一行；正在进行的那一组自动展开。
//! - 一轮结束后，最后的回答之前的过程都收进「用时 …」那条线里，点一下展开。
//! - 回答下面列出这一轮改动的文件，以及复制按钮和结束时间。
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::clipboard::Clipboard;

use super::activity::{clip, details, summarise, Activity, ActivityKind, ActivityState, Detail, EditDiff};
use super::*;

/// 改动的文件超过这么多个时，先只列出这么多
const FILES_PREVIEW: usize = 3;
/// 一步活动展开后，内容最多占这么高，再多就在里面滚动
const DETAIL_HEIGHT: Pixels = px(320.);
/// 正在进行的思考只露出最后这么高
const THINKING_PEEK_HEIGHT: Pixels = px(160.);
const DETAIL_LINE_HEIGHT: Pixels = px(18.);
/// 展开或收起之后这段时间里不自动滚到底：内容是陆续撑高的，刚点完时可能看起来就在底部
const HOLD_AFTER_TOGGLE: Duration = Duration::from_millis(400);

/// 对话里从上到下的一块，也是滚动区域的一个子元素。数字是 `items` 或 `turns` 里的下标
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Block {
    Question(usize),
    /// 一轮的状态或用时；`folds` 表示有过程可以展开
    Divider { turn: usize, folds: bool, open: bool },
    /// 连续的几步活动；`live` 表示正在进行
    Activities { items: Vec<usize>, live: bool },
    /// 正文、提示，或者等待处理的审批
    Item(usize),
    Working { turn: usize },
    /// 回答的结尾：改动的文件、复制、时间。`answer` 是复制的那几段正文
    Footer { turn: usize, answer: Vec<usize> },
}

fn is_active(status: TurnStatus) -> bool {
    matches!(status, TurnStatus::Running | TurnStatus::WaitingApproval)
}

fn is_finished(status: TurnStatus) -> bool {
    matches!(status, TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Cancelled)
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// 「5 分钟 57 秒」。`minute` 是分钟的叫法：句子里用「分钟」，不断跳动的计时用「分」
pub(super) fn format_duration(ms: i64, minute: &str) -> String {
    let secs = ((ms + 500) / 1000).max(1);
    match (secs / 3600, secs % 3600 / 60, secs % 60) {
        (0, 0, s) => format!("{s} 秒"),
        (0, m, 0) => format!("{m} {minute}"),
        (0, m, s) => format!("{m} {minute} {s} 秒"),
        (h, 0, _) => format!("{h} 小时"),
        (h, m, _) => format!("{h} 小时 {m} {minute}"),
    }
}

/// 今天的只写几点几分，更早的带上日期
fn format_time(at_ms: i64, now_ms: i64, tz: &jiff::tz::TimeZone) -> String {
    let local = |ms| jiff::Timestamp::from_millisecond(ms).ok().map(|ts| tz.to_datetime(ts));
    let (Some(at), Some(now)) = (local(at_ms), local(now_ms)) else {
        return String::new();
    };
    let time = format!("{:02}:{:02}", at.hour(), at.minute());
    if at.date() >= now.date() {
        time
    } else if Some(at.date()) == now.date().yesterday().ok() {
        format!("昨天 {time}")
    } else if at.year() == now.year() {
        format!("{}月{}日 {time}", at.month(), at.day())
    } else {
        format!("{}年{}月{}日 {time}", at.year(), at.month(), at.day())
    }
}

/// 点一下展开或收起的箭头
fn chevron(open: bool, color: Hsla) -> Icon {
    Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight })
        .xsmall()
        .text_color(color)
}

/// 只占一行、放不下就用省略号的文字。框架截断时把中文字估窄了几个百分点，
/// 所以让它按窄一点的宽度去截，省略号才不会落到外面看不见
fn one_line(text: impl Into<SharedString>) -> Div {
    div().flex_1().min_w_0().overflow_hidden().child(
        div().w(relative(0.94)).whitespace_nowrap().text_ellipsis().child(text.into()),
    )
}

/// 按实际排版的宽度截断。用在后面要紧跟着别的东西的一行字上
fn fit(text: String, width: Pixels, window: &Window, cx: &App) -> String {
    let font_size = window.rem_size() * 0.875;
    let shape = |text: &str| {
        let run = TextRun {
            len: text.len(),
            font: font(cx.theme().font_family.clone()),
            color: cx.theme().foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window.text_system().shape_line(text.to_string().into(), font_size, &[run], None)
    };
    let line = shape(&text);
    if line.width <= width {
        return text;
    }
    let end = line.index_for_x(width - shape("…").width).unwrap_or(0);
    format!("{}…", text[..end].trim_end())
}

fn stat(additions: usize, deletions: usize, cx: &App) -> Div {
    h_flex()
        .flex_shrink_0()
        .gap_1p5()
        .child(div().text_color(cx.theme().success).child(format!("+{additions}")))
        .child(div().text_color(cx.theme().danger).child(format!("-{deletions}")))
}

/// 一轮里连着说完的一段：从哪条「后台的事情结束了」之后开始，为空时是第一段
pub(super) type Segment = (TurnId, Option<ItemId>);

impl TimelinePane {
    fn is_text(&self, block: &Block) -> bool {
        matches!(block, Block::Item(ix)
            if matches!(self.items[*ix].payload, TimelineItemPayload::AssistantText { .. }))
    }

    /// 报错，以及「Agent 不记得前面的对话了」这类提醒
    fn must_see(&self, block: &Block) -> bool {
        matches!(block, Block::Item(ix)
            if matches!(&self.items[*ix].payload,
                TimelineItemPayload::SystemNotice { level, .. } if level == "error" || level == "warn"))
    }

    /// 后台的事情结束了，Agent 从这里起接着说
    fn resumes(&self, block: &Block) -> bool {
        matches!(block, Block::Item(ix)
            if matches!(&self.items[*ix].payload, TimelineItemPayload::SystemNotice { level, .. } if level == "background"))
    }

    /// 现在应该显示的内容，从上到下
    pub(super) fn blocks(&self) -> Vec<Block> {
        // 排队的问题会夹在上一轮的输出中间，所以按轮次归拢，而不是照搬先后顺序
        let mut rounds: Vec<(&TurnId, Vec<usize>)> = Vec::new();
        let mut round_of: HashMap<&TurnId, usize> = HashMap::new();
        for (ix, item) in self.items.iter().enumerate() {
            let nth = *round_of.entry(&item.turn_id).or_insert_with(|| {
                rounds.push((&item.turn_id, Vec::new()));
                rounds.len() - 1
            });
            rounds[nth].1.push(ix);
        }
        let turn_of: HashMap<&TurnId, usize> =
            self.turns.iter().enumerate().map(|(ix, turn)| (&turn.id, ix)).collect();

        let mut blocks = Vec::new();
        for (turn_id, items) in rounds {
            let turn = turn_of.get(turn_id).copied();
            let status = turn.map(|ix| self.turns[ix].status);
            let active = status.is_some_and(is_active);

            let mut body: Vec<Block> = Vec::new();
            let mut waiting = Vec::new();
            for ix in items {
                match &self.items[ix].payload {
                    TimelineItemPayload::UserMessage { .. } => blocks.push(Block::Question(ix)),
                    // 还没有字的正文什么也显示不出来，不要因为它把前后的活动拆成两组
                    TimelineItemPayload::AssistantText { text, .. } if text.trim().is_empty() => {}
                    // 要用户处理的审批单独成一块放在最后，不会随活动一起收起来
                    TimelineItemPayload::ApprovalRequest {
                        decision: ApprovalDecision::Pending, ..
                    } if active => waiting.push(Block::Item(ix)),
                    TimelineItemPayload::Thinking { .. }
                    | TimelineItemPayload::ToolCall { .. }
                    | TimelineItemPayload::ApprovalRequest { .. } => match body.last_mut() {
                        Some(Block::Activities { items, .. }) => items.push(ix),
                        _ => body.push(Block::Activities { items: vec![ix], live: false }),
                    },
                    _ => body.push(Block::Item(ix)),
                }
            }

            let (Some(turn), Some(status)) = (turn, status) else {
                blocks.extend(body);
                continue;
            };
            if status == TurnStatus::Queued {
                blocks.push(Block::Divider { turn, folds: false, open: false });
            }
            // 后台的事情结束后又接着说的话，前后各算一段。正在进行的只是最后一段，前面的都说完了
            let mut current = if is_finished(status) {
                Vec::new()
            } else {
                body.split_off(body.iter().rposition(|block| self.resumes(block)).map_or(0, |ix| ix + 1))
            };
            if let (true, Some(Block::Activities { live, .. })) = (active, current.last_mut()) {
                *live = true;
            }

            // 回答是最后连续的几段正文，它之前的都是过程。没有正文时全部算过程。每一段各有各的回答，都要留着
            let mut stays: Vec<bool> = Vec::with_capacity(body.len());
            let mut open: Vec<bool> = Vec::with_capacity(body.len());
            let mut answer: Vec<usize> = Vec::new();
            let mut segment = (turn_id.clone(), None);
            for part in body.split_inclusive(|block| self.resumes(block)) {
                let last_text = part.iter().rposition(|block| self.is_text(block));
                let answer_start = last_text.map_or(part.len(), |last| {
                    part[..last].iter().rposition(|block| !self.is_text(block)).map_or(0, |ix| ix + 1)
                });
                stays.extend(part.iter().enumerate().map(|(ix, block)| {
                    ix >= answer_start || self.must_see(block) || self.resumes(block)
                }));
                answer.extend(part[answer_start..].iter().filter_map(|block| match block {
                    Block::Item(ix) if self.is_text(block) => Some(*ix),
                    _ => None,
                }));
                let kept = self.open_turns.contains(turn_id) || self.kept_open.contains(&segment);
                open.resize(stays.len(), kept);
                if let Some(Block::Item(ix)) = part.last() {
                    segment.1 = Some(self.items[*ix].id.clone());
                }
            }
            let folds = stays.contains(&false);
            if folds || (is_finished(status) && status != TurnStatus::Completed) {
                // 有原本会收起来的正显示着，才算展开
                let open = stays.iter().zip(&open).any(|(stays, open)| !stays && *open);
                blocks.push(Block::Divider { turn, folds, open });
            }
            for ((block, stays), open) in body.into_iter().zip(stays).zip(open) {
                if open || stays {
                    blocks.push(block);
                }
            }
            if !is_finished(status) {
                blocks.extend(current);
                blocks.extend(waiting);
                if active {
                    blocks.push(Block::Working { turn });
                }
                continue;
            }
            if !answer.is_empty() || self.turns[turn].changes.is_some() {
                blocks.push(Block::Footer { turn, answer });
            }
        }
        blocks
    }

    /// 这一轮真正开始的时间。排队的指令要等前面几轮结束，等待的时间不算
    fn started_at(&self, turn: &Turn) -> i64 {
        if let Some(at) = turn.started_at_ms {
            return at;
        }
        // 旧版 daemon 不说，按前面几轮都结束的时候算
        self.turns
            .iter()
            .filter(|other| other.id != turn.id && other.created_at_ms <= turn.created_at_ms)
            .filter_map(|other| other.finished_at_ms)
            .filter(|&end| turn.finished_at_ms.is_none_or(|own_end| end <= own_end))
            .fold(turn.created_at_ms, i64::max)
    }

    /// 一轮的状态或用时
    pub(super) fn turn_label(&self, turn: &Turn) -> String {
        let spent = turn
            .finished_at_ms
            .map(|end| format!("用时 {}", format_duration(end - self.started_at(turn), "分钟")));
        let state = match turn.status {
            TurnStatus::Queued if self.queue_held() => "已暂停",
            TurnStatus::Queued => "排队中",
            TurnStatus::Running => "运行中…",
            TurnStatus::WaitingApproval => &format!("{}…", self.waiting_for(turn)),
            TurnStatus::Completed => return spent.unwrap_or_else(|| "已完成".into()),
            TurnStatus::Failed => "失败",
            TurnStatus::Cancelled => "已停止",
        };
        match spent {
            Some(spent) if is_finished(turn.status) => format!("{state} · {spent}"),
            _ => state.to_string(),
        }
    }

    /// 停下来是在等用户做什么
    fn waiting_for(&self, turn: &Turn) -> &'static str {
        if self.is_proposing(turn) {
            "等你确认方案"
        } else if self.is_asking(turn) {
            "等你回答"
        } else {
            "等待审批"
        }
    }

    fn activity(&self, ix: usize) -> Option<Activity> {
        let item = &self.items[ix];
        let active = self.turns.iter().any(|t| t.id == item.turn_id && is_active(t.status));
        Activity::of(&item.payload, active)
    }

    fn is_group_open(&self, items: &[usize], live: bool) -> bool {
        self.toggled.get(&self.items[items[0]].id).copied().unwrap_or(live)
    }

    fn is_live_thinking(activity: &Activity) -> bool {
        activity.kind == ActivityKind::Thinking && activity.state == ActivityState::Running
    }

    fn is_row_open(&self, ix: usize, activity: &Activity) -> bool {
        let id = &self.items[ix].id;
        self.row_toggled.get(id).copied().unwrap_or(Self::is_live_thinking(activity))
    }

    /// 某一轮的最后一段
    fn last_segment(&self, turn_id: &TurnId) -> Segment {
        let resumes = |item: &&TimelineItem| {
            item.turn_id == *turn_id
                && matches!(&item.payload, TimelineItemPayload::SystemNotice { level, .. } if level == "background")
        };
        (turn_id.clone(), self.items.iter().rev().find(resumes).map(|item| item.id.clone()))
    }

    /// 现在因为「正在进行」而自动展开着的：活动组、思考、一轮里的最后一段
    pub(super) fn auto_open(&self) -> (Vec<ItemId>, Vec<ItemId>, Vec<Segment>) {
        let mut groups = Vec::new();
        let mut rows = Vec::new();
        for block in self.blocks() {
            let Block::Activities { items, live: true } = block else {
                continue;
            };
            groups.push(self.items[items[0]].id.clone());
            let live = |ix: &&usize| self.activity(**ix).is_some_and(|a| Self::is_live_thinking(&a));
            rows.extend(items.iter().filter(live).map(|&ix| self.items[ix].id.clone()));
        }
        let segments = self.turns.iter().filter(|t| is_active(t.status)).map(|t| self.last_segment(&t.id));
        (groups, rows, segments.collect())
    }

    /// 用户正往上翻着看，这时自动收起会让眼前的内容突然挪走。
    /// 所以刚刚从「正在进行」变成「已结束」的保持展开。
    pub(super) fn keep_open(&mut self, before: (Vec<ItemId>, Vec<ItemId>, Vec<Segment>)) {
        let after = self.auto_open();
        let (groups, rows, segments) = before;
        for id in groups.into_iter().filter(|id| !after.0.contains(id)) {
            self.toggled.entry(id).or_insert(true);
        }
        for id in rows.into_iter().filter(|id| !after.1.contains(id)) {
            self.row_toggled.entry(id).or_insert(true);
        }
        self.kept_open.extend(segments.into_iter().filter(|segment| !after.2.contains(segment)));
    }

    /// 展开或收起了什么：停在原处，不要因为内容变长变短而滚走
    fn hold_position(&mut self, cx: &mut Context<Self>) {
        self.follow_bottom = false;
        self.hold_until = Some(std::time::Instant::now() + HOLD_AFTER_TOGGLE);
        // 收起一大段之后，本来很远的会到眼前
        self.drawn = Drawn::default();
        cx.notify();
    }

    /// 内容栏里文字能用的宽度。还没有排版过时按最宽算
    fn text_width(&self) -> Pixels {
        let pane = self.scroll_handle.bounds().size.width;
        let column = if pane > px(0.) { pane.min(COLUMN_WIDTH) } else { COLUMN_WIDTH };
        column - COLUMN_PADDING * 2.
    }

    pub(super) fn render_block(
        &self,
        block: &Block,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match block {
            Block::Question(ix) => self.render_question(&self.items[*ix], cx),
            Block::Divider { turn, folds, open } => self.render_divider(&self.turns[*turn], *folds, *open, cx),
            Block::Activities { items, live } => self.render_activities(items, *live, window, cx),
            Block::Item(ix) => self.render_item(&self.items[*ix], cx),
            Block::Working { turn } => self.render_working(&self.turns[*turn], cx),
            Block::Footer { turn, answer } => self.render_footer_row(&self.turns[*turn], answer, cx),
        }
    }

    fn render_question(&self, item: &TimelineItem, cx: &mut Context<Self>) -> AnyElement {
        let TimelineItemPayload::UserMessage { text, attachments } = &item.payload else {
            return div().into_any_element();
        };
        let border = cx.theme().border;
        let queued = self.turns.iter().any(|t| t.id == item.turn_id && t.status == TurnStatus::Queued);
        let actions = if queued {
            self.queued_actions(item, text, attachments, cx)
        } else {
            vec![self.rewind_button(item, cx)]
        };
        v_flex()
            .items_end()
            .gap_1p5()
            .when(!attachments.is_empty(), |el| {
                el.child(h_flex().gap_2().flex_wrap().justify_end().children(
                    attachments.iter().enumerate().map(|(ix, raw)| {
                        let path = PathBuf::from(raw);
                        div()
                            .id(SharedString::from(format!("att-{}-{ix}", item.id.as_str())))
                            .cursor_pointer()
                            .child(thumbnail(&path, 96., border))
                            .on_click(move |_, _, cx| cx.open_with_system(&path))
                    }),
                ))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .justify_end()
                    .children(actions)
                    .child(
                        div()
                            .max_w(relative(0.85))
                            .px_3()
                            .py_2()
                            .rounded_xl()
                            .bg(cx.theme().muted)
                            .text_sm()
                            .child(text.clone()),
                    ),
            )
            .into_any_element()
    }

    fn rewind_button(&self, item: &TimelineItem, cx: &mut Context<Self>) -> Button {
        let (session_id, turn_id) = (item.session_id.clone(), item.turn_id.clone());
        Button::new(SharedString::from(format!("rewind-{}", item.id.as_str())))
            .ghost()
            .xsmall()
            .icon(IconName::Undo2)
            .tooltip("回退到此轮之前")
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(TimelineEvent::RewindToTurn { session_id: session_id.clone(), turn_id: turn_id.clone() });
            }))
    }

    /// 还没轮到的消息，可以拿回来改，也可以不要了
    fn queued_actions(
        &self,
        item: &TimelineItem,
        text: &str,
        attachments: &[String],
        cx: &mut Context<Self>,
    ) -> Vec<Button> {
        let take = |edit: bool| {
            let (session_id, turn_id) = (item.session_id.clone(), item.turn_id.clone());
            let (prompt, attachments) = (text.to_string(), attachments.to_vec());
            cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.emit(TimelineEvent::TakeFromQueue {
                    session_id: session_id.clone(),
                    turn_id: turn_id.clone(),
                    edit: edit.then(|| Message {
                        prompt: prompt.clone(),
                        attachments: attachments.clone(),
                        sent_at: std::time::Instant::now(),
                    }),
                });
            })
        };
        let button = |name: &str| {
            Button::new(SharedString::from(format!("{name}-{}", item.turn_id.as_str()))).ghost().xsmall()
        };
        vec![
            button("edit-queued").icon(Lucide::Pencil).tooltip("放回输入框修改").on_click(take(true)),
            button("drop-queued").icon(Lucide::Trash).tooltip("不发了").on_click(take(false)),
        ]
    }

    /// 居中的一行字，两边各一条线。有过程可以展开时整行字能点
    fn render_divider(&self, turn: &Turn, folds: bool, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let label = self.turn_label(turn);
        let line = || div().flex_1().h(px(1.)).bg(cx.theme().border);
        let turn_id = turn.id.clone();
        h_flex()
            .h(px(24.))
            .gap_2p5()
            .items_center()
            .child(line())
            .child(
                h_flex()
                    .id(SharedString::from(format!("turn-{}", turn.id.as_str())))
                    .test_support()
                    .aria_label(label.clone())
                    .flex_shrink_0()
                    .gap_1()
                    .items_center()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(label)
                    .when(folds, |el| {
                        el.role(Role::Button)
                            .cursor_pointer()
                            .hover(|style| style.text_color(foreground))
                            .child(chevron(open, muted_fg))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_turns.remove(&turn_id);
                                this.kept_open.retain(|(id, _)| *id != turn_id);
                                if !open {
                                    this.open_turns.insert(turn_id.clone());
                                }
                                this.hold_position(cx);
                            }))
                    }),
            )
            .child(line())
            .into_any_element()
    }

    fn render_activities(
        &self,
        items: &[usize],
        live: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let activities: Vec<_> =
            items.iter().filter_map(|&ix| Some((ix, self.activity(ix)?))).collect();
        // 正在进行时说最近一步在做什么，做完了说总共做了什么
        let title = match activities.last() {
            Some((_, latest)) if live => latest.title(),
            _ => summarise(&activities.iter().map(|(_, a)| a.clone()).collect::<Vec<_>>()),
        };
        let open = self.is_group_open(items, live);
        let group_id = self.items[items[0]].id.clone();
        let header = h_flex()
            .id(SharedString::from(format!("activities-{}", group_id.as_str())))
            .test_support()
            .role(Role::Button)
            .aria_label(title.clone())
            .aria_expanded(open)
            .w_full()
            .h(px(26.))
            .gap_1p5()
            .items_center()
            .text_sm()
            .text_color(muted_fg)
            .cursor_pointer()
            .hover(|style| style.text_color(foreground))
            // 右边留出箭头的位置
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .child(fit(title, self.text_width() - px(24.), window, cx)),
            )
            .child(chevron(open, muted_fg).flex_shrink_0())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggled.insert(group_id.clone(), !open);
                this.hold_position(cx);
            }));
        let rows: Vec<_> = if open {
            activities.iter().map(|(ix, activity)| self.render_activity(*ix, activity, cx)).collect()
        } else {
            Vec::new()
        };
        v_flex()
            .gap_1()
            .child(header)
            .when(open, |el| {
                el.child(
                    v_flex()
                        .ml(px(6.))
                        .pl_3()
                        .pb_0p5()
                        .gap_2()
                        .border_l_1()
                        .border_color(cx.theme().border)
                        .children(rows),
                )
            })
            .into_any_element()
    }

    /// 这次修改具体改了哪些行。界面每帧都会重画，算过的留着用
    fn edit_diff(&self, item: &TimelineItem) -> Option<Rc<EditDiff>> {
        let TimelineItemPayload::ToolCall { input, .. } = &item.payload else {
            return None;
        };
        self.edit_diffs
            .borrow_mut()
            .entry(item.id.clone())
            .or_insert_with(|| EditDiff::of(input).map(Rc::new))
            .clone()
    }

    /// 展开的活动组里的一行，点一下看详情
    fn render_activity(&self, ix: usize, activity: &Activity, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, muted_fg, border, danger) =
            (theme.muted, theme.muted_foreground, theme.border, theme.danger);
        let item = &self.items[ix];
        let id = item.id.clone();
        let diff = (activity.kind == ActivityKind::Edit).then(|| self.edit_diff(item)).flatten();
        let mut details = details(&item.payload);
        if diff.is_some() {
            details.retain(|detail| !matches!(detail, Detail::Text { label: "文件", .. }));
        }
        let expandable = diff.is_some() || !details.is_empty();
        let open = expandable && self.is_row_open(ix, activity);
        let subject = match activity.kind {
            ActivityKind::Thinking if activity.subject.is_empty() => activity.title(),
            _ => activity.subject.clone(),
        };

        let row = h_flex()
            .id(SharedString::from(format!("activity-{}", id.as_str())))
            .test_support()
            .aria_label(format!("{} {subject}", activity.kind.verb()))
            .h(px(30.))
            .px_2p5()
            .gap_2()
            .items_center()
            .child(Icon::new(activity.kind.icon()).xsmall().text_color(muted_fg).flex_shrink_0())
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(activity.kind.verb()),
            )
            .child(one_line(subject).text_color(muted_fg))
            .when_some(diff.as_ref(), |el, diff| el.child(stat(diff.additions, diff.deletions, cx)))
            .map(|el| match activity.state {
                ActivityState::Running => el.child(motion::spinner(cx)),
                ActivityState::Failed if activity.kind != ActivityKind::Approval => {
                    el.child(div().flex_shrink_0().text_color(danger).child("失败"))
                }
                _ => el,
            })
            .when(expandable, |el| {
                let id = id.clone();
                el.role(Role::Button)
                    .aria_expanded(open)
                    .cursor_pointer()
                    // 裁剪不认圆角，悬停的底色要自己带上
                    .rounded_t(px(7.))
                    .when(!open, |el| el.rounded_b(px(7.)))
                    .hover(|style| style.bg(muted))
                    .child(chevron(open, muted_fg).flex_shrink_0())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.row_toggled.insert(id.clone(), !open);
                        this.hold_position(cx);
                    }))
            });

        v_flex()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .bg(muted.opacity(0.4))
            .text_xs()
            .child(row)
            .when(open, |el| {
                let body = if Self::is_live_thinking(activity) {
                    self.render_thinking_peek(item, cx)
                } else {
                    self.render_details(item, diff, details, cx)
                };
                el.child(div().border_t_1().border_color(border).child(body))
            })
            .into_any_element()
    }

    /// 正在进行的思考：只露出最后几行，新的内容从下面冒出来
    fn render_thinking_peek(&self, item: &TimelineItem, cx: &App) -> AnyElement {
        let TimelineItemPayload::Thinking { text, .. } = &item.payload else {
            return div().into_any_element();
        };
        // 露不出来的开头不必排版
        let skip = text.chars().count().saturating_sub(2000);
        let tail: String = text.chars().skip(skip).collect();
        v_flex()
            .max_h(THINKING_PEEK_HEIGHT)
            .overflow_hidden()
            .justify_end()
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .line_height(DETAIL_LINE_HEIGHT)
                    .text_color(cx.theme().muted_foreground)
                    .child(tail.trim().to_string()),
            )
            .into_any_element()
    }

    fn render_details(
        &self,
        item: &TimelineItem,
        diff: Option<Rc<EditDiff>>,
        details: Vec<Detail>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let id = item.id.as_str();
        let scroll = self.detail_scrolls.borrow_mut().entry(item.id.clone()).or_default().clone();

        let mut body = v_flex().w_full().text_color(muted_fg);
        if let Some(diff) = diff {
            let lines = diff.lines.iter().map(|(kind, text)| {
                let (bg, mark) = match kind {
                    DiffLineKind::Added => (cx.theme().success.opacity(0.14), "+"),
                    DiffLineKind::Deleted => (cx.theme().danger.opacity(0.14), "-"),
                    _ => (gpui_kit::transparent_black(), ""),
                };
                h_flex()
                    .w_full()
                    .items_start()
                    .px_3()
                    .bg(bg)
                    .child(div().w(px(14.)).flex_shrink_0().child(mark))
                    .child(div().flex_1().min_w_0().min_h(DETAIL_LINE_HEIGHT).child(text.clone()))
            });
            body = body.child(
                v_flex()
                    .py_1()
                    .font_family(mono.clone())
                    .line_height(DETAIL_LINE_HEIGHT)
                    .children(lines)
                    .when(diff.omitted > 0, |el| {
                        el.child(div().px_3().child(format!("… 还有 {} 行", diff.omitted)))
                    }),
            );
        }
        for detail in details {
            body = body.child(match detail {
                Detail::Markdown(text) => div()
                    .px_3()
                    .py_2()
                    .child(self.markdown(id, &text, cx))
                    .into_any_element(),
                Detail::Text { label, body } => v_flex()
                    .px_3()
                    .py_1p5()
                    .child(
                        h_flex()
                            .h(px(20.))
                            .justify_between()
                            .items_center()
                            .child(div().font_weight(FontWeight::MEDIUM).child(label))
                            .child(div().opacity(0.6).child(
                                Clipboard::new(SharedString::from(format!("copy-{label}-{id}")))
                                    .tooltip(format!("复制{label}"))
                                    .accessibility_label(format!("复制{label}"))
                                    .value(body.clone()),
                            )),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .line_height(DETAIL_LINE_HEIGHT)
                            .child(clip(&body)),
                    )
                    .into_any_element(),
            });
        }

        div()
            .id(SharedString::from(format!("detail-{id}")))
            .test_support()
            .max_h(DETAIL_HEIGHT)
            .overflow_y_scroll()
            .track_scroll(&scroll)
            // 里面还能滚时只滚里面；滚到头了再让整个对话接着滚
            .on_scroll(move |ev, window, cx| {
                let delta = ev.delta.pixel_delta(window.line_height()).y;
                let before = scroll.offset().y - delta;
                let room = if delta > px(0.) { -before } else { before + scroll.max_offset().y };
                if room > px(0.5) {
                    cx.stop_propagation();
                }
            })
            .child(body)
            .into_any_element()
    }

    fn render_item(&self, item: &TimelineItem, cx: &mut Context<Self>) -> AnyElement {
        match &item.payload {
            TimelineItemPayload::AssistantText { text, .. } => div()
                .text_sm()
                .child(self.markdown(item.id.as_str(), text, cx))
                .into_any_element(),
            TimelineItemPayload::ApprovalRequest { approval_id, plan: Some(plan), .. } => {
                self.render_plan(approval_id, plan, cx)
            }
            TimelineItemPayload::ApprovalRequest { approval_id, tool_name, description, questions, .. } => {
                if questions.is_empty() {
                    self.render_approval(approval_id, tool_name, description, cx)
                } else {
                    self.render_questions(approval_id, questions, cx)
                }
            }
            TimelineItemPayload::SystemNotice { level, message } => div()
                .text_xs()
                .text_color(match level.as_str() {
                    "error" => cx.theme().danger,
                    "warn" | "retrying" => cx.theme().warning,
                    _ => cx.theme().muted_foreground,
                })
                .child(message.clone())
                .into_any_element(),
            _ => div().into_any_element(),
        }
    }

    /// 等着用户决定的审批
    fn render_approval(
        &self,
        approval_id: &ApprovalId,
        tool_name: &str,
        description: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let button = |name: &str, label: &'static str, decision: ApprovalDecision| {
            let approval_id = approval_id.clone();
            Button::new(SharedString::from(format!("{name}-{}", approval_id.as_str())))
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |_, _, _, cx| {
                    let approval_id = approval_id.clone();
                    cx.emit(TimelineEvent::ResolveApproval { approval_id, reply: decision.into() });
                }))
        };
        v_flex()
            .p_3()
            .gap_2()
            .rounded_xl()
            .border_1()
            .border_color(cx.theme().info)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(Icon::new(Lucide::ShieldCheck).small())
                    .child(format!("请求使用工具：{tool_name}")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(description.to_string()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(button("allow-once", "允许本次", ApprovalDecision::AllowOnce).primary())
                    .child(
                        button("allow-sess", "始终允许", ApprovalDecision::AllowSession).secondary(),
                    )
                    .child(button("deny", "拒绝", ApprovalDecision::Deny).danger()),
            )
            .into_any_element()
    }

    /// 正在进行的一轮的最后一行：三个轮流亮起的点，和已经用了多久
    fn render_working(&self, turn: &Turn, cx: &App) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let elapsed = format_duration(now_ms() - self.started_at(turn), "分");
        let label = match turn.status {
            TurnStatus::WaitingApproval => format!("{} · {elapsed}", self.waiting_for(turn)),
            _ => format!("工作中 · {elapsed}"),
        };
        h_flex()
            .id("working")
            .test_support()
            .aria_label(label.clone())
            .h(px(22.))
            .gap_2()
            .items_center()
            .text_sm()
            .text_color(muted_fg)
            .child(motion::working_dots(cx))
            .child(label)
            .into_any_element()
    }

    fn render_footer_row(&self, turn: &Turn, answer: &[usize], cx: &mut Context<Self>) -> AnyElement {
        let texts: Vec<&str> = answer
            .iter()
            .filter_map(|&ix| match &self.items[ix].payload {
                TimelineItemPayload::AssistantText { text, .. } => Some(text.trim()),
                _ => None,
            })
            .collect();
        let time = turn
            .finished_at_ms
            .map(|at| format_time(at, now_ms(), &jiff::tz::TimeZone::system()))
            .unwrap_or_default();
        let changes = turn.changes.as_ref().map(|changes| self.render_changes(&turn.id, changes, cx));
        v_flex()
            .gap_1p5()
            .children(changes)
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .when(!texts.is_empty(), |el| {
                        // 按钮四周有留白，往左挪一点让图标和正文对齐
                        el.child(div().ml(px(-5.)).opacity(0.6).child(
                            Clipboard::new(SharedString::from(format!("copy-answer-{}", turn.id.as_str())))
                                .tooltip("复制回答")
                                .accessibility_label("复制回答")
                                .value(texts.join("\n\n")),
                        ))
                    })
                    .child(time),
            )
            .into_any_element()
    }

    /// 这一轮改动了哪些文件
    fn render_changes(&self, turn_id: &TurnId, changes: &TurnChanges, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, muted_fg, border) = (theme.muted, theme.muted_foreground, theme.border);
        let open = self.open_changes.contains(turn_id);
        let listed = if open { changes.files.len() } else { FILES_PREVIEW.min(changes.files.len()) };
        // 特别多时没有全部记下来，展开后说明一声
        let unlisted = changes.file_count - changes.files.len();
        let key = |name: &str| SharedString::from(format!("{name}-{}", turn_id.as_str()));

        let review = Button::new(key("review"))
            .outline()
            .small()
            .icon(Icon::new(Lucide::FileDiff).text_color(muted_fg))
            .label("审阅")
            .tooltip("在右侧查看这一轮的改动")
            .on_click(cx.listener({
                let turn_id = turn_id.clone();
                move |_, _, _, cx| cx.emit(TimelineEvent::ReviewTurn(turn_id.clone()))
            }));
        let files = changes.files[..listed].iter().enumerate().map(|(nth, file)| {
            h_flex()
                .h(px(30.))
                .px_3()
                .gap_3()
                .items_center()
                .child(
                    one_line(file.path.clone())
                        .id(SharedString::from(format!("changed-{}-{nth}", turn_id.as_str())))
                        .tooltip({
                            let path = file.path.clone();
                            move |window, cx| Tooltip::new(path.clone()).build(window, cx)
                        }),
                )
                .child(stat(file.additions, file.deletions, cx))
        });
        let more = (changes.file_count > FILES_PREVIEW).then(|| {
            let turn_id = turn_id.clone();
            let label = match (open, unlisted) {
                (false, _) => format!("再显示 {} 个文件", changes.file_count - FILES_PREVIEW),
                (true, 0) => "收起".to_string(),
                (true, n) => format!("收起（另有 {n} 个文件没有列出）"),
            };
            h_flex()
                .id(key("more-files"))
                .test_support()
                .role(Role::Button)
                .aria_label(label.clone())
                .h(px(34.))
                .px_3()
                .justify_between()
                .items_center()
                .border_t_1()
                .border_color(border)
                .rounded_b(px(11.))
                .cursor_pointer()
                .hover(|style| style.bg(muted))
                .child(label)
                .child(chevron(open, muted_fg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.open_changes.remove(&turn_id) {
                        this.open_changes.insert(turn_id.clone());
                    }
                    this.hold_position(cx);
                }))
        });

        v_flex()
            .id(key("changes"))
            .test_support()
            .rounded_xl()
            .border_1()
            .border_color(border)
            .bg(muted.opacity(0.4))
            .overflow_hidden()
            .text_xs()
            .child(
                h_flex()
                    .px_3()
                    .py_2p5()
                    .gap_2p5()
                    .items_center()
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .size(px(36.))
                            .items_center()
                            .justify_center()
                            .rounded_lg()
                            .bg(muted)
                            .child(Icon::new(Lucide::FileDiff).small().text_color(muted_fg)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!("更改了 {} 个文件", changes.file_count)),
                            )
                            .child(stat(changes.additions, changes.deletions, cx)),
                    )
                    .child(review),
            )
            .child(v_flex().py_0p5().border_t_1().border_color(border).children(files))
            .children(more)
            .into_any_element()
    }

    /// 往上翻着看时，输入框上方的圆形按钮：回到最新内容
    pub(super) fn render_jump_to_bottom(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        h_flex().absolute().left_0().bottom_2().w_full().justify_center().child(
            h_flex()
                .id("jump-to-bottom")
                .test_support()
                .role(Role::Button)
                .aria_label("回到底部")
                // 挡住点击，但在它上面滚动时对话照样滚
                .block_mouse_except_scroll()
                .size(px(32.))
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .shadow_sm()
                .cursor_pointer()
                .hover(|style| style.bg(theme.muted))
                .child(Icon::new(IconName::ArrowDown).small().text_color(theme.muted_foreground))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.follow_bottom = true;
                    this.hold_until = None;
                    cx.notify();
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use agent_protocol::FileChange;
    use gpui_kit::test::TestWindowExt as _;
    use serde_json::json;

    use super::super::tests::{answer, message, question, scratch_dir, session, turn};
    use super::*;
    use core::prelude::v1::test;

    fn thinking(turn: &Turn) -> TimelineItem {
        let text = "先想一想".into();
        message(turn, TimelineItemPayload::Thinking { text, is_streaming: false, duration_ms: Some(3000) })
    }

    fn bash(turn: &Turn, description: &str, status: ToolStatus) -> TimelineItem {
        message(
            turn,
            TimelineItemPayload::ToolCall {
                call_id: "c".into(),
                tool_name: "Bash".into(),
                input: json!({"command": "ls", "description": description}),
                status,
                output: Some("a.txt".into()),
            },
        )
    }

    fn approval(turn: &Turn, decision: ApprovalDecision) -> TimelineItem {
        message(
            turn,
            TimelineItemPayload::ApprovalRequest {
                approval_id: ApprovalId::new(),
                tool_name: "Bash".into(),
                description: "rm a.txt".into(),
                decision,
                questions: vec![],
                plan: None,
            },
        )
    }

    fn notice(turn: &Turn, level: &str) -> TimelineItem {
        message(
            turn,
            TimelineItemPayload::SystemNotice { level: level.into(), message: "出错了".into() },
        )
    }

    fn finished(mut turn: Turn, status: TurnStatus, at_ms: i64) -> Turn {
        turn.status = status;
        turn.finished_at_ms = Some(at_ms);
        turn
    }

    struct Fixture {
        window: WindowHandle<TimelinePane>,
        pane: Entity<TimelinePane>,
        task: Session,
        events: Rc<RefCell<Vec<TimelineEvent>>>,
    }

    impl Fixture {
        fn new(cx: &mut TestAppContext) -> Self {
            cx.update(gpui_kit::init);
            let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
            let pane = window.root(cx).unwrap();
            let events = Rc::new(RefCell::new(Vec::new()));
            cx.update(|cx| {
                let events = events.clone();
                cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| events.borrow_mut().push(ev.clone()))
                    .detach();
            });
            Self { window, pane, task: session(), events }
        }

        fn load(&self, cx: &mut TestAppContext, turns: &[&Turn], items: Vec<TimelineItem>) {
            let turns = turns.iter().map(|t| (*t).clone()).collect();
            let task = self.task.clone();
            self.pane
                .update(cx, |pane, cx| pane.set_session_snapshot(Some(task), turns, items, cx));
            self.run(cx, |_, _| {});
        }

        fn run<R>(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Window, &mut App) -> R) -> R {
            let out = cx
                .update_window(self.window.into(), |_, window, cx| {
                    window.render_frame(cx);
                    let out = f(window, cx);
                    window.render_frame(cx);
                    out
                })
                .unwrap();
            // Markdown 晚一帧才撑高
            cx.run_until_parked();
            cx.update_window(self.window.into(), |_, window, cx| window.render_frame(cx)).unwrap();
            out
        }

        fn click(&self, cx: &mut TestAppContext, id: String) {
            self.run(cx, |window, cx| window.click(SharedString::from(id), cx));
        }

        /// 界面上某个元素的文字；不在界面上时为 None
        fn label(&self, cx: &mut TestAppContext, id: String) -> Option<String> {
            self.run(cx, |window, _| {
                window.try_find(SharedString::from(id)).and_then(|el| el.label().map(Into::into))
            })
        }

        /// 用一行字表示现在从上到下显示了哪些内容
        fn outline(&self, cx: &mut TestAppContext) -> Vec<String> {
            self.pane.read_with(cx, |pane, _| {
                pane.blocks()
                    .iter()
                    .map(|block| match block {
                        Block::Question(ix) => match &pane.items[*ix].payload {
                            TimelineItemPayload::UserMessage { text, .. } => format!("问 {text}"),
                            _ => unreachable!(),
                        },
                        Block::Divider { turn, folds, .. } => {
                            let label = pane.turn_label(&pane.turns[*turn]);
                            format!("线 {label}{}", if *folds { " ›" } else { "" })
                        }
                        Block::Activities { items, live } => {
                            let mark = if *live { "进行中" } else { "" };
                            format!("组{mark} {}", items.len())
                        }
                        Block::Item(ix) => match &pane.items[*ix].payload {
                            TimelineItemPayload::AssistantText { text, .. } => format!("答 {text}"),
                            TimelineItemPayload::ApprovalRequest { .. } => "等审批".into(),
                            _ => "提示".into(),
                        },
                        Block::Working { .. } => "工作中".into(),
                        Block::Footer { answer, .. } => format!("尾 {}", answer.len()),
                    })
                    .collect()
            })
        }
    }

    #[gpui_kit::test]
    fn waiting_does_not_redraw_the_conversation(cx: &mut TestAppContext) {
        let mut ui = Fixture::new(cx);
        let redraws = Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let redraws = redraws.clone();
            cx.observe(&ui.pane, move |_, _| redraws.set(redraws.get() + 1)).detach();
        });
        // 计时每秒走一次，只看它走之前的 0.9 秒
        let redraws_while_waiting = |ui: &Fixture, cx: &mut TestAppContext| {
            redraws.set(0);
            for _ in 0..9 {
                cx.executor().advance_clock(Duration::from_millis(100));
                ui.run(cx, |window, cx| window.simulate_next_frame(cx));
            }
            redraws.get()
        };

        let creating = ui.pane.update(cx, |pane, cx| pane.start_creating("看看".into(), cx));
        ui.run(cx, |_, _| {});
        assert_eq!(redraws_while_waiting(&ui, cx), 0, "正在创建任务");
        ui.pane.update(cx, |pane, cx| pane.finish_creating(creating, cx));

        // 工具在跑、还没有输出：这一步、「工作中」和页脚都在动
        ui.task.status = SessionStatus::Running;
        let running = turn(&ui.task, "问题", TurnStatus::Running);
        ui.load(cx, &[&running], vec![question(&running), bash(&running, "跑测试", ToolStatus::Running)]);
        assert_eq!(ui.outline(cx), ["问 问题", "组进行中 1", "工作中"]);
        assert_eq!(redraws_while_waiting(&ui, cx), 0, "任务在跑");
    }

    #[gpui_kit::test]
    fn a_running_turn_groups_its_steps_and_a_finished_one_keeps_only_the_answer(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let running = turn(&ui.task, "问题", TurnStatus::Running);
        let items = vec![
            question(&running),
            thinking(&running),
            bash(&running, "看看有什么", ToolStatus::Succeeded),
            answer(&running, "先改一处"),
            bash(&running, "改文件", ToolStatus::Succeeded),
            // 还没有字的正文不会把前后拆成两组
            answer(&running, " \n"),
            bash(&running, "跑测试", ToolStatus::Running),
        ];
        let (first, last) = (items[1].id.clone(), items[4].id.clone());
        let header = |id: &ItemId| format!("activities-{}", id.as_str());
        let row = |id: &ItemId| format!("activity-{}", id.as_str());
        ui.load(cx, &[&running], items.clone());

        assert_eq!(ui.outline(cx), ["问 问题", "组 2", "答 先改一处", "组进行中 2", "工作中"]);
        // 正在进行的一组说的是最近一步，并且自动展开；前面的只说做了多少
        assert_eq!(ui.label(cx, header(&first)).unwrap(), "已执行：1 次思考 · 1 次命令");
        assert_eq!(ui.label(cx, header(&last)).unwrap(), "正在运行命令：跑测试");
        assert_eq!(ui.label(cx, row(&first)), None);
        assert_eq!(ui.label(cx, row(&last)).unwrap(), "运行 改文件");
        assert!(ui.label(cx, "working".into()).unwrap().starts_with("工作中 · "));

        // 点开前面的一组，再点开其中一步看详情
        ui.click(cx, header(&first));
        assert_eq!(ui.label(cx, row(&first)).unwrap(), "思考 用时 3 秒");
        let detail = |id: &ItemId| format!("detail-{}", id.as_str());
        let shown = |cx: &mut TestAppContext, id: String| {
            ui.run(cx, |window, _| window.try_find(SharedString::from(id)).is_some())
        };
        assert!(!shown(cx, detail(&last)));
        ui.click(cx, row(&last));
        assert!(shown(cx, detail(&last)));
        ui.click(cx, row(&last));
        assert!(!shown(cx, detail(&last)));

        // 说完最后的话、这一轮结束：过程全部收起，只留回答
        let done = finished(running.clone(), TurnStatus::Completed, 357_000);
        ui.pane.update(cx, |pane, cx| {
            pane.follow_bottom = true;
            pane.apply_stream_updates(vec![answer(&running, "改好了"), answer(&running, "测试通过")], vec![], vec![], cx);
            pane.apply_turn_updates(vec![done], cx);
        });
        assert_eq!(
            ui.outline(cx),
            ["问 问题", "线 用时 5 分钟 57 秒 ›", "答 改好了", "答 测试通过", "尾 2"]
        );
        let divider = format!("turn-{}", running.id.as_str());
        ui.click(cx, divider.clone());
        assert_eq!(
            ui.outline(cx),
            [
                "问 问题", "线 用时 5 分钟 57 秒 ›", "组 2", "答 先改一处", "组 2", "答 改好了",
                "答 测试通过", "尾 2",
            ]
        );
        ui.click(cx, divider);
        assert_eq!(ui.outline(cx).len(), 5);

        // 复制的就是留在外面的那几段回答
        let copy = format!("copy-answer-{}", running.id.as_str());
        ui.click(cx, copy);
        let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some("改好了\n\n测试通过"));
    }

    #[gpui_kit::test]
    fn a_warning_stays_in_sight_when_the_turn_folds(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let mut turn = finished(turn(&ui.task, "接着做", TurnStatus::Completed), TurnStatus::Completed, 5000);
        turn.created_at_ms = 0;
        // 「Agent 不记得前面的对话了」要一直看得到；重试过几次只是过程
        let items = |levels: &[&str]| {
            let notices = levels.iter().map(|level| notice(&turn, level));
            [question(&turn)].into_iter().chain(notices).chain([answer(&turn, "好")]).collect::<Vec<_>>()
        };
        ui.load(cx, &[&turn], items(&["warn", "info"]));
        assert_eq!(ui.outline(cx), ["问 接着做", "线 用时 5 秒 ›", "提示", "答 好", "尾 1"]);
        ui.load(cx, &[&turn], items(&["warn"]));
        assert_eq!(ui.outline(cx), ["问 接着做", "提示", "答 好", "尾 1"]);
    }

    #[gpui_kit::test]
    fn nothing_the_user_must_see_is_folded_away(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let at = |mut turn: Turn, ms| {
            turn.created_at_ms = ms;
            turn
        };
        let plain = finished(turn(&ui.task, "你好", TurnStatus::Completed), TurnStatus::Completed, 1000);
        let failed = at(turn(&ui.task, "失败的", TurnStatus::Failed), 1000);
        let failed = finished(failed, TurnStatus::Failed, 3000);
        let stopped = at(turn(&ui.task, "停掉的", TurnStatus::Cancelled), 2000);
        let stopped = finished(stopped, TurnStatus::Cancelled, 9000);
        let waiting = at(turn(&ui.task, "要审批", TurnStatus::WaitingApproval), 3000);
        let queued = at(turn(&ui.task, "排队的", TurnStatus::Queued), 4000);
        let items = vec![
            question(&plain),
            answer(&plain, "你好"),
            question(&failed),
            bash(&failed, "试试", ToolStatus::Failed),
            notice(&failed, "error"),
            question(&stopped),
            bash(&stopped, "很久", ToolStatus::Running),
            approval(&stopped, ApprovalDecision::Pending),
            question(&waiting),
            // 排队的问题夹在上一轮的输出中间，显示时放到它后面
            question(&queued),
            approval(&waiting, ApprovalDecision::AllowOnce),
            bash(&waiting, "删除", ToolStatus::Running),
            approval(&waiting, ApprovalDecision::Pending),
        ];
        let stuck = items[6].id.clone();
        ui.load(cx, &[&plain, &failed, &stopped, &waiting, &queued], items);
        assert_eq!(
            ui.outline(cx),
            [
                // 直接回答的没有过程可看，不多一条线
                "问 你好", "答 你好", "尾 1",
                "问 失败的", "线 失败 · 用时 2 秒 ›", "提示",
                // 上一轮 3000 才结束，之前都在排队，不算进用时
                "问 停掉的", "线 已停止 · 用时 6 秒 ›",
                "问 要审批", "组进行中 2", "等审批", "工作中",
                "问 排队的", "线 排队中",
            ]
        );
        assert!(ui.label(cx, "working".into()).unwrap().starts_with("等待审批 · "));

        // 停掉的那一轮里没跑完的命令，不会一直显示正在运行
        ui.click(cx, format!("turn-{}", stopped.id.as_str()));
        let header = ui.label(cx, format!("activities-{}", stuck.as_str())).unwrap();
        assert_eq!(header, "已执行：1 次命令 · 1 次审批");
    }

    #[gpui_kit::test]
    fn what_comes_after_a_background_command_does_not_hide_the_answer_before_it(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let mut turn = finished(turn(&ui.task, "构建", TurnStatus::Completed), TurnStatus::Completed, 5000);
        turn.created_at_ms = 0;
        let started = vec![
            question(&turn),
            answer(&turn, "先看看"),
            bash(&turn, "开始构建", ToolStatus::Succeeded),
            answer(&turn, "已经在后台构建"),
        ];
        let after = [
            notice(&turn, "background"),
            thinking(&turn),
            answer(&turn, "查一下结果"),
            bash(&turn, "看日志", ToolStatus::Succeeded),
            answer(&turn, "构建通过"),
        ];
        ui.load(cx, &[&turn], started.iter().cloned().chain(after.clone()).collect());
        let folded = ["问 构建", "线 用时 5 秒 ›", "答 已经在后台构建", "提示", "答 构建通过", "尾 2"];
        assert_eq!(ui.outline(cx), folded);
        ui.click(cx, format!("turn-{}", turn.id.as_str()));
        assert_eq!(ui.outline(cx).len(), folded.len() + 5);

        // 接着说的时候又出现了别的过程，还没有说出结论：前面的回答也还在
        ui.load(cx, &[&turn], started.into_iter().chain(after[..2].iter().cloned()).collect());
        ui.click(cx, format!("turn-{}", turn.id.as_str()));
        assert_eq!(ui.outline(cx), ["问 构建", "线 用时 5 秒 ›", "答 已经在后台构建", "提示", "尾 1"]);
    }

    #[gpui_kit::test]
    fn going_on_after_a_background_command_does_not_move_what_the_user_is_reading(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let done = finished(turn(&ui.task, "构建", TurnStatus::Completed), TurnStatus::Completed, 5000);
        let long = (1..=60).map(|i| format!("第 {i} 段")).collect::<Vec<_>>().join("\n\n");
        let mut items = vec![question(&done)];
        for i in 0..12 {
            items.push(answer(&done, &format!("先做 {i}")));
            items.push(bash(&done, &format!("第 {i} 步"), ToolStatus::Succeeded));
        }
        items.push(answer(&done, long.clone()));
        ui.load(cx, &[&done], items);
        let said = format!("答 {long}");
        let folded = ["问 构建", "线 用时 5 秒 ›", &said, "尾 1"];
        assert_eq!(ui.outline(cx), folded);

        // 往上翻着看回答，这时命令结束了，Agent 接着说、又说完：前面收起来的不会忽然展开
        ui.run(cx, |window, cx| window.scroll("timeline-scroll", ScrollDelta::Pixels(point(px(0.), px(300.))), cx));
        let stream = |cx: &mut TestAppContext, added: Vec<TimelineItem>| {
            ui.pane.update(cx, |pane, cx| pane.apply_stream_updates(added, vec![], vec![], cx));
            ui.run(cx, |_, _| {});
        };
        let update = |cx: &mut TestAppContext, turn: Turn| {
            ui.pane.update(cx, |pane, cx| pane.apply_turn_updates(vec![turn], cx));
            ui.run(cx, |_, _| {});
        };
        stream(cx, vec![notice(&done, "background")]);
        assert_eq!(ui.outline(cx), ["问 构建", "线 用时 5 秒 ›", &said, "提示", "尾 1"]);
        update(cx, Turn { status: TurnStatus::Running, finished_at_ms: None, ..done.clone() });
        assert_eq!(ui.outline(cx), ["问 构建", "线 运行中… ›", &said, "提示", "工作中"]);
        stream(cx, vec![bash(&done, "看日志", ToolStatus::Succeeded), answer(&done, "构建通过")]);
        assert_eq!(ui.outline(cx), ["问 构建", "线 运行中… ›", &said, "提示", "组 1", "答 构建通过", "工作中"]);
        // 正在看的这一段说完了也不收起来，前面的还是收着
        update(cx, done.clone());
        assert_eq!(ui.outline(cx), ["问 构建", "线 用时 5 秒 ›", &said, "提示", "组 1", "答 构建通过", "尾 2"]);
        // 点一下全部收起，再点一下全部展开
        ui.run(cx, |window, cx| window.scroll("timeline-scroll", ScrollDelta::Pixels(point(px(0.), px(9000.))), cx));
        let toggle = || format!("turn-{}", done.id.as_str());
        ui.click(cx, toggle());
        assert_eq!(ui.outline(cx), ["问 构建", "线 用时 5 秒 ›", &said, "提示", "答 构建通过", "尾 2"]);
        ui.click(cx, toggle());
        assert_eq!(ui.outline(cx).len(), 6 + 24 + 1);
    }

    #[gpui_kit::test]
    fn one_click_opens_the_steps_when_nothing_was_left_open(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let done = finished(turn(&ui.task, "构建", TurnStatus::Completed), TurnStatus::Completed, 5000);
        let long = (1..=60).map(|i| format!("第 {i} 段")).collect::<Vec<_>>().join("\n\n");
        ui.load(cx, &[&done], vec![question(&done), bash(&done, "构建", ToolStatus::Succeeded), answer(&done, long)]);
        let scroll = |cx: &mut TestAppContext, by: f32| {
            ui.run(cx, |window, cx| window.scroll("timeline-scroll", ScrollDelta::Pixels(point(px(0.), px(by))), cx));
        };
        // 往上翻着看的时候，Agent 接着只说了一句话：那一段没有过程，不算展开着什么
        scroll(cx, 300.);
        ui.pane.update(cx, |pane, cx| {
            pane.apply_stream_updates(vec![notice(&done, "background")], vec![], vec![], cx);
            pane.apply_turn_updates(vec![Turn { status: TurnStatus::Running, finished_at_ms: None, ..done.clone() }], cx);
            pane.apply_stream_updates(vec![answer(&done, "构建通过")], vec![], vec![], cx);
            pane.apply_turn_updates(vec![done.clone()], cx);
        });
        ui.run(cx, |_, _| {});
        let folded = ui.outline(cx).len();
        scroll(cx, 9000.);
        ui.click(cx, format!("turn-{}", done.id.as_str()));
        assert_eq!(ui.outline(cx).len(), folded + 1);
        ui.click(cx, format!("turn-{}", done.id.as_str()));
        assert_eq!(ui.outline(cx).len(), folded);
    }

    #[gpui_kit::test]
    fn a_subtask_ending_mid_turn_does_not_fold_what_the_user_is_reading(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let running = turn(&ui.task, "查资料", TurnStatus::Running);
        let mut items = vec![question(&running)];
        for i in 0..30 {
            items.push(answer(&running, &format!("先做 {i}")));
            items.push(bash(&running, &format!("第 {i} 步"), ToolStatus::Succeeded));
        }
        items.push(answer(&running, "派出去了"));
        ui.load(cx, &[&running], items);
        let before = ui.outline(cx).len();
        let ended = |cx: &mut TestAppContext| {
            ui.pane.update(cx, |pane, cx| {
                pane.apply_stream_updates(vec![notice(&running, "background")], vec![], vec![], cx)
            });
            ui.run(cx, |_, _| {});
            ui.outline(cx).len()
        };
        ui.run(cx, |window, cx| window.scroll("timeline-scroll", ScrollDelta::Pixels(point(px(0.), px(300.))), cx));
        // 多了一条提示，和可以收起过程的那条线
        assert_eq!(ended(cx), before + 2);
    }

    #[gpui_kit::test]
    fn finishing_does_not_move_what_the_user_is_reading(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let running = turn(&ui.task, "问题", TurnStatus::Running);
        let long = |n: usize| (1..=n).map(|i| format!("第 {i} 段")).collect::<Vec<_>>().join("\n\n");
        let mut items = vec![question(&running)];
        items.extend((0..30).map(|i| bash(&running, &format!("第 {i} 步"), ToolStatus::Succeeded)));
        ui.load(cx, &[&running], items);
        let offset = |cx: &mut TestAppContext| {
            ui.pane.read_with(cx, |pane, _| {
                let below = pane.scroll_handle.max_offset().y + pane.scroll_handle.offset().y;
                (f32::from(-pane.scroll_handle.offset().y).round(), f32::from(below).round())
            })
        };
        let shown = |cx: &mut TestAppContext, id: &'static str| {
            ui.run(cx, |window, _| window.try_find(id).is_some())
        };
        assert_eq!(offset(cx).1, 0.);
        assert!(!shown(cx, "jump-to-bottom"));

        // 往上翻着看：正文开始输出、这一轮结束，都不会让眼前的内容挪走
        ui.run(cx, |window, cx| {
            window.scroll("timeline-scroll", ScrollDelta::Pixels(point(px(0.), px(200.))), cx)
        });
        let (reading, _) = offset(cx);
        assert!(shown(cx, "jump-to-bottom"));
        ui.pane.update(cx, |pane, cx| {
            pane.apply_stream_updates(vec![answer(&running, long(40))], vec![], vec![], cx)
        });
        ui.run(cx, |_, _| {});
        assert_eq!(offset(cx).0, reading);
        ui.pane.update(cx, |pane, cx| {
            pane.apply_turn_updates(vec![finished(running.clone(), TurnStatus::Completed, 9000)], cx)
        });
        ui.run(cx, |_, _| {});
        assert_eq!(offset(cx).0, reading);
        assert_eq!(ui.outline(cx), vec!["问 问题", "线 用时 9 秒 ›", "组 30", &format!("答 {}", long(40)), "尾 1"]);

        // 点圆形按钮回到底部
        ui.click(cx, "jump-to-bottom".into());
        assert_eq!(offset(cx).1, 0.);
        assert!(!shown(cx, "jump-to-bottom"));

        // 内容不满一屏（也就是在底部）时展开很长的过程，停在原处，不会滚到最下面去
        let mut items = vec![question(&running)];
        items.extend((0..30).map(|i| bash(&running, &format!("第 {i} 步"), ToolStatus::Succeeded)));
        items.push(answer(&running, "好了"));
        let group = items[1].id.clone();
        let mut done = finished(running.clone(), TurnStatus::Completed, 9000);
        done.id = TurnId::new();
        for item in &mut items {
            item.turn_id = done.id.clone();
        }
        ui.load(cx, &[&done], items);
        ui.click(cx, format!("turn-{}", done.id.as_str()));
        ui.click(cx, format!("activities-{}", group.as_str()));
        let (top, below) = offset(cx);
        assert!(top == 0. && below > 100., "{top} {below}");
    }

    #[gpui_kit::test]
    fn changed_files_are_listed_and_can_be_reviewed(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let mut done = finished(turn(&ui.task, "改", TurnStatus::Completed), TurnStatus::Completed, 1000);
        let file = |ix: usize| FileChange { path: format!("src/{ix}.rs"), additions: ix, deletions: 1 };
        done.changes = Some(TurnChanges {
            files: (0..5).map(file).collect(),
            file_count: 5,
            additions: 10,
            deletions: 5,
        });
        ui.load(cx, &[&done], vec![question(&done), answer(&done, "好了")]);
        let more = format!("more-files-{}", done.id.as_str());
        assert_eq!(ui.label(cx, more.clone()).unwrap(), "再显示 2 个文件");
        ui.click(cx, more.clone());
        assert_eq!(ui.label(cx, more.clone()).unwrap(), "收起");
        ui.click(cx, more.clone());
        assert_eq!(ui.label(cx, more).unwrap(), "再显示 2 个文件");

        ui.click(cx, format!("review-{}", done.id.as_str()));
        assert!(matches!(ui.events.borrow().as_slice(), [TimelineEvent::ReviewTurn(id)] if *id == done.id));

        // 停在半路、什么也没说，但改了文件：改动照样列出来
        let mut stopped = finished(done.clone(), TurnStatus::Cancelled, 1000);
        stopped.id = TurnId::new();
        let items = vec![question(&stopped), bash(&stopped, "改", ToolStatus::Succeeded)];
        ui.load(cx, &[&stopped], items);
        assert_eq!(ui.outline(cx), ["问 改", "线 已停止 · 用时 1 秒 ›", "尾 0"]);
    }

    #[gpui_kit::test]
    fn long_output_scrolls_inside_its_own_box_first(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let running = turn(&ui.task, "问题", TurnStatus::Running);
        let mut items = vec![question(&running)];
        items.extend((0..20).map(|i| bash(&running, &format!("第 {i} 步"), ToolStatus::Succeeded)));
        let last = items.last_mut().unwrap();
        let id = last.id.clone();
        if let TimelineItemPayload::ToolCall { output, .. } = &mut last.payload {
            *output = Some((1..=100).map(|i| format!("{i}\n")).collect());
        }
        ui.load(cx, &[&running], items);
        ui.click(cx, format!("activity-{}", id.as_str()));
        ui.click(cx, "jump-to-bottom".into());
        let detail = format!("detail-{}", id.as_str());
        let scroll = |cx: &mut TestAppContext, y: f32| {
            ui.run(cx, |window, cx| {
                let delta = ScrollDelta::Pixels(point(px(0.), px(y)));
                window.scroll(SharedString::from(detail.clone()), delta, cx)
            });
            ui.pane.read_with(cx, |pane, _| {
                let inner = pane.detail_scrolls.borrow()[&id].offset().y;
                (f32::from(-inner), f32::from(-pane.scroll_handle.offset().y))
            })
        };
        let (inner, outer) = scroll(cx, -100.);
        assert_eq!(inner, 100.);
        assert_eq!(scroll(cx, 60.), (40., outer));
        // 里面滚到头之后，才轮到整个对话
        assert_eq!(scroll(cx, 100.), (0., outer));
        assert_eq!(scroll(cx, 100.), (0., outer - 100.));
    }

    #[gpui_kit::test]
    fn live_thinking_opens_by_itself(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let running = turn(&ui.task, "问题", TurnStatus::Running);
        let payload = TimelineItemPayload::Thinking { text: String::new(), is_streaming: true, duration_ms: None };
        let mut live = message(&running, payload);
        live.created_at_ms = now_ms() - 5000;
        ui.load(cx, &[&running], vec![question(&running), live.clone()]);
        let open = |cx: &mut TestAppContext| {
            ui.pane.read_with(cx, |pane, _| pane.is_row_open(1, &pane.activity(1).unwrap()))
        };
        assert_eq!(ui.label(cx, format!("activities-{}", live.id.as_str())).unwrap(), "正在思考");
        assert!(open(cx));

        let delta = |text: &str, offset, is_final| CoalescedDelta {
            session_id: live.session_id.clone(),
            turn_id: live.turn_id.clone(),
            item_id: live.id.clone(),
            field: DeltaField::ThinkingText,
            delta: text.into(),
            offset: Some(offset),
            is_final,
        };
        // 切换任务时，取到的内容可能已经包含后面才收到的增量：重叠的部分只算一次
        for delta in [delta("想一", 0, false), delta("想一", 0, false), delta("一想", 3, false), delta("", 9, true)] {
            ui.pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![], vec![], vec![delta], cx));
        }
        ui.pane.read_with(cx, |pane, _| {
            let TimelineItemPayload::Thinking { text, .. } = &pane.items[1].payload else { panic!() };
            assert_eq!(text, "想一想");
        });
        assert!(!open(cx));
        assert_eq!(ui.label(cx, format!("activity-{}", live.id.as_str())).unwrap(), "思考 用时 5 秒");
    }

    #[test]
    fn durations_and_times_read_naturally() {
        let spent = |ms| format_duration(ms, "分钟");
        assert_eq!([spent(0), spent(1499), spent(60_000)], ["1 秒", "1 秒", "1 分钟"]);
        assert_eq!([spent(357_000), spent(7_200_000), spent(3_780_000)], ["5 分钟 57 秒", "2 小时", "1 小时 3 分钟"]);
        assert_eq!(format_duration(352_000, "分"), "5 分 52 秒");

        let tz = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
        let ms = |s: &str| s.parse::<jiff::Timestamp>().unwrap().as_millisecond();
        let now = ms("2026-03-02T10:00:00+08:00");
        let show = |at: &str| format_time(ms(at), now, &tz);
        assert_eq!(show("2026-03-02T00:05:00+08:00"), "00:05");
        assert_eq!(show("2026-03-01T23:59:00+08:00"), "昨天 23:59");
        assert_eq!(show("2026-02-27T09:00:00+08:00"), "2月27日 09:00");
        assert_eq!(show("2025-12-31T09:00:00+08:00"), "2025年12月31日 09:00");
    }
}
