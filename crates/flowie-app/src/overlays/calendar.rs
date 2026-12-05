//! Month calendar popup (⌘⇧C): days that have dated bullets get a dot,
//! days with a journal page get a ring. Click a day to open its journal
//! page; ⌥-click to search bullets dated that day.

use std::collections::HashMap;

use chrono::{Datelike, Local, NaiveDate};
use flowie_core::{journal, markup, search::today};
use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent, SharedString, Window};

use crate::app::i18n::t;
use crate::outline::{Outline, ShowCalendar};

pub struct Calendar {
    pub year: i32,
    pub month: u32,
    /// date -> number of bullets mentioning it
    pub counts: HashMap<String, usize>,
    scan: Option<gpui::Task<()>>,
}

impl Outline {
    pub fn show_calendar(&mut self, _: &ShowCalendar, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_calendar(cx);
    }

    pub fn toggle_calendar(&mut self, cx: &mut Context<Self>) {
        if self.calendar.take().is_some() {
            cx.notify();
            return;
        }
        let now = Local::now();
        self.calendar = Some(Calendar { year: now.year(), month: now.month(), counts: HashMap::new(), scan: None });
        let task = self.scan_nodes(
            1,
            |outline| outline.calendar.is_some(),
            |counts: &mut HashMap<String, usize>, _, node, _| {
                if node.text.len() >= 10 && node.text.contains('-') {
                    for date in markup::dates(&node.text) {
                        *counts.entry(date.to_string()).or_default() += 1;
                    }
                }
            },
            |outline, counts, cx| {
                if let Some(calendar) = outline.calendar.as_mut() {
                    calendar.counts = counts;
                    calendar.scan = None;
                    cx.notify();
                }
            },
            cx,
        );
        self.calendar.as_mut().unwrap().scan = Some(task);
        cx.notify();
    }

    fn shift_month(&mut self, delta: i32, cx: &mut Context<Self>) {
        if let Some(c) = self.calendar.as_mut() {
            let m = c.year * 12 + c.month as i32 - 1 + delta;
            c.year = m.div_euclid(12);
            c.month = (m.rem_euclid(12) + 1) as u32;
        }
        cx.notify();
    }

    pub fn render_calendar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let c = self.calendar.as_ref()?;
        let theme = self.theme;
        let first = NaiveDate::from_ymd_opt(c.year, c.month, 1)?;
        let next =
            if c.month == 12 { NaiveDate::from_ymd_opt(c.year + 1, 1, 1)? } else { NaiveDate::from_ymd_opt(c.year, c.month + 1, 1)? };
        let days = (next - first).num_days() as u32;
        let lead = first.weekday().num_days_from_monday();
        let today = today();
        let title: SharedString = {
            let months = [
                t!("calendar.month.jan"),
                t!("calendar.month.feb"),
                t!("calendar.month.mar"),
                t!("calendar.month.apr"),
                t!("calendar.month.may"),
                t!("calendar.month.jun"),
                t!("calendar.month.jul"),
                t!("calendar.month.aug"),
                t!("calendar.month.sep"),
                t!("calendar.month.oct"),
                t!("calendar.month.nov"),
                t!("calendar.month.dec"),
            ];
            t!("calendar.title", month = months[c.month as usize - 1], year = c.year).into()
        };
        let mut cells: Vec<AnyElement> = Vec::new();
        for _ in 0..lead {
            cells.push(div().size(px(36.)).into_any_element());
        }
        for d in 1..=days {
            let date = format!("{:04}-{:02}-{:02}", c.year, c.month, d);
            let count = c.counts.get(&date).copied().unwrap_or(0);
            let is_today = date == today;
            let has_page = journal::find_day(&self.ws.tree, &date).is_some();
            let date2 = date.clone();
            cells.push(
                div()
                    .id(SharedString::from(format!("day-{date}")))
                    .size(px(36.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .rounded(px(crate::ui::theme::R_MD))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .when(is_today, |s| s.bg(theme.row_selected).font_weight(FontWeight::BOLD))
                    .when(has_page, |s| s.border_1().border_color(theme.accent.opacity(0.6)))
                    .child(d.to_string())
                    .child(div().size(px(4.)).rounded_full().when(count > 0, |s| s.bg(theme.accent)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if ev.modifiers.alt {
                                this.calendar = None;
                                this.search_for(&format!("date:{date2}"), cx);
                            } else {
                                this.open_day(&date2, cx);
                            }
                        }),
                    )
                    .into_any_element(),
            );
        }
        let head = [
            t!("calendar.weekday.mon"),
            t!("calendar.weekday.tue"),
            t!("calendar.weekday.wed"),
            t!("calendar.weekday.thu"),
            t!("calendar.weekday.fri"),
            t!("calendar.weekday.sat"),
            t!("calendar.weekday.sun"),
        ]
        .into_iter()
        .map(|w| div().w(px(36.)).flex().justify_center().text_size(px(11.)).text_color(theme.muted).child(w));
        let nav = |icon: &'static str, delta: i32, cx: &mut Context<Self>| {
            crate::ui::button::icon_button(theme, icon, icon, theme.muted).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.shift_month(delta, cx);
                }),
            )
        };
        let top = 46.0 + crate::app::menu_bar::bar_height();
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.calendar = None;
                        cx.notify();
                    }),
                )
                .child(
                    crate::ui::surface::popover(theme, "calendar")
                        .absolute()
                        .top(px(top))
                        .right(px(36.))
                        .w(px(36. * 7. + 26.))
                        .p_3()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pb_2()
                                .child(nav("chevron-left", -1, cx))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                                .child(nav("chevron-right", 1, cx)),
                        )
                        .child(div().flex().children(head))
                        .child(div().flex().flex_wrap().children(cells))
                        .child(
                            div()
                                .pt_2()
                                .text_size(px(11.))
                                .text_color(theme.muted)
                                .child(t!("calendar.hint", alt = crate::app::platform::modifier_name("alt"))),
                        ),
                )
                .into_any_element(),
        )
    }
}
