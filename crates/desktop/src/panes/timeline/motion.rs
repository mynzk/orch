//! 等待时一直在动的小图案。
//!
//! 它们只画一次，之后每一帧由窗口直接挪动已经画好的图案，不重新渲染对话。
//! 不要换成 `with_animation`（组件库的 `Spinner` 也是用它）：那样每动一帧都要重画整个对话，
//! 任务什么都没输出时，在 120 Hz 的屏幕上也要占掉四分之一个核。
use std::time::Duration;

use gpui_kit::component::{h_flex, ActiveTheme as _, IconName, IconNamed as _};
use gpui_kit::*;

const DOT: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><circle cx="5" cy="5" r="5"/></svg>"#;

/// 转圈的小图标
pub(super) fn spinner(cx: &App) -> impl IntoElement {
    let turning = TimedTransformation::rotation(Duration::from_millis(800), Transformation::default())
        .with_easing(Easing::EaseInOut)
        .with_max_fps(30.);
    svg()
        .path(IconName::Loader.path())
        .size_3()
        .flex_shrink_0()
        .text_color(cx.theme().muted_foreground)
        .with_timed_transformation(turning)
}

/// 三个点，亮光从左走到右，再走回来
pub(super) fn working_dots(cx: &App) -> impl IntoElement {
    const SWEEP: Duration = Duration::from_millis(1400);
    const DIM: f32 = 0.3;
    // 中间的点来回各经过一次，所以快一倍
    let dots = [(SWEEP, 1., DIM), (SWEEP / 2, DIM, 1.), (SWEEP, DIM, 1.)];
    let color = cx.theme().muted_foreground;
    h_flex().gap(px(3.5)).children(dots.map(|(period, from, to)| {
        let glow = TimedTransformation::new(period)
            .from(Transformation::alpha(from))
            .to(Transformation::alpha(to))
            .with_easing(Easing::EaseInOut)
            .alternate()
            .with_max_fps(20.);
        svg().data(DOT).size(px(4.5)).text_color(color).with_timed_transformation(glow)
    }))
}
