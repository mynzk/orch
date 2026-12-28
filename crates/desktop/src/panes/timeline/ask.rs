//! Agent 向用户提问的卡片：每个问题列出它给的选项，也可以自己写。答完一起交回去。
use std::collections::BTreeSet;

use agent_protocol::Question;
use gpui_kit::component::{
    input::{Input, InputState},
    Disableable as _,
};

use super::*;

/// 正在填的回答。换到别的任务再回来，已经选的和写的还在
pub(super) struct AnswerForm {
    /// 每个问题选了哪几项
    picked: Vec<BTreeSet<usize>>,
    /// 每个问题自己写的
    written: Vec<Entity<InputState>>,
    _subscriptions: Vec<Subscription>,
}

impl AnswerForm {
    /// 按顺序对每个问题的回答：选中的几项，加上自己写的。没答的是空串
    fn answers(&self, questions: &[Question], cx: &App) -> Vec<String> {
        let answer = |(nth, question): (usize, &Question)| {
            let picked = self.picked[nth].iter().filter_map(|&ix| Some(question.options.get(ix)?.label.clone()));
            let written = self.written[nth].read(cx).value().trim().to_string();
            picked.chain((!written.is_empty()).then_some(written)).collect::<Vec<_>>().join(", ")
        };
        questions.iter().enumerate().map(answer).collect()
    }
}

impl TimelinePane {
    /// 等着用户回答的提问
    fn open_questions(&self) -> impl Iterator<Item = (&TurnId, &ApprovalId, &Vec<Question>)> {
        self.items.iter().filter_map(|item| match &item.payload {
            TimelineItemPayload::ApprovalRequest {
                approval_id,
                decision: ApprovalDecision::Pending,
                questions,
                ..
            } if !questions.is_empty() => Some((&item.turn_id, approval_id, questions)),
            _ => None,
        })
    }

    /// 这一轮停下来是在等回答，而不是等许可
    pub(super) fn is_asking(&self, turn: &Turn) -> bool {
        turn.status == TurnStatus::WaitingApproval && self.open_questions().any(|(id, ..)| *id == turn.id)
    }

    /// 给新出现的提问准备好输入框，已经有结果的收走
    pub(super) fn sync_answer_forms(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for item in &self.items {
            if let TimelineItemPayload::ApprovalRequest { approval_id, decision, .. } = &item.payload {
                if *decision != ApprovalDecision::Pending {
                    self.answer_forms.remove(approval_id);
                }
            }
        }
        let new: Vec<_> = self
            .open_questions()
            .filter(|(_, id, _)| !self.answer_forms.contains_key(*id))
            .map(|(_, id, questions)| (id.clone(), questions.len()))
            .collect();
        for (id, count) in new {
            let written: Vec<Entity<InputState>> = (0..count)
                .map(|_| cx.new(|cx| InputState::new(window, cx).placeholder("补充说明，或者写别的回答…")))
                .collect();
            let subscriptions = written
                .iter()
                .enumerate()
                .map(|(nth, input)| {
                    let id = id.clone();
                    cx.subscribe_in(input, window, move |this, _, event, window, cx| match event {
                        InputEvent::Change => cx.notify(),
                        InputEvent::PressEnter { .. } => this.finish_answer(&id, nth, window, cx),
                        _ => {}
                    })
                })
                .collect();
            let form = AnswerForm { picked: vec![BTreeSet::new(); count], written, _subscriptions: subscriptions };
            self.answer_forms.insert(id, form);
        }
    }

    /// 把焦点放进第一个提问的输入框
    #[cfg(test)]
    pub fn focus_answer(&self, window: &mut Window, cx: &mut App) {
        let form = self.answer_forms.values().next().expect("nothing is being asked");
        form.written[0].update(cx, |input, cx| input.focus(window, cx));
    }

    fn pick(&mut self, id: &ApprovalId, question: usize, option: usize, multi_select: bool, cx: &mut Context<Self>) {
        let Some(picked) = self.answer_forms.get_mut(id).and_then(|form| form.picked.get_mut(question)) else {
            return;
        };
        if !picked.remove(&option) {
            if !multi_select {
                picked.clear();
            }
            picked.insert(option);
        }
        cx.notify();
    }

    /// 在第 `nth` 个问题里按了回车：还有没回答的就去下一个，都答了才提交。只想答一部分的话点按钮
    fn finish_answer(&mut self, id: &ApprovalId, nth: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.answer_forms.get(id) else {
            return;
        };
        let Some((.., questions)) = self.open_questions().find(|(_, open, _)| *open == id) else {
            return;
        };
        let answers = form.answers(questions, cx);
        match (nth + 1..answers.len()).chain(0..=nth).find(|&ix| answers[ix].is_empty()) {
            Some(next) => form.written[next].update(cx, |input, cx| input.focus(window, cx)),
            None => self.submit_answers(id, cx),
        }
    }

    fn submit_answers(&mut self, id: &ApprovalId, cx: &mut Context<Self>) {
        let Some(form) = self.answer_forms.get(id) else {
            return;
        };
        let Some((.., questions)) = self.open_questions().find(|(_, open, _)| *open == id) else {
            return;
        };
        let answers = form.answers(questions, cx);
        if answers.iter().any(|answer| !answer.is_empty()) {
            cx.emit(TimelineEvent::ResolveApproval {
                approval_id: id.clone(),
                decision: ApprovalDecision::AllowOnce,
                answers,
            });
        }
    }

    pub(super) fn render_questions(
        &self,
        id: &ApprovalId,
        questions: &[Question],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // 渲染之前都会先备好
        let Some(form) = self.answer_forms.get(id) else {
            return div().into_any_element();
        };
        let missing = form.answers(questions, cx).iter().filter(|answer| answer.is_empty()).count();
        let muted_fg = cx.theme().muted_foreground;
        let (submit, skip) = (id.clone(), id.clone());
        v_flex()
            .p_3()
            .gap_4()
            .rounded_xl()
            .border_1()
            .border_color(cx.theme().info)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(Icon::new(Lucide::MessageCircleQuestionMark).small())
                    .child("Agent 想问你"),
            )
            .children(
                questions.iter().enumerate().map(|(nth, question)| self.render_one_question(id, form, nth, question, cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new(SharedString::from(format!("answer-{}", id.as_str())))
                            .xsmall()
                            .primary()
                            .label("提交")
                            .disabled(missing == questions.len())
                            .on_click(cx.listener(move |this, _, _, cx| this.submit_answers(&submit, cx))),
                    )
                    .child(
                        Button::new(SharedString::from(format!("skip-{}", id.as_str())))
                            .xsmall()
                            .ghost()
                            .label("跳过")
                            .tooltip("不回答，让 Agent 自己决定")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(TimelineEvent::ResolveApproval {
                                    approval_id: skip.clone(),
                                    decision: ApprovalDecision::Deny,
                                    answers: Vec::new(),
                                });
                            })),
                    )
                    .when(missing > 0 && missing < questions.len(), |el| {
                        el.child(div().text_xs().text_color(muted_fg).child(format!("还有 {missing} 个没有回答")))
                    }),
            )
            .into_any_element()
    }

    fn render_one_question(
        &self,
        id: &ApprovalId,
        form: &AnswerForm,
        nth: usize,
        question: &Question,
        cx: &mut Context<Self>,
    ) -> Div {
        let muted_fg = cx.theme().muted_foreground;
        let multi_select = question.multi_select;
        let mut note = question.header.clone();
        if multi_select {
            note = if note.is_empty() { "可多选".into() } else { format!("{note} · 可多选") };
        }
        v_flex()
            .gap_1p5()
            .when(!note.is_empty(), |el| el.child(div().text_xs().text_color(muted_fg).child(note)))
            .child(div().text_sm().child(question.question.clone()))
            .children(question.options.iter().enumerate().map(|(ix, option)| {
                let picked = form.picked[nth].contains(&ix);
                let (primary, border) = (cx.theme().primary, cx.theme().border);
                let mark = div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .mt(px(3.))
                    .size(px(14.))
                    .border_1()
                    .border_color(if picked { primary } else { muted_fg })
                    .map(|el| if multi_select { el.rounded(px(3.)) } else { el.rounded_full() })
                    .when(picked, |el| {
                        el.bg(primary).child(
                            Icon::new(IconName::Check).size(px(10.)).text_color(cx.theme().primary_foreground),
                        )
                    });
                let id = id.clone();
                h_flex()
                    .id(SharedString::from(format!("option-{}-{nth}-{ix}", id.as_str())))
                    .test_support()
                    .role(if multi_select { Role::CheckBox } else { Role::RadioButton })
                    .aria_label(option.label.clone())
                    .aria_selected(picked)
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .items_start()
                    .rounded_md()
                    .border_1()
                    .border_color(if picked { primary } else { border })
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().muted))
                    .child(mark)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().child(option.label.clone()))
                            .when(!option.description.is_empty(), |el| {
                                el.child(div().text_xs().text_color(muted_fg).child(option.description.clone()))
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(&id, nth, ix, multi_select, cx)))
            }))
            .child(Input::new(&form.written[nth]).small())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use agent_protocol::QuestionOption;
    use gpui_kit::test::TestWindowExt as _;

    use super::super::activity::{details, Activity, ActivityState, Detail};
    use super::super::tests::{message, question, scratch_dir, session, turn};
    use super::*;
    use core::prelude::v1::test;

    fn asked() -> Vec<Question> {
        let option = |label: &str| QuestionOption { label: label.into(), description: format!("{label} 的说明") };
        vec![
            Question {
                question: "用哪个数据库？".into(),
                header: "数据库".into(),
                options: vec![option("SQLite"), option("Postgres")],
                ..Default::default()
            },
            Question {
                question: "还要什么？".into(),
                options: vec![option("测试"), option("文档")],
                multi_select: true,
                ..Default::default()
            },
        ]
    }

    fn asking(turn: &Turn, id: &ApprovalId, decision: ApprovalDecision, questions: Vec<Question>) -> TimelineItem {
        let payload = TimelineItemPayload::ApprovalRequest {
            approval_id: id.clone(),
            tool_name: "AskUserQuestion".into(),
            description: "用哪个数据库？\n还要什么？".into(),
            decision,
            questions,
        };
        message(turn, payload)
    }

    #[gpui_kit::test]
    fn a_question_is_answered_with_options_or_own_words(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| TimelinePane::new(scratch_dir(), window, cx));
        let pane = window.root(cx).unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| {
                if let TimelineEvent::ResolveApproval { approval_id, decision, answers } = ev {
                    events.borrow_mut().push((approval_id.clone(), *decision, answers.clone()));
                }
            })
            .detach();
        });
        let run = |cx: &mut TestAppContext, f: &dyn Fn(&mut Window, &mut App)| {
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                f(window, cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        let task = session();
        let waiting = turn(&task, "问题", TurnStatus::WaitingApproval);
        let id = ApprovalId::new();
        let item = asking(&waiting, &id, ApprovalDecision::Pending, asked());
        let show = |cx: &mut TestAppContext, task: &Session, turn: &Turn, item: &TimelineItem| {
            pane.update(cx, |pane, cx| {
                let items = vec![question(turn), item.clone()];
                pane.set_session_snapshot(Some(task.clone()), vec![turn.clone()], items, cx)
            });
        };
        show(cx, &task, &waiting, &item);
        let click = |cx: &mut TestAppContext, name: String| {
            run(cx, &|window, cx| window.click(SharedString::from(name.clone()), cx))
        };
        let option = |question: usize, ix: usize| format!("option-{}-{question}-{ix}", id.as_str());
        let submit = format!("answer-{}", id.as_str());

        // 说的是等回答，不是等审批
        pane.read_with(cx, |pane, _| assert_eq!(pane.turn_label(&waiting), "等你回答…"));
        // 什么都没答时提交不了
        click(cx, submit.clone());
        assert!(events.borrow().is_empty());

        // 单选换一个就换过去，多选可以选几个，再点一下取消
        for (nth, ix) in [(0, 0), (0, 1), (1, 1), (1, 0), (1, 1), (1, 1)] {
            click(cx, option(nth, ix));
        }
        click(cx, submit.clone());
        assert_eq!(
            events.borrow_mut().drain(..).collect::<Vec<_>>(),
            [(id.clone(), ApprovalDecision::AllowOnce, vec!["Postgres".into(), "测试, 文档".into()])]
        );

        // 在前一个问题里按回车，后面还有没答的：不提交，去下一个问题接着答
        click(cx, option(1, 0));
        click(cx, option(1, 1));
        let write = |cx: &mut TestAppContext, nth: usize, text: &'static str| {
            run(cx, &|window, cx| {
                let input = pane.read(cx).answer_forms[&id].written[nth].clone();
                input.update(cx, |s, cx| {
                    s.focus(window, cx);
                    s.insert(text, window, cx)
                });
                window.press("enter", cx);
            });
        };
        let focused = |cx: &mut TestAppContext, nth: usize| {
            cx.update_window(window.into(), |_, window, cx| {
                pane.read(cx).answer_forms[&id].written[nth].read(cx).focus_handle(cx).is_focused(window)
            })
            .unwrap()
        };
        click(cx, option(1, 1));
        click(cx, option(1, 1));
        write(cx, 0, "再说");
        assert!(events.borrow().is_empty() && focused(cx, 1));
        // 最后一个问题答完，前面都答了，才提交
        write(cx, 1, "都要");
        assert_eq!(
            events.borrow_mut().drain(..).collect::<Vec<_>>(),
            [(id.clone(), ApprovalDecision::AllowOnce, vec!["Postgres, 再说".into(), "都要".into()])]
        );
        run(cx, &|window, cx| {
            for input in pane.read(cx).answer_forms[&id].written.clone() {
                input.update(cx, |s, cx| s.set_value("", window, cx));
            }
        });
        for ix in [0, 1] {
            click(cx, option(1, ix));
        }

        // 换到别的任务再回来，已经选的还在；自己写的接在选项后面，回车就提交
        show(cx, &session(), &turn(&session(), "别的", TurnStatus::Completed), &question(&waiting));
        run(cx, &|_, _| {});
        show(cx, &task, &waiting, &item);
        click(cx, option(0, 1));
        write(cx, 0, "DuckDB，因为快");
        assert_eq!(
            events.borrow_mut().drain(..).collect::<Vec<_>>(),
            [(id.clone(), ApprovalDecision::AllowOnce, vec!["DuckDB，因为快".into(), "测试, 文档".into()])]
        );
        click(cx, format!("skip-{}", id.as_str()));
        assert_eq!(events.borrow_mut().drain(..).collect::<Vec<_>>(), [(id.clone(), ApprovalDecision::Deny, vec![])]);

        // 有结果之后，填的内容就收走了
        let mut answered = item.clone();
        answered.payload = asking(&waiting, &id, ApprovalDecision::AllowOnce, asked()).payload;
        pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![], vec![answered], vec![], cx));
        run(cx, &|_, _| {});
        pane.read_with(cx, |pane, _| assert!(pane.answer_forms.is_empty()));
    }

    #[test]
    fn an_answered_question_shows_the_answers() {
        let turn = turn(&session(), "问题", TurnStatus::Running);
        let mut questions = asked();
        questions[0].answer = Some("SQLite".into());
        let of = |decision, questions| asking(&turn, &ApprovalId::new(), decision, questions).payload;

        let answered = of(ApprovalDecision::AllowOnce, questions.clone());
        let activity = Activity::of(&answered, true).unwrap();
        assert_eq!((activity.title().as_str(), activity.state), ("你回答了：SQLite", ActivityState::Done));
        let body = "用哪个数据库？\n→ SQLite\n\n还要什么？\n→ 没有回答".to_string();
        assert_eq!(details(&answered), [Detail::Text { label: "问答", body }]);
        let skipped = of(ApprovalDecision::Deny, asked());
        assert_eq!(Activity::of(&skipped, true).unwrap().title(), "你跳过了提问");
        // 没回答就停下了
        let left = of(ApprovalDecision::Pending, asked());
        assert_eq!(Activity::of(&left, false).unwrap().title(), "没有回答");

        // 工具调用那一行说问了什么，不把参数原样摆出来
        let call = TimelineItemPayload::ToolCall {
            call_id: "c".into(),
            tool_name: "AskUserQuestion".into(),
            input: serde_json::json!({ "questions": [
                { "question": "用哪个？", "options": [{ "label": "甲", "description": "快" }, { "label": "乙" }] }
            ] }),
            status: ToolStatus::Succeeded,
            output: Some("Your questions have been answered".into()),
        };
        let body = "用哪个？\n- 甲：快\n- 乙".to_string();
        assert_eq!(details(&call), [Detail::Text { label: "问题", body }]);
    }
}
