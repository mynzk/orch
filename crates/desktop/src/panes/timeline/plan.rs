//! 方案做好之后的卡片：看完批准，或者写下哪里要改再退回去。
//! 还有输入框上方那几行：Agent 留在后台、还没结束的事情，和停止之后没有执行的消息。
use agent_protocol::{ApprovalReply, BackgroundKind, Plan};
use gpui_kit::component::Disableable as _;

use super::*;

/// 正在写的修改意见。换到别的任务再回来还在
pub(super) struct PlanForm {
    feedback: Entity<TextareaState>,
    _subscription: Subscription,
}

impl TimelinePane {
    /// 等着用户批准的方案
    fn open_plans(&self) -> impl Iterator<Item = (&TurnId, &ApprovalId)> {
        self.items.iter().filter_map(|item| match &item.payload {
            TimelineItemPayload::ApprovalRequest {
                approval_id,
                decision: ApprovalDecision::Pending,
                plan: Some(_),
                ..
            } => Some((&item.turn_id, approval_id)),
            _ => None,
        })
    }

    /// 这一轮停下来是在等用户批准方案
    pub(super) fn is_proposing(&self, turn: &Turn) -> bool {
        turn.status == TurnStatus::WaitingApproval && self.open_plans().any(|(id, _)| *id == turn.id)
    }

    /// 给新出现的方案准备好写意见的地方，已经有结果的收走
    pub(super) fn sync_plan_forms(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for item in &self.items {
            if let TimelineItemPayload::ApprovalRequest { approval_id, decision, .. } = &item.payload {
                if *decision != ApprovalDecision::Pending {
                    self.plan_forms.remove(approval_id);
                }
            }
        }
        let new: Vec<ApprovalId> =
            self.open_plans().map(|(_, id)| id.clone()).filter(|id| !self.plan_forms.contains_key(id)).collect();
        for id in new {
            let feedback = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(1, 6)
                    .placeholder("哪里要改？写在这里，再退回去…")
                    .submit_on_enter(true)
            });
            let subscription = cx.subscribe_in(&feedback, window, {
                let id = id.clone();
                move |this, _, event, _, cx| match event {
                    InputEvent::Change => cx.notify(),
                    // 没写意见时按回车多半是误触，要退回就点按钮
                    InputEvent::PressEnter { shift: false, .. } if this.plan_feedback(&id, cx).is_some() => {
                        this.return_plan(&id, cx)
                    }
                    _ => {}
                }
            });
            self.plan_forms.insert(id, PlanForm { feedback, _subscription: subscription });
        }
    }

    fn plan_feedback(&self, id: &ApprovalId, cx: &App) -> Option<String> {
        let written = self.plan_forms.get(id)?.feedback.read(cx).value().trim().to_string();
        Some(written).filter(|text| !text.is_empty())
    }

    fn return_plan(&mut self, id: &ApprovalId, cx: &mut Context<Self>) {
        let feedback = self.plan_feedback(id, cx);
        let reply = ApprovalReply { feedback, ..ApprovalDecision::Deny.into() };
        cx.emit(TimelineEvent::ResolveApproval { approval_id: id.clone(), reply });
    }

    /// 批准之后可以怎么继续：按钮上的字，和要换成的访问模式
    fn ways_to_approve(&self, plan: &Plan) -> Vec<(&'static str, Option<String>)> {
        if !plan.choose_mode {
            return vec![("批准", None)];
        }
        let provider = self.session.as_ref().map(|s| &s.provider_id);
        let modes = self.providers.iter().find(|p| Some(&p.id) == provider).map(|p| p.access_modes.as_slice());
        let listed = |id: &str| modes.unwrap_or_default().iter().any(|mode| mode.id == id);
        // 同一种模式，新旧版本的叫法不一样
        let ask = if listed("manual") { "manual" } else { "default" };
        vec![("批准，自动接受修改", Some("acceptEdits".into())), ("批准，逐项确认", Some(ask.into()))]
    }

    pub(super) fn render_plan(&self, id: &ApprovalId, plan: &Plan, cx: &mut Context<Self>) -> AnyElement {
        // 渲染之前都会先备好
        let Some(form) = self.plan_forms.get(id) else {
            return div().into_any_element();
        };
        let muted_fg = cx.theme().muted_foreground;
        let has_feedback = self.plan_feedback(id, cx).is_some();
        let approve = self.ways_to_approve(plan).into_iter().enumerate().map(|(nth, (label, access_mode))| {
            let approval_id = id.clone();
            Button::new(SharedString::from(format!("approve-{nth}-{}", id.as_str())))
                .xsmall()
                .map(|button| if nth == 0 { button.primary() } else { button.secondary() })
                .label(label)
                // 批准时带不上意见，直接批准的话写好的就没了
                .disabled(has_feedback)
                .on_click(cx.listener(move |_, _, _, cx| {
                    let reply = ApprovalReply { access_mode: access_mode.clone(), ..ApprovalDecision::AllowOnce.into() };
                    cx.emit(TimelineEvent::ResolveApproval { approval_id: approval_id.clone(), reply });
                }))
        });
        let approve: Vec<_> = approve.collect();
        let returned = id.clone();
        v_flex()
            .p_3()
            .gap_3()
            .rounded_xl()
            .border_1()
            .border_color(cx.theme().info)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(Icon::new(Lucide::ListTodo).small())
                    .child("方案做好了，批准后开始动手"),
            )
            .child(if plan.text.is_empty() {
                div().text_sm().text_color(muted_fg).child("Agent 没有把方案单独写下来，看看它上面说的。")
            } else {
                div().text_sm().child(self.markdown(id.as_str(), &plan.text, cx))
            })
            .child(Textarea::new(&form.feedback).small())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .children(approve)
                    .child(
                        Button::new(SharedString::from(format!("return-{}", id.as_str())))
                            .xsmall()
                            .map(|button| if has_feedback { button.primary() } else { button.ghost() })
                            .label("退回修改")
                            .tooltip(if has_feedback { "按意见改好后再给你看" } else { "没有写意见，Agent 会来问你哪里要改" })
                            .on_click(cx.listener(move |this, _, _, cx| this.return_plan(&returned, cx))),
                    )
                    .when(has_feedback, |el| {
                        el.child(div().text_xs().text_color(muted_fg).child("清空意见后才能批准"))
                    }),
            )
            .into_any_element()
    }

    /// 用户点过停止，排队的消息都停住了。这一轮还没停好时不算
    pub(super) fn queue_held(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.queue_held && s.status == SessionStatus::Idle)
    }

    /// 停住的消息有几条，以及让它们接着执行的按钮
    pub(super) fn render_held_queue(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session_id = self.session.as_ref().filter(|_| self.queue_held())?.id.clone();
        let count = self.turns.iter().filter(|turn| turn.status == TurnStatus::Queued).count();
        let text = format!("排队的 {count} 条消息已暂停，点继续或发新消息后按顺序执行");
        (count > 0).then(|| {
            h_flex()
                .id("held-queue")
                .test_support()
                .role(Role::Status)
                .aria_label(text.clone())
                .px_1()
                .gap_1p5()
                .items_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(Lucide::Pause).xsmall().flex_shrink_0())
                .child(div().min_w_0().truncate().child(text))
                .child(Button::new("resume-queue").ghost().xsmall().label("继续").on_click(cx.listener(
                    move |_, _, _, cx| cx.emit(TimelineEvent::ResumeQueue(session_id.clone())),
                )))
                .into_any_element()
        })
    }

    /// 停止后台命令的请求有结果了，不管成没成，按钮恢复原样
    pub fn finish_stopping_background(&mut self, session_id: &SessionId, cx: &mut Context<Self>) {
        self.stopping_background.take_if(|stopping| stopping == session_id);
        cx.notify();
    }

    /// Agent 留在后台、还没结束的
    pub(super) fn render_background(&self, is_running: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.session.as_ref().filter(|s| !s.background.is_empty())?;
        let names: Vec<String> = session
            .background
            .iter()
            .map(|task| match task.kind {
                BackgroundKind::Command => task.description.clone(),
                BackgroundKind::Agent => format!("子任务「{}」", task.description),
            })
            .collect();
        let text = format!("后台还在运行：{}", names.join("、"));
        let stopping = self.stopping_background.as_ref() == Some(&session.id);
        let session_id = session.id.clone();
        Some(
            h_flex()
                .id("background")
                .test_support()
                .role(Role::Status)
                .aria_label(text.clone())
                .px_1()
                .gap_1p5()
                .items_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(Lucide::Terminal).xsmall().flex_shrink_0())
                .child(div().min_w_0().truncate().child(text))
                // 正在执行时，要停的是这一轮，后台的会一起停
                .when(!is_running, |el| {
                    el.child(
                        Button::new("stop-background")
                            .ghost()
                            .xsmall()
                            .label(if stopping { "正在停止…" } else { "停止" })
                            .disabled(stopping)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.stopping_background = Some(session_id.clone());
                                cx.emit(TimelineEvent::StopBackground(session_id.clone()));
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use agent_protocol::{AccessModeInfo, BackgroundTask, PLAN_TOOL};
    use gpui_kit::test::TestWindowExt as _;

    use super::super::activity::{details, Activity, ActivityState, Detail};
    use super::super::tests::{message, question, scratch_dir, session, turn};
    use super::*;
    use core::prelude::v1::test;

    fn proposal(turn: &Turn, decision: ApprovalDecision, plan: Plan) -> TimelineItem {
        let payload = TimelineItemPayload::ApprovalRequest {
            approval_id: ApprovalId::new(),
            tool_name: PLAN_TOOL.into(),
            description: String::new(),
            decision,
            questions: vec![],
            plan: Some(plan),
        };
        message(turn, payload)
    }

    fn id_of(item: &TimelineItem) -> ApprovalId {
        match &item.payload {
            TimelineItemPayload::ApprovalRequest { approval_id, .. } => approval_id.clone(),
            _ => unreachable!(),
        }
    }

    struct Fixture {
        window: WindowHandle<TimelinePane>,
        pane: Entity<TimelinePane>,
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
                cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| events.borrow_mut().push(ev.clone())).detach();
            });
            Self { window, pane, events }
        }

        fn show(&self, cx: &mut TestAppContext, task: &Session, turn: &Turn, item: &TimelineItem) {
            self.pane.update(cx, |pane, cx| {
                let items = vec![question(turn), item.clone()];
                pane.set_session_snapshot(Some(task.clone()), vec![turn.clone()], items, cx)
            });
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
            cx.run_until_parked();
            out
        }

        fn click(&self, cx: &mut TestAppContext, id: &str) {
            self.run(cx, |window, cx| window.click(SharedString::from(id.to_string()), cx));
        }

        fn label(&self, cx: &mut TestAppContext, id: &str) -> Option<String> {
            self.run(cx, |window, _| {
                let found = window.try_find(SharedString::from(id.to_string()));
                found.and_then(|el| el.label().map(Into::into))
            })
        }

        fn write(&self, cx: &mut TestAppContext, id: &ApprovalId, text: &'static str) {
            self.run(cx, |window, cx| {
                let input = self.pane.read(cx).plan_forms[id].feedback.clone();
                input.update(cx, |s, cx| {
                    s.focus(window, cx);
                    s.set_value(text, window, cx)
                });
            });
        }

        /// 刚刚作出的答复
        fn replies(&self) -> Vec<(ApprovalId, ApprovalReply)> {
            let reply = |ev| match ev {
                TimelineEvent::ResolveApproval { approval_id, reply } => Some((approval_id, reply)),
                _ => None,
            };
            self.events.borrow_mut().drain(..).filter_map(reply).collect()
        }
    }

    #[gpui_kit::test]
    fn a_plan_is_approved_into_a_mode_or_sent_back_with_notes(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let mode = |id: &str| AccessModeInfo { id: id.into(), label: id.into(), description: String::new() };
        let provider = |modes: &[&str]| ProviderInfo {
            id: ProviderId::ClaudeCode,
            display_name: "Claude".into(),
            available: true,
            binary_path: None,
            models: vec![],
            access_modes: modes.iter().map(|id| mode(id)).collect(),
            default_access_mode: "manual".into(),
        };
        let task = session();
        let waiting = turn(&task, "先出方案", TurnStatus::WaitingApproval);
        let plan = |choose_mode| Plan { text: "# 方案".into(), choose_mode, feedback: None };
        let item = proposal(&waiting, ApprovalDecision::Pending, plan(true));
        let id = id_of(&item);
        let button = |name: &str| format!("{name}-{}", id.as_str());
        let approve = |mode: Option<&str>| {
            (id.clone(), ApprovalReply { access_mode: mode.map(Into::into), ..ApprovalDecision::AllowOnce.into() })
        };
        let send_back = |feedback: Option<&str>| {
            (id.clone(), ApprovalReply { feedback: feedback.map(Into::into), ..ApprovalDecision::Deny.into() })
        };

        // 批准的同时选好之后的模式；「逐项确认」在新旧版本里叫法不同
        for (modes, ask) in [(["manual", "acceptEdits"], "manual"), (["default", "acceptEdits"], "default")] {
            ui.pane.update(cx, |pane, cx| pane.set_providers(vec![provider(&modes)], cx));
            ui.show(cx, &task, &waiting, &item);
            ui.click(cx, &button("approve-0"));
            ui.click(cx, &button("approve-1"));
            assert_eq!(ui.replies(), [approve(Some("acceptEdits")), approve(Some(ask))]);
        }
        ui.pane.read_with(cx, |pane, _| assert_eq!(pane.turn_label(&waiting), "等你确认方案…"));
        assert!(ui.label(cx, "working").unwrap().starts_with("等你确认方案 · "));

        // 没写意见也能退回；按回车不行，那多半是误触
        ui.click(cx, &button("return"));
        assert_eq!(ui.replies(), [send_back(None)]);
        ui.write(cx, &id, "  ");
        ui.run(cx, |window, cx| window.press("enter", cx));
        assert_eq!(ui.replies(), []);

        // 意见可以分几行写
        ui.write(cx, &id, "一");
        ui.run(cx, |window, cx| window.press("shift-enter", cx));
        assert_eq!(ui.replies(), []);
        ui.pane.read_with(cx, |pane, cx| assert!(pane.plan_forms[&id].feedback.read(cx).value().contains('\n')));

        // 写了意见就不能直接批准，换到别的任务再回来意见还在
        ui.write(cx, &id, "先写测试 ");
        ui.click(cx, &button("approve-0"));
        assert_eq!(ui.replies(), []);
        let elsewhere = turn(&session(), "别的", TurnStatus::Completed);
        ui.show(cx, &session(), &elsewhere, &question(&elsewhere));
        ui.show(cx, &task, &waiting, &item);
        ui.run(cx, |window, cx| {
            let input = ui.pane.read(cx).plan_forms[&id].feedback.clone();
            input.update(cx, |s, cx| s.focus(window, cx));
            window.press("enter", cx);
        });
        assert_eq!(ui.replies(), [send_back(Some("先写测试"))]);
        ui.write(cx, &id, "");
        ui.click(cx, &button("return"));
        assert_eq!(ui.replies(), [send_back(None)]);

        // Agent 自己要先做方案的，批准后回到原来的模式，只有一个按钮
        let item = proposal(&waiting, ApprovalDecision::Pending, plan(false));
        let own = id_of(&item);
        ui.show(cx, &task, &waiting, &item);
        assert!(ui.run(cx, |window, _| window.try_find(SharedString::from(format!("approve-1-{}", own.as_str()))).is_none()));
        ui.click(cx, &format!("approve-0-{}", own.as_str()));
        assert_eq!(ui.replies(), [(own.clone(), ApprovalDecision::AllowOnce.into())]);

        // 有了结果，写意见的地方就收走
        let mut decided = item.clone();
        let TimelineItemPayload::ApprovalRequest { decision, .. } = &mut decided.payload else { unreachable!() };
        *decision = ApprovalDecision::AllowOnce;
        ui.pane.update(cx, |pane, cx| pane.apply_stream_updates(vec![], vec![decided], vec![], cx));
        ui.run(cx, |_, _| {});
        ui.pane.read_with(cx, |pane, _| assert!(!pane.plan_forms.contains_key(&own)));
    }

    #[test]
    fn a_reviewed_plan_can_still_be_read() {
        let turn = turn(&session(), "", TurnStatus::Running);
        let show = |decision, feedback: Option<&str>| {
            let plan = Plan { text: "# 方案".into(), choose_mode: true, feedback: feedback.map(Into::into) };
            let payload = proposal(&turn, decision, plan).payload;
            let activity = Activity::of(&payload, true).unwrap();
            (activity.title(), activity.state, details(&payload))
        };
        let plan = || Detail::Markdown("# 方案".into());
        let done = ActivityState::Done;
        assert_eq!(show(ApprovalDecision::AllowOnce, None), ("你批准了方案".into(), done, vec![plan()]));
        assert_eq!(show(ApprovalDecision::Deny, None), ("你退回了方案".into(), done, vec![plan()]));
        let notes = Detail::Text { label: "意见", body: "先写\n测试".into() };
        let sent_back = show(ApprovalDecision::Deny, Some("先写\n测试"));
        assert_eq!(sent_back, ("你退回了方案：先写 测试".into(), done, vec![plan(), notes]));

        // 提交方案的那次调用：退回时 CLI 会当成失败，回复里是给 Agent 看的话，都不用给用户看
        let call = TimelineItemPayload::ToolCall {
            call_id: "c".into(),
            tool_name: PLAN_TOOL.into(),
            input: serde_json::json!({}),
            status: ToolStatus::Failed,
            output: Some("The user reviewed the plan".into()),
        };
        let activity = Activity::of(&call, true).unwrap();
        assert_eq!((activity.title().as_str(), activity.state), ("把方案交给你看", done));
        assert_eq!(details(&call), []);
    }

    #[gpui_kit::test]
    fn what_is_left_running_is_shown_and_can_be_stopped(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let left = |kind, description: &str| BackgroundTask { id: "b".into(), kind, description: description.into() };
        let task = session();
        let done = turn(&task, "启动服务", TurnStatus::Completed);
        ui.show(cx, &task, &done, &question(&done));
        assert_eq!(ui.label(cx, "background"), None);

        let server = left(BackgroundKind::Command, "开发服务器");
        let busy = Session { background: vec![server.clone()], ..task.clone() };
        let update = |cx: &mut TestAppContext, task: &Session| {
            ui.pane.update(cx, |pane, cx| pane.update_session_meta(task.clone(), cx));
        };
        update(cx, &busy);
        assert_eq!(ui.label(cx, "background").unwrap(), "后台还在运行：开发服务器");
        ui.click(cx, "stop-background");
        // 停好之前不能再点
        ui.click(cx, "stop-background");
        let stops = |ui: &Fixture| {
            let stop = |ev| matches!(ev, TimelineEvent::StopBackground(id) if id == task.id);
            ui.events.borrow_mut().drain(..).filter(|ev| stop(ev.clone())).count()
        };
        assert_eq!(stops(&ui), 1);

        // 没停成，可以再试；停好了，下次又有命令时按钮是好的
        ui.pane.update(cx, |pane, cx| pane.finish_stopping_background(&task.id, cx));
        ui.click(cx, "stop-background");
        assert_eq!(stops(&ui), 1);
        update(cx, &task);
        assert_eq!(ui.label(cx, "background"), None);
        update(cx, &busy);
        ui.click(cx, "stop-background");
        assert_eq!(stops(&ui), 1);

        // 正在执行时要停的是这一轮，这里只说明还有什么
        let agent = left(BackgroundKind::Agent, "查资料");
        update(cx, &Session { status: SessionStatus::Running, background: vec![server, agent], ..task.clone() });
        assert_eq!(ui.label(cx, "background").unwrap(), "后台还在运行：开发服务器、子任务「查资料」");
        assert!(ui.run(cx, |window, _| window.try_find("stop-background").is_none()));
    }

    #[gpui_kit::test]
    fn messages_held_by_a_stop_wait_for_the_user_to_go_on(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        let turns = [
            turn(&task, "停掉的", TurnStatus::Cancelled),
            turn(&task, "排队一", TurnStatus::Queued),
            turn(&task, "排队二", TurnStatus::Queued),
        ];
        let items = turns.iter().map(question).collect();
        ui.pane.update(cx, |pane, cx| {
            pane.set_session_snapshot(Some(task.clone()), turns.to_vec(), items, cx)
        });
        let update = |cx: &mut TestAppContext, status: SessionStatus, queue_held: bool| {
            ui.pane.update(cx, |pane, cx| {
                pane.update_session_meta(Session { status, queue_held, ..task.clone() }, cx)
            });
        };
        let label = |cx: &mut TestAppContext| ui.pane.read_with(cx, |pane, _| pane.turn_label(&turns[1]));

        // 平常排队、以及这一轮还没停好的时候，都不用说
        for (status, held) in [(SessionStatus::Running, false), (SessionStatus::Idle, false), (SessionStatus::Running, true)] {
            update(cx, status, held);
            assert_eq!((ui.label(cx, "held-queue"), label(cx).as_str()), (None, "排队中"));
        }

        update(cx, SessionStatus::Idle, true);
        assert_eq!(label(cx), "已暂停");
        assert!(ui.label(cx, "held-queue").unwrap().starts_with("排队的 2 条消息已暂停"));
        ui.click(cx, "resume-queue");
        let resumed = |ev: &TimelineEvent| matches!(ev, TimelineEvent::ResumeQueue(id) if *id == task.id);
        assert!(ui.events.borrow_mut().drain(..).any(|ev| resumed(&ev)));

        // 用时从轮到它执行时算起，停住的那段不算
        let done = Turn {
            status: TurnStatus::Completed,
            started_at_ms: Some(turns[1].created_at_ms + 3_600_000),
            finished_at_ms: Some(turns[1].created_at_ms + 3_605_000),
            ..turns[1].clone()
        };
        assert!(ui.pane.read_with(cx, |pane, _| pane.turn_label(&done)).contains("用时 5 秒"));

        // 都拿走了就没有什么要继续的
        ui.pane.update(cx, |pane, cx| turns[1..].iter().for_each(|turn| pane.remove_turn(&turn.id, cx)));
        assert_eq!(ui.label(cx, "held-queue"), None);
    }
}
