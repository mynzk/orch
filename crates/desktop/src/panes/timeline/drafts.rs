//! 还没发出去的内容。每个任务各自留着自己写到一半的文字和图片，换走再回来还在；
//! 「新建任务」页也有自己的一份。排队的消息要修改时，也是先拿回到这里。
use super::*;

#[derive(Default)]
pub(super) struct Draft {
    text: String,
    attachments: Vec<PathBuf>,
    /// 不在眼前的时候出了什么问题，换回来时再说
    error: Option<SharedString>,
}

/// 粘贴的一批图片，正在存。存图片要一会儿，这期间可能换了任务，也可能刚把任务建好
pub(super) struct Saving {
    id: usize,
    task: Option<SessionId>,
    count: usize,
}

impl TimelinePane {
    /// 输入框里的文字。刚换了任务、还没画过时，以马上要写进去的为准
    fn composer_text(&self, cx: &App) -> String {
        match &self.restoring {
            Some(text) => text.clone(),
            None => self.composer.read(cx).value().to_string(),
        }
    }

    /// 换任务：收起眼前写到一半的，换上 `next` 的。文字要等有窗口时才能写进输入框
    pub(super) fn switch_draft(&mut self, next: Option<&SessionId>, cx: &App) {
        let leaving = Draft {
            text: self.composer_text(cx),
            attachments: std::mem::take(&mut self.attachments),
            error: None,
        };
        if !leaving.text.trim().is_empty() || !leaving.attachments.is_empty() {
            self.drafts.insert(self.shown_session().cloned(), leaving);
        }
        let entering = self.drafts.remove(&next.cloned()).unwrap_or_default();
        self.attachments = entering.attachments;
        self.restoring = Some(entering.text);
        self.composer_error = entering.error;
        self.submit_when_saved = None;
    }

    /// 把换上的草稿写进输入框。读或改输入框之前都要先做这一步
    pub(super) fn restore_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.restoring.take() else {
            return;
        };
        self.composer.update(cx, |s, cx| {
            // 这样写进去的不算一步编辑，撤销不会把它清空；光标放到最后，可以接着写
            let end = text.len();
            s.set_value(text, window, cx);
            s.set_selected_range(end..end, cx);
        });
    }

    /// 发出输入框里的内容
    pub(super) fn submit_composer(&mut self, mode: SubmitMode, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_draft(window, cx);
        let text = self.composer.read(cx).value().to_string();
        if self.saving_here() > 0 && !text.trim().is_empty() {
            self.submit_when_saved = Some(mode);
            return;
        }
        if self.submit_text(text, mode, cx) {
            self.composer.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    /// 眼前这个任务还有几张图片没存好
    pub(super) fn saving_here(&self) -> usize {
        let here = self.saving.iter().filter(|saving| saving.task.as_ref() == self.shown_session());
        here.map(|saving| saving.count).sum()
    }

    /// 把粘贴的图片存成附件
    pub(super) fn save_images(&mut self, images: Vec<PastedImage>, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_error = None;
        cx.notify();
        self.saves += 1;
        let id = self.saves;
        self.saving.push(Saving { id, task: self.shown_session().cloned(), count: images.len() });
        let dir = self.attachments_dir.clone();
        let save = cx.background_executor().spawn(async move {
            images.into_iter().map(|image| store_image(&dir, image)).collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let results = save.await;
            let _ = this.update_in(cx, |this, window, cx| this.images_saved(id, results, window, cx));
        })
        .detach();
    }

    fn images_saved(
        &mut self,
        id: usize,
        results: Vec<Result<PathBuf>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        let Some(at) = self.saving.iter().position(|saving| saving.id == id) else {
            // 任务已经移除了
            results.into_iter().flatten().for_each(|path| self.discard_image(&path));
            return;
        };
        let task = self.saving.remove(at).task;
        for result in results {
            match result {
                Ok(path) => self.attachments_of(task.as_ref()).push(path),
                Err(e) => {
                    tracing::warn!("failed to attach pasted image: {e:#}");
                    let error = Some(format!("图片添加失败：{e}").into());
                    if self.shown_session() == task.as_ref() {
                        self.composer_error = error;
                        // 少了图片，发不发由用户决定
                        self.submit_when_saved = None;
                    } else {
                        self.drafts.entry(task.clone()).or_default().error = error;
                    }
                }
            }
        }
        if self.saving_here() == 0 {
            if let Some(mode) = self.submit_when_saved.take() {
                self.submit_composer(mode, window, cx);
            }
        }
    }

    /// `task`（None 是「新建任务」页）还没发出去的图片
    pub(super) fn attachments_of(&mut self, task: Option<&SessionId>) -> &mut Vec<PathBuf> {
        if self.shown_session() == task {
            &mut self.attachments
        } else {
            &mut self.drafts.entry(task.cloned()).or_default().attachments
        }
    }

    /// 把一条消息的文字和图片放回 `task` 的输入框，已经在写的内容保留
    pub fn take_back(
        &mut self,
        task: Option<&SessionId>,
        message: Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Message { prompt, attachments, .. } = message;
        let attachments: Vec<PathBuf> = attachments.into_iter().map(PathBuf::from).collect();
        self.sent_attachments.extend(attachments.iter().cloned());
        self.attachments_of(task).extend(attachments);
        if self.shown_session() == task {
            self.restore_draft(window, cx);
            self.composer.update(cx, |s, cx| {
                // 光标可能在句子中间，不能插在那里
                let end = s.value().len();
                let gap = if end == 0 { "" } else { "\n" };
                s.set_selected_range(end..end, cx);
                s.insert(format!("{gap}{prompt}"), window, cx);
            });
            self.focus_composer(window, cx);
        } else {
            let draft = self.drafts.entry(task.cloned()).or_default();
            if !draft.text.is_empty() {
                draft.text.push('\n');
            }
            draft.text.push_str(&prompt);
        }
        cx.notify();
    }

    /// 「新建任务」页发出后、任务建好之前又写的内容，是接着对这个新任务说的，跟着带过去
    pub fn carry_draft_into(&mut self, new_task: &SessionId, cx: &mut Context<Self>) {
        if self.session.is_some() {
            return;
        }
        let text = self.composer_text(cx);
        let attachments = std::mem::take(&mut self.attachments);
        self.drafts.insert(Some(new_task.clone()), Draft { text, attachments, error: None });
        self.restoring = Some(String::new());
        for saving in self.saving.iter_mut().filter(|saving| saving.task.is_none()) {
            saving.task = Some(new_task.clone());
        }
        cx.notify();
    }

    /// 任务被移除了，它的草稿也不要了
    pub(super) fn drop_draft(&mut self, task: &SessionId) {
        self.saving.retain(|saving| saving.task.as_ref() != Some(task));
        let mut attachments = self.drafts.remove(&Some(task.clone())).unwrap_or_default().attachments;
        if self.shown_session() == Some(task) {
            self.restoring = Some(String::new());
            attachments.append(&mut self.attachments);
        }
        for path in attachments {
            self.discard_image(&path);
        }
    }

    /// 不要这张图片了。随消息发出过的不能删文件，那条消息也许还在用它
    pub(super) fn discard_image(&self, path: &Path) {
        if !self.sent_attachments.contains(path) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::test::TestWindowExt as _;

    use super::super::tests::{answer, question, scratch_dir, session, turn};
    use super::*;
    use core::prelude::v1::test;

    struct Fixture {
        window: WindowHandle<TimelinePane>,
        pane: Entity<TimelinePane>,
        events: Rc<RefCell<Vec<TimelineEvent>>>,
        dir: PathBuf,
    }

    impl Fixture {
        fn new(cx: &mut TestAppContext) -> Self {
            cx.update(gpui_kit::init);
            let dir = scratch_dir();
            std::fs::create_dir_all(&dir).unwrap();
            let window = cx.add_window(|window, cx| TimelinePane::new(dir.clone(), window, cx));
            let pane = window.root(cx).unwrap();
            let events = Rc::new(RefCell::new(Vec::new()));
            cx.update(|cx| {
                let events = events.clone();
                cx.subscribe(&pane, move |_, ev: &TimelineEvent, _| events.borrow_mut().push(ev.clone())).detach();
            });
            Self { window, pane, events, dir }
        }

        fn show(&self, cx: &mut TestAppContext, task: Option<&Session>) {
            self.pane.update(cx, |pane, cx| pane.set_session_snapshot(task.cloned(), vec![], vec![], cx));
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

        fn write(&self, cx: &mut TestAppContext, text: &str) {
            self.run(cx, |window, cx| {
                self.pane.update(cx, |pane, cx| {
                    pane.focus_composer(window, cx);
                    pane.composer.update(cx, |s, cx| s.insert(text.to_string(), window, cx));
                });
            });
        }

        fn image(&self, name: &str) -> PathBuf {
            let path = self.dir.join(name);
            std::fs::write(&path, "png").unwrap();
            path
        }

        /// 输入框里的文字和图片张数
        fn composer(&self, cx: &mut TestAppContext) -> (String, usize) {
            self.run(cx, |_, cx| {
                let pane = self.pane.read(cx);
                (pane.composer.read(cx).value().to_string(), pane.attachments.len())
            })
        }
    }

    #[gpui_kit::test]
    fn every_task_keeps_what_was_being_written_to_it(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let (one, two) = (session(), session());
        ui.write(cx, "新任务写到一半");
        ui.show(cx, Some(&one));
        assert_eq!(ui.composer(cx), (String::new(), 0));
        ui.write(cx, "给一的");
        let image = ui.image("one.png");
        ui.pane.update(cx, |pane, _| pane.attachments.push(image.clone()));

        // 连着换几次，中间没来得及画
        ui.show(cx, Some(&two));
        ui.show(cx, None);
        ui.show(cx, Some(&two));
        assert_eq!(ui.composer(cx), (String::new(), 0));
        ui.write(cx, "给二的");
        ui.show(cx, Some(&one));
        assert_eq!(ui.composer(cx), ("给一的".into(), 1));
        // 光标在最后，可以接着写；撤销不会变出别的任务的内容
        ui.write(cx, "，接着写");
        assert_eq!(ui.composer(cx).0, "给一的，接着写");
        for _ in 0..5 {
            ui.run(cx, |window, cx| window.press("secondary-z", cx));
        }
        assert_eq!(ui.composer(cx).0, "给一的");
        // 同一个任务重新加载不影响正在写的
        ui.write(cx, "！");
        let before = ui.composer(cx);
        ui.show(cx, Some(&one));
        assert_eq!(ui.composer(cx), before);
        ui.show(cx, None);
        assert_eq!(ui.composer(cx).0, "新任务写到一半");

        // 刚换过去、还没画，就点了发送：发的是这个任务的草稿，发完就没有了
        ui.show(cx, Some(&two));
        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.pane.update(cx, |pane, cx| pane.submit_composer(SubmitMode::NormalOrQueue, window, cx))
        })
        .unwrap();
        match ui.events.borrow().iter().find(|ev| matches!(ev, TimelineEvent::SubmitTurn { .. })).unwrap() {
            TimelineEvent::SubmitTurn { session_id, prompt, attachments, .. } => {
                assert_eq!((session_id, prompt.as_str(), attachments.len()), (&two.id, "给二的", 0));
            }
            _ => unreachable!(),
        }
        ui.show(cx, None);
        ui.show(cx, Some(&two));
        assert_eq!(ui.composer(cx), (String::new(), 0));

        // 移除任务：草稿和它的图片都不要了；随消息发出过的图片要留着
        let sent = ui.image("sent.png");
        ui.pane.update(cx, |pane, cx| {
            pane.sent_attachments.insert(sent.clone());
            pane.attachments_of(Some(&one.id)).push(sent.clone());
            pane.forget_session(&one.id, cx);
        });
        ui.show(cx, Some(&one));
        assert_eq!(ui.composer(cx), (String::new(), 0));
        assert!(!image.exists() && sent.exists());
        // 移除的就是眼前这个
        ui.write(cx, "不要了");
        ui.pane.update(cx, |pane, cx| pane.forget_session(&one.id, cx));
        ui.show(cx, None);
        ui.show(cx, Some(&one));
        assert_eq!(ui.composer(cx), (String::new(), 0));
        std::fs::remove_dir_all(&ui.dir).unwrap();
    }

    /// 剪贴板里的一张图片
    fn picture(format: ImageFormat) -> ClipboardItem {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4)).write_to(&mut png, image::ImageFormat::Png).unwrap();
        ClipboardItem { entries: vec![ClipboardEntry::Image(Image { format, bytes: png.into_inner(), id: 1 })] }
    }

    /// 粘贴，趁图片还没存好做点别的，再等它存好
    fn paste_and(
        ui: &Fixture,
        cx: &mut TestAppContext,
        item: ClipboardItem,
        meanwhile: impl FnOnce(&mut TimelinePane, &mut Window, &mut Context<TimelinePane>),
    ) {
        cx.update_window(ui.window.into(), |_, window, cx| {
            window.render_frame(cx);
            ui.pane.update(cx, |pane, cx| {
                assert!(pane.handle_paste(&item, window, cx));
                assert_eq!(pane.saving_here(), 1);
                meanwhile(pane, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(ui.pane.read_with(cx, |pane, _| pane.saving.is_empty()));
    }

    #[gpui_kit::test]
    fn a_pasted_image_goes_to_the_task_it_was_pasted_into(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let (one, two) = (session(), session());
        let files = |ui: &Fixture| std::fs::read_dir(&ui.dir).unwrap().count();
        ui.show(cx, Some(&one));
        paste_and(&ui, cx, picture(ImageFormat::Png), |pane, _, cx| {
            pane.set_session_snapshot(Some(two.clone()), vec![], vec![], cx)
        });
        assert_eq!(ui.composer(cx).1, 0);
        ui.show(cx, Some(&one));
        assert_eq!(ui.composer(cx).1, 1);

        // 在「新建任务」页粘贴的，存好之前任务建好了：跟着到新任务里
        let created = session();
        ui.show(cx, None);
        paste_and(&ui, cx, picture(ImageFormat::Png), |pane, _, cx| {
            pane.carry_draft_into(&created.id, cx);
            pane.set_session_snapshot(Some(created.clone()), vec![], vec![], cx);
        });
        assert_eq!(ui.composer(cx).1, 1);
        ui.show(cx, None);
        assert_eq!(ui.composer(cx).1, 0);

        // 存好之前任务已经移除：图片也不留下
        ui.show(cx, Some(&two));
        assert_eq!(files(&ui), 2);
        paste_and(&ui, cx, picture(ImageFormat::Png), |pane, _, cx| {
            pane.forget_session(&two.id, cx);
            pane.set_session_snapshot(None, vec![], vec![], cx);
        });
        assert_eq!((ui.composer(cx).1, files(&ui)), (0, 2));
        assert!(ui.pane.read_with(cx, |pane, _| pane.drafts.values().all(|draft| draft.attachments.len() == 1)));
        std::fs::remove_dir_all(&ui.dir).unwrap();
    }

    #[gpui_kit::test]
    fn a_message_waits_for_its_images_before_it_goes_out(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        ui.show(cx, Some(&task));
        let sent = |ui: &Fixture| -> Vec<(String, usize)> {
            let events = ui.events.take();
            let sent = events.into_iter().filter_map(|ev| match ev {
                TimelineEvent::SubmitTurn { prompt, attachments, .. } => Some((prompt, attachments.len())),
                _ => None,
            });
            sent.collect()
        };
        let submit = |pane: &mut TimelinePane, window: &mut Window, cx: &mut Context<TimelinePane>| {
            pane.submit_composer(SubmitMode::NormalOrQueue, window, cx)
        };
        ui.write(cx, "看这张图");
        paste_and(&ui, cx, picture(ImageFormat::Png), |pane, window, cx| {
            submit(pane, window, cx);
            assert_eq!(pane.written(cx), "看这张图");
        });
        assert_eq!(sent(&ui), [("看这张图".into(), 1)]);
        assert_eq!(ui.composer(cx), (String::new(), 0));

        // 还没写字时按的发送不算数，免得存好时把刚开始写的发出去
        paste_and(&ui, cx, picture(ImageFormat::Png), submit);
        assert_eq!((sent(&ui), ui.composer(cx).1), (vec![], 1));
        // 图片存不了：说明原因，不会少了图片就发出去
        ui.write(cx, "再看这张");
        let broken = ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image { format: ImageFormat::Bmp, bytes: vec![0; 8], id: 2 })],
        };
        paste_and(&ui, cx, broken, submit);
        assert_eq!((sent(&ui), ui.composer(cx)), (vec![], ("再看这张".into(), 1)));
        assert!(ui.pane.read_with(cx, |pane, _| pane.composer_error.is_some()));
        // 别的任务里有图片存不了：不耽误这里发送，换回去时再说
        let other = session();
        ui.show(cx, Some(&other));
        let broken = ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image { format: ImageFormat::Bmp, bytes: vec![0; 8], id: 3 })],
        };
        cx.update_window(ui.window.into(), |_, window, cx| {
            ui.pane.update(cx, |pane, cx| {
                assert!(pane.handle_paste(&broken, window, cx));
                pane.set_session_snapshot(Some(task.clone()), vec![], vec![], cx);
                assert!(pane.handle_paste(&picture(ImageFormat::Png), window, cx));
                submit(pane, window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(sent(&ui), [("再看这张".into(), 2)]);
        let error = |cx: &mut TestAppContext| ui.pane.read_with(cx, |pane, _| pane.composer_error.is_some());
        assert!(!error(cx));
        ui.show(cx, Some(&other));
        assert!(error(cx));
        ui.show(cx, Some(&task));
        assert!(!error(cx));

        // 等的时候换走了：留作草稿，不会发到别的任务里
        ui.write(cx, "最后一张");
        paste_and(&ui, cx, picture(ImageFormat::Png), |pane, window, cx| {
            submit(pane, window, cx);
            pane.set_session_snapshot(Some(session()), vec![], vec![], cx);
        });
        assert_eq!((sent(&ui), ui.composer(cx)), (vec![], (String::new(), 0)));
        ui.show(cx, Some(&task));
        assert_eq!(ui.composer(cx), ("最后一张".into(), 1));
        std::fs::remove_dir_all(&ui.dir).unwrap();
    }

    #[gpui_kit::test]
    fn the_command_menu_does_not_follow_to_another_task(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let (one, two) = (session(), session());
        ui.show(cx, Some(&one));
        ui.write(cx, "/co");
        let menu = |cx: &mut TestAppContext| ui.run(cx, |window, _| window.try_find("command-menu").is_some());
        assert!(menu(cx));
        let asked = |ui: &Fixture| {
            ui.events.borrow().iter().filter(|ev| matches!(ev, TimelineEvent::ListCommands(_))).count()
        };
        let before = asked(&ui);
        ui.show(cx, Some(&two));
        assert!(!menu(cx));
        assert_eq!(asked(&ui), before);
        // 换上的草稿里有汉字，原来的光标位置落在字中间也没关系
        ui.write(cx, "/修改");
        ui.show(cx, Some(&one));
        ui.show(cx, Some(&two));
        assert_eq!(ui.composer(cx).0, "/修改");
        std::fs::remove_dir_all(&ui.dir).unwrap();
    }

    #[gpui_kit::test]
    fn what_is_written_while_a_task_is_being_created_follows_it(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let created = session();
        ui.write(cx, "顺便再");
        ui.pane.update(cx, |pane, cx| pane.carry_draft_into(&created.id, cx));
        ui.show(cx, Some(&created));
        assert_eq!(ui.composer(cx).0, "顺便再");
        ui.show(cx, None);
        assert_eq!(ui.composer(cx).0, "");
        // 已经在看别的任务，就不动它的
        let other = session();
        ui.show(cx, Some(&other));
        ui.write(cx, "别的");
        ui.pane.update(cx, |pane, cx| pane.carry_draft_into(&session().id, cx));
        assert_eq!(ui.composer(cx).0, "别的");
        std::fs::remove_dir_all(&ui.dir).unwrap();
    }

    #[gpui_kit::test]
    fn a_queued_message_can_be_taken_back_or_dropped(cx: &mut TestAppContext) {
        let ui = Fixture::new(cx);
        let task = session();
        let running = turn(&task, "正在做的", TurnStatus::Running);
        let queued = turn(&task, "排队的", TurnStatus::Queued);
        let mut waiting = question(&queued);
        let image = ui.image("queued.png").to_string_lossy().into_owned();
        waiting.payload = TimelineItemPayload::UserMessage { text: "排队的".into(), attachments: vec![image.clone()] };
        let asked = question(&running);
        let items = vec![asked.clone(), answer(&running, "好"), waiting.clone()];
        ui.pane.update(cx, |pane, cx| {
            pane.set_session_snapshot(Some(task.clone()), vec![running.clone(), queued.clone()], items, cx)
        });

        // 只有排队的能拿回来，它没有回退；正在做的反过来
        let has = |cx: &mut TestAppContext, id: String| {
            ui.run(cx, |window, _| window.try_find(SharedString::from(id)).is_some())
        };
        assert!(has(cx, format!("edit-queued-{}", queued.id.as_str())));
        assert!(!has(cx, format!("rewind-{}", waiting.id.as_str())));
        assert!(!has(cx, format!("edit-queued-{}", running.id.as_str())));
        assert!(has(cx, format!("rewind-{}", asked.id.as_str())));

        for button in ["edit-queued", "drop-queued"] {
            let id = format!("{button}-{}", queued.id.as_str());
            ui.run(cx, |window, cx| window.click(SharedString::from(id), cx));
        }
        let taken: Vec<_> = ui
            .events
            .borrow()
            .iter()
            .filter_map(|ev| match ev {
                TimelineEvent::TakeFromQueue { session_id, turn_id, edit } => {
                    assert_eq!((session_id, turn_id), (&task.id, &queued.id));
                    Some(edit.clone().map(|message| (message.prompt, message.attachments)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(taken, [Some(("排队的".into(), vec![image.clone()])), None]);

        // 后台确认拿掉之后：对话里没有了，内容接在已经写的后面
        let message = || Message { prompt: "排队的".into(), attachments: vec![image.clone()], sent_at: Instant::now() };
        ui.write(cx, "已经写的");
        ui.run(cx, |window, cx| {
            ui.pane.update(cx, |pane, cx| {
                // 光标在句子中间也不能插在那里
                pane.composer.update(cx, |s, cx| s.set_selected_range(6..6, cx));
                pane.remove_turn(&queued.id, cx);
                pane.take_back(Some(&task.id), message(), window, cx);
            })
        });
        assert_eq!(ui.composer(cx), ("已经写的\n排队的".into(), 1));
        ui.pane.read_with(cx, |pane, _| {
            assert_eq!((pane.turns.len(), pane.items.len(), pane.item_index.len()), (1, 2, 2));
        });

        // 等确认的时候换了任务：放进它自己的草稿，不打扰眼前这个
        ui.show(cx, Some(&session()));
        ui.run(cx, |window, cx| {
            ui.pane.update(cx, |pane, cx| pane.take_back(Some(&task.id), message(), window, cx))
        });
        assert_eq!(ui.composer(cx), (String::new(), 0));
        ui.show(cx, Some(&task));
        assert_eq!(ui.composer(cx), ("已经写的\n排队的\n排队的".into(), 2));
        std::fs::remove_dir_all(&ui.dir).unwrap();
    }
}
