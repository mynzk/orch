//! 长对话里只画看得见的和附近的。远处没有变过的块，留一块和它上次一样高的空白就够了：
//! 每打一个字、每收到一段输出都会重画，要是每次都把整个对话排一遍，几十轮之后就跟不上了。
use std::ops::Range;

use gpui_kit::base::TextSelection;
use gpui_kit::component::text::{TextView, TextViewState};

use super::transcript::Block;
use super::*;

/// 上一次画完之后
#[derive(Default)]
pub(super) struct Drawn {
    blocks: Vec<Block>,
    /// 当时的栏宽。宽度一变，高度就都不作数了
    width: Pixels,
    /// 那之后又变了的内容和轮次。块里只有下标，看它本身看不出来
    items: HashSet<String>,
    turns: HashSet<TurnId>,
    /// 哪些块只留了空白
    pub(super) blank: Vec<usize>,
    /// 有几次画完才发现看得见的地方是空白
    #[cfg(test)]
    misses: usize,
}

impl Drawn {
    pub(super) fn item_changed(&mut self, id: &str) {
        self.items.insert(id.into());
    }

    pub(super) fn turn_changed(&mut self, id: &TurnId) {
        self.turns.insert(id.clone());
    }
}

/// 用户在哪几块上按下、拖过鼠标，选中的文字就在这个范围里。
///
/// 这几块滚远了也要画着：没画出来的不算选中，复制时会少一段；只是点了一下的也要留着，
/// 之后按住 Shift 再点一处，是从那里选起。记的是每一块属于谁，前面多了或少了内容也找得到
pub(super) struct Pressed {
    at: Place,
    from: Place,
    to: Place,
}

/// 哪一项内容，在哪一轮
#[derive(Clone)]
struct Place {
    turn: TurnId,
    item: ItemId,
}

/// 画过的一段 Markdown。滚远了再回来不用重新解析：长的要在后台解析，那一会儿没有高度，眼前的内容会跳一下
pub(super) struct Parsed {
    state: Entity<TextViewState>,
    _watch: Subscription,
}

impl TimelinePane {
    /// 这一次各块留多高的空白；要画出来的是 None。`selecting` 是窗口里有没有选中的文字
    pub(super) fn far_blocks(&mut self, blocks: &[Block], selecting: bool) -> Vec<Option<Pixels>> {
        let view = self.scroll_handle.bounds();
        let last = std::mem::take(&mut self.drawn);
        // 没有变过的，上次在哪里、有多高
        let known = blocks.iter().enumerate().map(|(ix, block)| {
            let same = last.blocks.get(ix) == Some(block) && !self.must_draw(block, &last);
            if same { self.scroll_handle.bounds_for_item(ix) } else { None }
        });
        // 上下各多画一屏，滚动时不会看到空白
        let mut heights: Vec<Option<Pixels>> = if self.follow_bottom {
            // 马上会滚到底，所以从最后往上数。变了的不知道有多高，先不算：
            // 一轮说完时，过程会一下子收起来，本来很远的就到了眼前
            let mut below = px(0.);
            let known: Vec<_> = known.collect();
            let mut heights: Vec<_> = known
                .into_iter()
                .rev()
                .map(|bounds| {
                    let height = bounds?.size.height;
                    let far = below > view.size.height * 2.;
                    below += height;
                    far.then_some(height)
                })
                .collect();
            heights.reverse();
            heights
        } else {
            let scrolled = self.scroll_handle.offset().y - view.top();
            known
                .map(|bounds| {
                    let bounds = bounds?;
                    let near = bounds.top() + scrolled < view.size.height * 2.
                        && bounds.bottom() + scrolled > -view.size.height;
                    (!near).then_some(bounds.size.height)
                })
                .collect()
        };
        for ix in self.held_blocks(blocks, selecting) {
            heights[ix] = None;
        }
        self.drawn = Drawn {
            blocks: blocks.to_vec(),
            width: view.size.width,
            blank: (0..heights.len()).filter(|&ix| heights[ix].is_some()).collect(),
            #[cfg(test)]
            misses: last.misses,
            ..Default::default()
        };
        heights
    }

    /// 因为选中了文字、或者可能要从那里选起，滚远了也要画着的
    fn held_blocks(&self, blocks: &[Block], selecting: bool) -> Range<usize> {
        let held = self.pressed.as_ref().and_then(|Pressed { at, from, to }| {
            let (from, to) = if selecting { (from, to) } else { (at, at) };
            self.blocks_between(blocks, from, to)
        });
        // 没在对话里按过鼠标，选中的就是别处的
        let Some(held) = held else {
            return 0..0;
        };
        // 按在没有字的地方时，是从上面最近的一段字选起；上面没有，就从下面的。所以两头都到有正文的一块为止
        let has_text = |block: &Block| {
            matches!(block, Block::Item(ix) if matches!(self.items[*ix].payload, TimelineItemPayload::AssistantText { .. }))
        };
        let start = blocks[..=held.start].iter().rposition(has_text).unwrap_or(0);
        let last = held.end - 1;
        let end = blocks[last..].iter().position(has_text).map_or(blocks.len(), |more| last + more + 1);
        start..end
    }

    /// 从一处到另一处的各块。已经不在对话里的返回 None
    fn blocks_between(&self, blocks: &[Block], from: &Place, to: &Place) -> Option<Range<usize>> {
        let find = |place: &Place| {
            let span = |here: &dyn Fn(&Block) -> bool| {
                Some(blocks.iter().position(here)?..blocks.iter().rposition(here)? + 1)
            };
            // 那一项可能收起来了，剩下的还在它那一轮里
            span(&|block| self.items_of(block).iter().any(|&ix| self.items[ix].id == place.item))
                .or_else(|| span(&|block| *self.turn_of(block) == place.turn))
        };
        let (from, to) = (find(from)?, find(to)?);
        // 排队的消息会改变先后
        Some(from.start.min(to.start)..from.end.max(to.end))
    }

    fn items_of<'a>(&self, block: &'a Block) -> &'a [usize] {
        match block {
            Block::Question(ix) | Block::Item(ix) => std::slice::from_ref(ix),
            Block::Activities { items, .. } => items,
            Block::Divider { .. } | Block::Working { .. } | Block::Footer { .. } => &[],
        }
    }

    fn turn_of(&self, block: &Block) -> &TurnId {
        match block {
            Block::Question(ix) | Block::Item(ix) => &self.items[*ix].turn_id,
            Block::Activities { items, .. } => &self.items[items[0]].turn_id,
            Block::Divider { turn, .. } | Block::Working { turn } | Block::Footer { turn, .. } => &self.turns[*turn].id,
        }
    }

    /// 窗口里高度 `y` 的地方是哪一项内容。落在空隙里，或者用时、结尾这些没有内容的行上，
    /// 算上面最近的一项；上面没有，就算第一项
    fn place_at(&self, y: Pixels) -> Option<Place> {
        let (scroll, blocks) = (&self.scroll_handle, self.blocks());
        let above = |ix: &usize| scroll.bounds_for_item(*ix).is_some_and(|block| block.top() + scroll.offset().y <= y);
        let here = (0..blocks.len()).rfind(above).map_or(0, |ix| ix + 1);
        let item = |block: &Block| self.items_of(block).first().map(|&ix| &self.items[ix]);
        let item = blocks[..here].iter().rev().find_map(item).or_else(|| blocks.iter().find_map(item))?;
        Some(Place { turn: item.turn_id.clone(), item: item.id.clone() })
    }

    /// 鼠标在 `place` 按下了，或者按着拖到了这里。`extends` 表示之前选的还在，只是变多了
    fn press(&mut self, place: Place, extends: bool, cx: &mut Context<Self>) {
        let blocks = self.blocks();
        let held = self.held_blocks(&blocks, true);
        let Some(here) = self.blocks_between(&blocks, &place, &place) else {
            return;
        };
        match &mut self.pressed {
            Some(pressed) if extends && !held.is_empty() => {
                let (before, after) = (here.start < held.start, here.end > held.end);
                if !before && !after {
                    return;
                }
                if before {
                    pressed.from = place.clone();
                }
                if after {
                    pressed.to = place;
                }
            }
            pressed => *pressed = Some(Pressed { at: place.clone(), from: place.clone(), to: place }),
        }
        cx.notify();
    }

    /// 内容变了，要重新排才知道多高
    fn must_draw(&self, block: &Block, last: &Drawn) -> bool {
        // 等用户处理的一直画着：可能正在里面写字，不画的话焦点就丢了
        let waits = |item: &TimelineItem| {
            matches!(item.payload, TimelineItemPayload::ApprovalRequest { decision: ApprovalDecision::Pending, .. })
        };
        last.turns.contains(self.turn_of(block))
            || self.items_of(block).iter().map(|&ix| &self.items[ix]).any(|item| last.items.contains(item.id.as_str()) || waits(item))
    }

    /// 记下鼠标按在哪里、拖到了哪里。拖出对话的范围也算，所以不看鼠标在不在上面
    fn watch_presses(pane: WeakEntity<Self>, window: &mut Window) {
        let dragged = pane.clone();
        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
            if !phase.capture() || ev.button != MouseButton::Left {
                return;
            }
            let (pane, shift) = (pane.clone(), ev.modifiers.shift);
            let Ok(Some(place)) = pane.read_with(cx, |pane, _| pane.place_at(ev.position.y)) else {
                return;
            };
            // 按下之后，原来选中的多半就取消了，但有的按钮会留着它。等处理完了再看
            window.defer(cx, move |window, cx| {
                let extends = shift || TextSelection::has_selection(window, cx);
                let _ = pane.update(cx, |pane, cx| pane.press(place, extends, cx));
            });
        });
        let reached = move |y: Pixels, cx: &mut App| {
            let _ = dragged.update(cx, |pane, cx| {
                if let Some(place) = pane.place_at(y) {
                    pane.press(place, true, cx);
                }
            });
        };
        let released = reached.clone();
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
            if phase.capture() && ev.pressed_button == Some(MouseButton::Left) {
                reached(ev.position.y, cx);
            }
        });
        // 按着不动、用滚轮滚的，松开时才知道选到了哪里
        window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
            if phase.capture() && ev.button == MouseButton::Left {
                released(ev.position.y, cx);
            }
        });
    }

    /// 排好之后再看一眼：栏宽变了（比如收起侧边栏），或者看得见的地方是空白，就马上全部重画一次。
    /// 要放在滚动区域后面，那时才知道各块在哪里
    pub(super) fn check_drawn(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let (pane, scroll) = (cx.weak_entity(), self.scroll_handle.clone());
        let pressed = pane.clone();
        let (width, blank) = (self.drawn.width, self.drawn.blank.clone());
        canvas(
            move |bounds, window, cx| {
                if bounds.size.width == width && !blank.iter().any(|&ix| in_view(&scroll, ix)) {
                    return;
                }
                window.defer(cx, move |_, cx| {
                    let _ = pane.update(cx, |pane, cx| {
                        pane.drawn = Drawn {
                            #[cfg(test)]
                            misses: pane.drawn.misses + 1,
                            ..Default::default()
                        };
                        cx.notify();
                    });
                });
            },
            move |_, _, window, _| Self::watch_presses(pressed.clone(), window),
        )
        .absolute()
        .size_full()
    }

    /// 显示一段 Markdown。`owner` 是它属于哪一项内容或哪次审批
    pub(super) fn markdown(&self, owner: &str, text: &str, cx: &mut Context<Self>) -> TextView {
        let parsed = self.parsed.borrow().get(owner).map(|parsed| parsed.state.clone());
        let state = match parsed {
            Some(state) => {
                state.update(cx, |state, cx| state.set_text(text, cx));
                state
            }
            None => {
                let state = cx.new(|cx| TextViewState::markdown(text, cx));
                let id = owner.to_string();
                let watch = cx.observe(&state, move |this, _, cx| {
                    this.drawn.item_changed(&id);
                    cx.notify();
                });
                let parsed = Parsed { state: state.clone(), _watch: watch };
                self.parsed.borrow_mut().insert(owner.into(), parsed);
                state
            }
        };
        let code_color = if cx.theme().mode.is_dark() { rgb(0xE8A27A) } else { rgb(0xB4531F) };
        TextView::new(&state)
            .selectable(true)
            .inline_code_style(StyleRefinement::default().text_color(code_color).bg(cx.theme().muted))
    }
}

/// 这一块有没有露在外面
fn in_view(scroll: &ScrollHandle, ix: usize) -> bool {
    let view = scroll.bounds();
    scroll.bounds_for_item(ix).is_some_and(|block| {
        let (top, bottom) = (block.top() + scroll.offset().y, block.bottom() + scroll.offset().y);
        top < view.bottom() && bottom > view.top()
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{answer, message, question, scratch_dir, session, turn};
    use super::*;
    use core::prelude::v1::test;
    use gpui_kit::component::Root;

    struct Fixture {
        window: WindowHandle<Root>,
        pane: Entity<TimelinePane>,
    }

    /// `rounds` 轮说完了的对话，每一轮的回答有 `paragraphs` 段
    fn conversation(task: &Session, rounds: usize, paragraphs: usize) -> (Vec<Turn>, Vec<TimelineItem>) {
        let paragraph = "这里改了 `render` 的逻辑，**避免**重复布局：原来每收到一段输出，都要把整个对话从头到尾再排一遍，几十轮之后就跟不上打字了。\n\n- 第一点\n- 第二点\n\n```rust\nfn main() {}\n```\n\n";
        let turns: Vec<Turn> = (0..rounds)
            .map(|n| Turn { created_at_ms: n as i64, ..turn(task, &format!("第 {n} 个问题"), TurnStatus::Completed) })
            .collect();
        let items = turns.iter().flat_map(|turn| [question(turn), answer(turn, paragraph.repeat(paragraphs))]).collect();
        (turns, items)
    }

    impl Fixture {
        fn new(cx: &mut TestAppContext) -> Self {
            cx.update(gpui_kit::init);
            let mut pane = None;
            // 选中文字要有 Root 才行
            let window = cx.add_window(|window, cx| {
                let view = cx.new(|cx| TimelinePane::new(scratch_dir(), window, cx));
                pane = Some(view.clone());
                Root::new(view, window, cx)
            });
            Self { window, pane: pane.unwrap() }
        }

        fn load(&self, cx: &mut TestAppContext, task: &Session, (turns, items): (Vec<Turn>, Vec<TimelineItem>)) {
            self.pane.update(cx, |pane, cx| pane.set_session_snapshot(Some(task.clone()), turns, items, cx));
            self.settle(cx);
        }

        /// 只画一帧，不等后台的解析
        fn frame(&self, cx: &mut TestAppContext) {
            cx.update_window(self.window.into(), |_, window, cx| {
                self.pane.update(cx, |_, cx| cx.notify());
                window.draw(cx).clear(cx);
            })
            .unwrap();
        }

        fn settle(&self, cx: &mut TestAppContext) {
            for _ in 0..4 {
                cx.run_until_parked();
                self.frame(cx);
            }
        }

        fn scroll_to(&self, cx: &mut TestAppContext, y: Pixels) {
            self.pane.update(cx, |pane, _| {
                pane.follow_bottom = false;
                pane.scroll_handle.set_offset(point(px(0.), -y));
            });
            self.frame(cx);
        }

        /// 看得见的第一个回答，第一行字的开头
        fn in_text(&self, cx: &mut TestAppContext) -> Point<Pixels> {
            self.pane.read_with(cx, |pane, _| {
                let scroll = &pane.scroll_handle;
                let tops = (1..pane.blocks().len()).step_by(3).map(|ix| scroll.bounds_for_item(ix).unwrap().origin + scroll.offset());
                tops.into_iter().find(|top| top.y > px(100.)).unwrap() + point(COLUMN_PADDING, px(10.))
            })
        }

        /// 整个对话有多长
        fn length(&self, cx: &mut TestAppContext) -> f32 {
            self.pane.read_with(cx, |pane, _| f32::from(pane.scroll_handle.max_offset().y).round())
        }

        fn blank(&self, cx: &mut TestAppContext) -> usize {
            self.pane.read_with(cx, |pane, _| pane.drawn.blank.len())
        }

        /// 看得见的地方有没有该画却没画的
        fn sees_blank(&self, cx: &mut TestAppContext) -> bool {
            self.pane.read_with(cx, |pane, _| pane.drawn.blank.iter().any(|&ix| in_view(&pane.scroll_handle, ix)))
        }

        /// 做完 `change` 之后，有没有闪过空白
        fn flashes(&self, cx: &mut TestAppContext, change: impl FnOnce(&mut TestAppContext)) -> bool {
            self.pane.update(cx, |pane, _| pane.drawn.misses = 0);
            change(cx);
            self.sees_blank(cx) || self.pane.read_with(cx, |pane, _| pane.drawn.misses > 0)
        }

        /// 不留空白、全部画出来时有多长
        fn real_length(&self, cx: &mut TestAppContext) -> f32 {
            self.pane.update(cx, |pane, _| pane.drawn = Drawn::default());
            self.frame(cx);
            self.length(cx)
        }
    }

    #[gpui_kit::test]
    fn only_what_is_near_is_drawn_and_nothing_moves(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        // 每个回答都超过 4 KB，要在后台解析
        ui.load(cx, &task, conversation(&task, 30, 40));
        let (length, blocks) = (ui.length(cx), ui.pane.read_with(cx, |pane, _| pane.blocks().len()));
        assert!(length > 20_000. && ui.blank(cx) > blocks - 10, "{length} {} of {blocks}", ui.blank(cx));

        // 从下往上翻一遍，再直接跳到各处：看不到空白，总长度一直不变，也就不会跳
        let mut stops: Vec<f32> = (0..60).map(|nth| length - nth as f32 * 150.).collect();
        stops.extend([0., length / 2., 500., length]);
        for y in stops {
            ui.scroll_to(cx, px(y));
            assert!(!ui.sees_blank(cx), "blank at {y}");
            assert_eq!(ui.length(cx), length, "moved at {y}");
        }
        assert_eq!(ui.real_length(cx), length);

        // 在最上面时点「回到底部」、或者又发了一条：第一帧就要是画好的，之后可能不会再画
        ui.scroll_to(cx, px(0.));
        ui.frame(cx);
        ui.pane.update(cx, |pane, _| pane.follow_bottom = true);
        ui.frame(cx);
        assert_eq!(ui.pane.read_with(cx, |pane, _| f32::from(-pane.scroll_handle.offset().y).round()), length);
        assert!(!ui.sees_blank(cx));
    }

    #[gpui_kit::test]
    fn the_space_left_follows_what_changed_out_of_sight(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        ui.load(cx, &task, conversation(&task, 40, 4));
        let before = ui.length(cx);

        // 另一个任务的形状一模一样，只是每段都短得多
        let other = session();
        ui.load(cx, &other, conversation(&other, 40, 1));
        let short = ui.length(cx);
        assert!(short < before / 2., "{short} {before}");
        assert_eq!(ui.real_length(cx), short);

        // 远处的一段变长了：整段换掉，或者接着输出
        let (id, turn_id) = ui.pane.read_with(cx, |pane, _| (pane.items[1].id.clone(), pane.items[1].turn_id.clone()));
        let longer = TimelineItem {
            id: id.clone(),
            payload: TimelineItemPayload::AssistantText { text: "更长\n\n".repeat(2000), is_streaming: true },
            ..ui.pane.read_with(cx, |pane, _| pane.items[1].clone())
        };
        assert!(ui.blank(cx) == 0, "just drew everything");
        ui.settle(cx);
        assert!(ui.pane.read_with(cx, |pane, _| pane.drawn.blank.contains(&1)));
        ui.pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![], vec![longer], vec![], cx));
        ui.settle(cx);
        let replaced = ui.length(cx);
        assert!(replaced > short + 10_000., "{replaced} {short}");
        let delta = CoalescedDelta {
            session_id: other.id.clone(),
            turn_id: turn_id.clone(),
            item_id: id,
            field: DeltaField::AssistantText,
            delta: "还有\n\n".repeat(500),
            offset: None,
            is_final: true,
        };
        ui.pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![], vec![], vec![delta], cx));
        ui.settle(cx);
        let streamed = ui.length(cx);
        assert!(streamed > replaced + 2_000., "{streamed} {replaced}");
        assert_eq!(ui.real_length(cx), streamed);

        // 远处的一轮多了改动的文件；拿掉一轮之后，后面的位置都变了
        ui.settle(cx);
        let changes = TurnChanges {
            files: vec![agent_protocol::FileChange { path: "a.rs".into(), additions: 1, deletions: 0 }],
            file_count: 1,
            additions: 1,
            deletions: 0,
        };
        let changed = ui.pane.read_with(cx, |pane, _| Turn { changes: Some(changes), ..pane.turns[2].clone() });
        ui.pane.update(cx, |pane, cx| pane.apply_turn_updates(vec![changed], cx));
        ui.settle(cx);
        let listed = ui.length(cx);
        assert!(listed > streamed, "{listed} {streamed}");
        ui.pane.update(cx, |pane, cx| pane.remove_turn(&turn_id, cx));
        ui.settle(cx);
        let removed = ui.length(cx);
        assert!(removed < short + 200., "{removed} {short}");
        assert_eq!(ui.real_length(cx), removed);
    }

    #[gpui_kit::test]
    fn a_narrower_pane_is_measured_again(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        ui.load(cx, &task, conversation(&task, 40, 4));
        // 窗口矮了，能滚的也会变多，要连看得见的一起算
        let whole = |cx: &mut TestAppContext| ui.length(cx) + ui.pane.read_with(cx, |pane, _| f32::from(pane.scroll_handle.bounds().size.height));
        let wide = whole(cx);
        let window = VisualTestContext::from_window(ui.window.into(), cx);
        window.simulate_resize(size(px(420.), px(600.)));
        // 尺寸变了之后，不用再有别的动静就会自己画对
        cx.run_until_parked();
        let narrow = whole(cx);
        assert!(narrow > wide, "{narrow} {wide}");
        ui.real_length(cx);
        assert_eq!(whole(cx), narrow);
        ui.settle(cx);
        assert!(ui.blank(cx) > 0);
    }

    fn step(turn: &Turn) -> TimelineItem {
        let call = TimelineItemPayload::ToolCall {
            call_id: "c".into(),
            tool_name: "Bash".into(),
            input: serde_json::json!({ "command": "ls", "description": "看一下" }),
            status: ToolStatus::Succeeded,
            output: None,
        };
        message(turn, call)
    }

    #[gpui_kit::test]
    fn nothing_flashes_blank_when_a_lot_folds_away(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = Session { status: SessionStatus::Running, ..session() };
        let running = Turn { created_at_ms: 100, ..turn(&task, "做一件大事", TurnStatus::Running) };
        let with_running = |steps: Vec<TimelineItem>| {
            let (mut turns, mut items) = conversation(&task, 20, 4);
            turns.push(running.clone());
            items.push(question(&running));
            items.extend(steps);
            (turns, items)
        };

        // 一轮说完，好几屏的过程收成一行，前面几轮到了眼前
        let mut steps: Vec<_> = (0..12).flat_map(|_| [answer(&running, "先看看\n\n".repeat(10)), step(&running)]).collect();
        steps.push(answer(&running, "做完了"));
        ui.load(cx, &task, with_running(steps));
        let long = ui.length(cx);
        let done = Turn { status: TurnStatus::Completed, finished_at_ms: Some(200), ..running.clone() };
        let finish = |cx: &mut TestAppContext| ui.pane.update(cx, |pane, cx| pane.apply_turn_updates(vec![done], cx));
        assert!(!ui.flashes(cx, finish) && ui.blank(cx) > 0);
        let folded = ui.length(cx);
        assert!(folded < long - 2_000., "{folded} {long}");

        // 正在进行的一大组步骤，在它接着说话时收起来
        ui.load(cx, &session(), conversation(&task, 1, 1));
        ui.load(cx, &task, with_running((0..100).map(|_| step(&running)).collect()));
        let long = ui.length(cx);
        let reply = answer(&running, "接着做");
        let go_on = |cx: &mut TestAppContext| ui.pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![reply], vec![], vec![], cx));
        assert!(!ui.flashes(cx, go_on) && ui.blank(cx) > 0);
        let folded = ui.length(cx);
        assert!(folded < long - 2_000., "{folded} {long}");

        // 用户自己点开、再收起前面的一大组
        let (turns, mut items) = conversation(&task, 20, 4);
        items.splice(1..1, (0..100).map(|_| step(&turns[0])));
        ui.load(cx, &session(), conversation(&task, 1, 1));
        ui.load(cx, &task, (turns.clone(), items));
        let click = |cx: &mut TestAppContext, id: String| {
            use gpui_kit::test::TestWindowExt as _;
            cx.update_window(ui.window.into(), |_, window, cx| window.click(SharedString::from(id), cx)).unwrap();
        };
        ui.scroll_to(cx, px(0.));
        let divider = format!("turn-{}", turns[0].id.as_str());
        let group = ui.pane.read_with(cx, |pane, _| format!("activities-{}", pane.items[1].id.as_str()));
        let short = ui.length(cx);
        click(cx, divider.clone());
        ui.settle(cx);
        for _ in 0..2 {
            click(cx, group.clone());
            ui.settle(cx);
            assert!(ui.length(cx) > short + 2_000. && ui.blank(cx) > 0);
            assert!(!ui.flashes(cx, |cx| click(cx, group.clone())));
            ui.settle(cx);
        }
        assert!(!ui.flashes(cx, |cx| click(cx, divider)));
        assert_eq!(ui.length(cx), short);
    }

    #[gpui_kit::test]
    fn a_blank_that_comes_into_view_is_drawn_at_once(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        ui.load(cx, &task, conversation(&task, 40, 4));
        let window = VisualTestContext::from_window(ui.window.into(), cx);
        let width = ui.pane.read_with(cx, |pane, _| pane.drawn.width);
        window.simulate_resize(size(width, px(400.)));
        cx.run_until_parked();
        ui.settle(cx);
        ui.scroll_to(cx, px(0.));
        // 忽然变高好几倍，画的时候还不知道
        window.simulate_resize(size(width, px(3000.)));
        cx.run_until_parked();
        assert!(!ui.sees_blank(cx));
    }

    #[gpui_kit::test]
    fn what_is_selected_stays_selected_out_of_sight(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        let (turns, items) = conversation(&task, 30, 4);
        ui.load(cx, &task, (turns.clone(), items.clone()));
        ui.scroll_to(cx, px(3_000.));
        let before = ui.blank(cx);
        let selected = |cx: &mut TestAppContext| {
            ui.frame(cx);
            cx.update_window(ui.window.into(), |_, window, cx| TextSelection::selected_text(window, cx)).unwrap()
        };
        let mut window = VisualTestContext::from_window(ui.window.into(), cx);
        // 从看得见的第一个回答的开头，到它下面一点
        let left = ui.in_text(cx);
        let right = left + point(px(200.), px(80.));

        // 选中之后滚得很远，再滚回来
        window.simulate_mouse_down(left, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_move(right, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_up(right, MouseButton::Left, Modifiers::default());
        let text = selected(cx);
        assert!(!text.is_empty());
        for y in [6_000., 9_000., 0., 3_000.] {
            ui.scroll_to(cx, px(y));
            assert_eq!(selected(cx), text, "at {y}");
            // 多画的只有选中的那一块
            assert!(!ui.sees_blank(cx) && ui.blank(cx) + 4 > before, "{} {before}", ui.blank(cx));
        }
        // 栏宽变了、对话重新加载了，都要全部重画一次。之后还是只画附近的，不能一直全画
        ui.scroll_to(cx, px(9_000.));
        let full = cx.update_window(ui.window.into(), |_, window, _| window.viewport_size()).unwrap();
        window.simulate_resize(size(px(700.), full.height));
        for _ in 0..2 {
            ui.settle(cx);
            assert_eq!(selected(cx), text);
            assert!(ui.blank(cx) + 6 > before, "{} {before}", ui.blank(cx));
            ui.load(cx, &task, (turns.clone(), items.clone()));
        }
        window.simulate_resize(full);
        ui.settle(cx);
        ui.scroll_to(cx, px(3_000.));
        // 取消选中，又只画附近的了
        cx.update_window(ui.window.into(), |_, window, cx| TextSelection::clear(window, cx)).unwrap();
        ui.frame(cx);
        assert_eq!(ui.blank(cx), before);

        // 按住往下拖，一边滚动：越选越多，中间的一段不少
        window.simulate_mouse_down(left, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_move(right, MouseButton::Left, Modifiers::default());
        let mut length = 0;
        for step in 1..=8 {
            ui.scroll_to(cx, px(3_000. + step as f32 * 600.));
            window.simulate_mouse_move(right + point(px(step as f32), px(0.)), MouseButton::Left, Modifiers::default());
            let text = selected(cx);
            assert!(text.len() > length, "{step}: {} after {length}", text.len());
            length = text.len();
        }
        let text = selected(cx);
        assert_eq!(text.split("第一点").count(), text.split("第二点").count());
        // 全部画出来时选中的也是这些
        let all = ui.real_length(cx);
        assert!(all > 0. && selected(cx) == text);
        // 滚得很快，两次移动鼠标之间就过了好几屏
        ui.scroll_to(cx, px(3_000.));
        window.simulate_mouse_up(right, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_down(left, MouseButton::Left, Modifiers::default());
        ui.scroll_to(cx, px(3_000. + 8. * 600.));
        window.simulate_mouse_move(right + point(px(8.), px(0.)), MouseButton::Left, Modifiers::default());
        assert_eq!(selected(cx), text);
        window.simulate_mouse_up(right, MouseButton::Left, Modifiers::default());

        // 按着不动、用滚轮滚了好几屏才松开：滚得再远也还在
        ui.scroll_to(cx, px(3_000.));
        window.simulate_mouse_down(left, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_move(right, MouseButton::Left, Modifiers::default());
        for step in 1..=8 {
            let wheel = ScrollEvent { position: right, delta: ScrollDelta::Pixels(point(px(0.), px(-600.))), ..Default::default() };
            window.simulate_event(wheel);
            ui.scroll_to(cx, px(3_000. + step as f32 * 600.));
        }
        window.simulate_mouse_up(right, MouseButton::Left, Modifiers::default());
        let text = selected(cx);
        assert!(!text.is_empty());
        for y in [0., 15_000.] {
            ui.scroll_to(cx, px(y));
            assert_eq!(selected(cx), text, "at {y}");
        }

        // 点一下，滚过好几屏，按住 Shift 再点一下：两处之间的都选中。往上选也一样
        let mut both = Vec::new();
        for (from, to) in [(3_000., 7_800.), (7_800., 3_000.)] {
            ui.scroll_to(cx, px(from));
            window.simulate_click(ui.in_text(cx), Modifiers::default());
            assert_eq!(selected(cx), "");
            ui.scroll_to(cx, px(to));
            ui.frame(cx);
            assert!(ui.blank(cx) + 4 > before, "{} {before}", ui.blank(cx));
            let there = ui.in_text(cx);
            window.simulate_click(there, Modifiers::shift());
            both.push(selected(cx));
        }
        assert!(both[0].len() > 4_000 && both[0] == both[1], "{} {}", both[0].len(), both[1].len());
        // 换了任务，原来的就不留着了
        let other = session();
        ui.load(cx, &other, conversation(&other, 30, 4));
        assert_eq!((selected(cx), ui.pane.read_with(cx, |pane, _| pane.pressed.is_none())), (String::new(), true));
    }

    #[gpui_kit::test]
    fn a_selection_can_end_anywhere(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        ui.load(cx, &task, conversation(&task, 30, 4));
        ui.scroll_to(cx, px(8_000.));
        let mut window = VisualTestContext::from_window(ui.window.into(), cx);
        let selected = |cx: &mut TestAppContext| {
            ui.frame(cx);
            cx.update_window(ui.window.into(), |_, window, cx| TextSelection::selected_text(window, cx)).unwrap()
        };
        // 第一个回答，以及它前后的问题、结尾，还有它们上面的空隙。空隙里没有字，选到的是更上面的回答
        let text = ui.in_text(cx) + point(px(60.), px(0.));
        let spots = ui.pane.read_with(cx, |pane, _| {
            let scroll = &pane.scroll_handle;
            let place = |ix| scroll.bounds_for_item(ix).unwrap() + scroll.offset();
            let answer = (0..pane.blocks().len()).find(|&ix| place(ix).contains(&text)).unwrap();
            let around = |ix| [place(ix).origin - point(px(0.), px(8.)), place(ix).center()];
            (answer - 2..answer + 3).flat_map(around).map(|at| point(text.x + px(100.), at.y)).collect::<Vec<_>>()
        });
        for (nth, spot) in spots.into_iter().enumerate() {
            for (from, to) in [(text, spot), (spot, text)] {
                ui.scroll_to(cx, px(8_000.));
                window.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
                window.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
                window.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
                let before = selected(cx);
                assert!(!before.is_empty(), "{nth}");
                for y in [1_000., 15_000.] {
                    ui.scroll_to(cx, px(y));
                    assert!(ui.blank(cx) > 50 && selected(cx) == before, "{nth} at {y}");
                }
            }
        }

        // 从步骤下面拖到最后。这一轮说完，步骤收起来了，选中的还在
        let (mut turns, mut items) = conversation(&task, 20, 4);
        let running = Turn { created_at_ms: 100, ..turn(&task, "做一件大事", TurnStatus::Running) };
        let done = Turn { status: TurnStatus::Completed, finished_at_ms: Some(200), ..running.clone() };
        turns.push(running.clone());
        items.extend([question(&running), step(&running), step(&running), answer(&running, "做完了")]);
        ui.load(cx, &task, (turns, items));
        let steps = |pane: &TimelinePane| pane.blocks().iter().position(|block| matches!(block, Block::Activities { .. }));
        let (from, to) = ui.pane.read_with(cx, |pane, _| {
            let place = |ix| pane.scroll_handle.bounds_for_item(ix).unwrap() + pane.scroll_handle.offset();
            let steps = steps(pane).unwrap();
            let x = place(steps).left() + COLUMN_PADDING + px(20.);
            (point(x, place(steps).bottom() + px(4.)), point(x, place(steps + 1).center().y))
        });
        window.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        assert!("做完了".starts_with(selected(cx).trim()) && !selected(cx).trim().is_empty(), "{:?}", selected(cx));
        let before = selected(cx);
        ui.pane.update(cx, |pane, cx| pane.apply_turn_updates(vec![done], cx));
        ui.settle(cx);
        assert_eq!(ui.pane.read_with(cx, |pane, _| steps(pane)), None);
        ui.scroll_to(cx, px(1_000.));
        assert!(ui.blank(cx) > 30 && selected(cx) == before);
    }

    #[gpui_kit::test]
    fn a_click_beside_a_long_turn_does_not_bring_all_of_it_back(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = Session { status: SessionStatus::Running, ..session() };
        let (mut turns, mut items) = conversation(&task, 10, 4);
        let running = Turn { created_at_ms: 100, ..turn(&task, "做一件大事", TurnStatus::Running) };
        turns.push(running.clone());
        items.push(question(&running));
        items.extend((0..100).flat_map(|_| [answer(&running, "先看看\n\n".repeat(4)), step(&running)]));
        ui.load(cx, &task, (turns, items));
        let drawn = |cx: &mut TestAppContext| ui.pane.read_with(cx, |pane, _| pane.blocks().len()) - ui.blank(cx);
        let before = drawn(cx);
        assert!(before < 60, "{before}");
        // 点对话下面的输入框，或者最后「工作中」那一行，只是高度对着这一轮的末尾
        let mut window = VisualTestContext::from_window(ui.window.into(), cx);
        let bottom = cx.update_window(ui.window.into(), |_, window, _| window.viewport_size().height).unwrap();
        let working = ui.pane.read_with(cx, |pane, _| {
            let last = pane.scroll_handle.bounds_for_item(pane.blocks().len() - 1).unwrap() + pane.scroll_handle.offset();
            last.center().y
        });
        for y in [bottom - px(60.), working] {
            window.simulate_click(point(px(700.), y), Modifiers::default());
            ui.settle(cx);
            assert!(drawn(cx) <= before + 3, "{} {before}", drawn(cx));
        }
    }

    #[gpui_kit::test]
    fn what_waits_for_the_user_is_always_drawn(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = Session { status: SessionStatus::WaitingApproval, ..session() };
        let (mut turns, mut items) = conversation(&task, 40, 4);
        // 第一轮在等确认：真的情形里它在最后，这里只看滚远了会不会还画着
        turns[0].status = TurnStatus::WaitingApproval;
        let waiting = TimelineItemPayload::ApprovalRequest {
            approval_id: ApprovalId::new(),
            tool_name: "Bash".into(),
            description: "ls".into(),
            decision: ApprovalDecision::Pending,
            questions: vec![],
            plan: None,
        };
        items.insert(2, message(&turns[0], waiting));
        ui.load(cx, &task, (turns, items));
        let place = ui.pane.read_with(cx, |pane, _| pane.blocks().iter().position(|block| *block == Block::Item(2)).unwrap());
        let blank = ui.pane.read_with(cx, |pane, _| pane.drawn.blank.clone());
        assert!(!blank.contains(&place) && blank.contains(&(place + 4)), "{place} {blank:?}");
    }

    #[gpui_kit::test]
    fn an_interruption_is_shown_ahead_of_what_is_queued(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = Session { status: SessionStatus::Running, ..session() };
        let at = |prompt: &str, status, created_at_ms| Turn { created_at_ms, ..turn(&task, prompt, status) };
        let running = at("做着的", TurnStatus::Running, 1);
        let queued = [at("排一", TurnStatus::Queued, 2), at("排二", TurnStatus::Queued, 3)];
        let items = [&running, &queued[0], &queued[1]].map(question).to_vec();
        ui.load(cx, &task, ([vec![running.clone()], queued.to_vec()].concat(), items));

        // 和后台说的顺序一样：先是新的一条，然后是往后挪了的
        let urgent = at("纠偏", TurnStatus::Queued, 10);
        let moved = [Turn { created_at_ms: 11, ..queued[0].clone() }, Turn { created_at_ms: 12, ..queued[1].clone() }];
        ui.pane.update(cx, |pane, cx| {
            pane.apply_stream_updates(vec![question(&urgent)], vec![], vec![], cx);
            pane.apply_turn_updates([vec![urgent.clone()], moved.to_vec()].concat(), cx);
        });
        ui.settle(cx);
        let asked = ui.pane.read_with(cx, |pane, _| {
            let questions = pane.blocks().into_iter().filter_map(|block| match block {
                Block::Question(ix) => match &pane.items[ix].payload {
                    TimelineItemPayload::UserMessage { text, .. } => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            });
            questions.collect::<Vec<_>>()
        });
        assert_eq!(asked, ["做着的", "纠偏", "排一", "排二"]);
        // 之后的输出还能对上原来的那一项
        let reply = answer(&running, "好");
        ui.pane.update(cx, |pane, cx| {
            pane.apply_stream_updates(vec![reply.clone()], vec![], vec![], cx);
            assert!(pane.item_index.iter().all(|(id, &ix)| pane.items[ix].id == *id));
        });
    }
}
