//! Stateless full-width status/error banner component (`RenderOnce`).

use gpui::{div, prelude::*, AnyElement, App, IntoElement, SharedString, Window};

use crate::ui::styled::h_flex;
use crate::ui::theme::ActiveTheme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BannerTone {
    Danger,
    Accent,
}

/// Full-width alert banner pinned beneath the menu bar (load/save errors, updates, etc.).
#[derive(IntoElement)]
pub struct Banner {
    message: SharedString,
    tone: BannerTone,
    action: Option<AnyElement>,
}

impl Banner {
    pub fn danger(message: impl Into<SharedString>) -> Self {
        Self { message: message.into(), tone: BannerTone::Danger, action: None }
    }

    pub fn accent(message: impl Into<SharedString>) -> Self {
        Self { message: message.into(), tone: BannerTone::Accent, action: None }
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }
}

impl RenderOnce for Banner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (bg_color, border_color, text_color) = match self.tone {
            BannerTone::Danger => (theme.colors.danger.opacity(0.14), theme.colors.danger.opacity(0.35), theme.colors.danger),
            BannerTone::Accent => (theme.colors.accent.opacity(0.12), theme.colors.accent.opacity(0.32), theme.colors.text),
        };
        let base = div()
            .flex_none()
            .w_full()
            .px_4()
            .py_2()
            .bg(bg_color)
            .border_b_1()
            .border_color(border_color)
            .text_size(theme.font_size.sub)
            .text_color(text_color);

        if let Some(action) = self.action {
            base.child(h_flex().items_center().justify_between().gap_3().child(div().min_w_0().flex_1().child(self.message)).child(action))
        } else {
            base.child(self.message)
        }
    }
}
