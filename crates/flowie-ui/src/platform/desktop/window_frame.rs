//! Window decorations on Linux. Flowie asks for server-side decorations, which KDE, sway,
//! Hyprland and X11 window managers draw. GNOME doesn't offer them on Wayland, so there the
//! window draws its own (client-side decorations). On macOS none of this applies; on Windows
//! only [`hide_popup_border`] does.

use std::cell::Cell;

use gpui::{
    div, point, prelude::*, px, size, AnyElement, App, BoxShadow, CursorStyle, Decorations, Edges, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, Point, ResizeEdge, Size, Stateful, Tiling, Window, WindowButton, WindowButtonLayout,
};

use crate::command_schema::DispatchTarget;
use crate::platform::{Os, WindowFrameStyle, OS};

const SHADOW: f32 = 10.;
const BORDER: f32 = 1.;
const RESIZE_BAND: f32 = 5.;

/// gpui-windows creates `WindowKind::PopUp` with style `0` (`WS_OVERLAPPED`), causing
/// `CreateWindowExW` to add `WS_CAPTION` (`WS_BORDER | WS_DLGFRAME`) and `WS_EX_WINDOWEDGE`,
/// while `WM_NCCALCSIZE` only clears the top caption. Switching to `WS_POPUP` +
/// `SWP_FRAMECHANGED` removes the non-client frame on both Windows 10 and Windows 11, and
/// `DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE` is kept as a Windows 11 fallback.
pub fn hide_popup_border(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SWP_NOZORDER, WS_BORDER, WS_CAPTION, WS_DLGFRAME, WS_EX_WINDOWEDGE, WS_POPUP, WS_THICKFRAME,
        };

        // `Window` also has an inherent `window_handle()` (gpui's own handle), which wins over
        // the trait method, so name the trait to get the platform handle.
        let Ok(handle) = HasWindowHandle::window_handle(window) else { return };
        if let RawWindowHandle::Win32(h) = handle.as_raw() {
            let hwnd = h.hwnd.get() as windows_sys::Win32::Foundation::HWND;
            let color: u32 = DWMWA_COLOR_NONE;
            // SAFETY: `hwnd` is this live window's handle; style updates and `DwmSetWindowAttribute`
            // operate on valid Win32 window state and a 4-byte `COLORREF`.
            unsafe {
                let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                let popup_style = (style & !(WS_CAPTION | WS_BORDER | WS_DLGFRAME | WS_THICKFRAME)) | WS_POPUP;
                SetWindowLongW(hwnd, GWL_STYLE, popup_style as i32);

                let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                if ex_style & WS_EX_WINDOWEDGE != 0 {
                    SetWindowLongW(hwnd, GWL_EXSTYLE, (ex_style & !WS_EX_WINDOWEDGE) as i32);
                }

                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );

                DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR as u32, (&color as *const u32).cast(), std::mem::size_of::<u32>() as u32);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

pub fn client_tiling(window: &Window) -> Option<Tiling> {
    if OS != Os::Linux {
        return None;
    }
    match window.window_decorations() {
        Decorations::Client { tiling } => Some(tiling),
        Decorations::Server => None,
    }
}

fn shadow_insets(tiling: Tiling) -> Edges<Pixels> {
    let side = |tiled: bool| px(if tiled { 0. } else { SHADOW });
    Edges { top: side(tiling.top), right: side(tiling.right), bottom: side(tiling.bottom), left: side(tiling.left) }
}

pub fn content_top(window: &Window) -> f32 {
    match client_tiling(window) {
        Some(t) if !t.top => SHADOW + BORDER,
        _ => 0.,
    }
}

pub fn frame(content: AnyElement, style: WindowFrameStyle, window: &mut Window) -> AnyElement {
    if OS != Os::Linux {
        return content;
    }
    let root = div().id("window-frame").size_full();
    let Some(tiling) = client_tiling(window) else {
        return root.child(content).into_any_element();
    };
    window.set_client_inset(px(SHADOW));
    let insets = shadow_insets(tiling);
    let active = window.is_window_active();
    let shadow = |alpha: f32, blur: f32, y: f32| BoxShadow {
        color: gpui::black().opacity(if active { alpha } else { alpha * 0.6 }),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    };
    let visible = div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .bg(style.bg)
        .border_color(if style.dark { style.border } else { style.divider })
        .when(!tiling.top, |d| d.border_t(px(BORDER)))
        .when(!tiling.bottom, |d| d.border_b(px(BORDER)))
        .when(!tiling.left, |d| d.border_l(px(BORDER)))
        .when(!tiling.right, |d| d.border_r(px(BORDER)))
        .when(tiling != Tiling::tiled(), |d| d.shadow(vec![shadow(0.22, SHADOW - 2., 2.), shadow(0.18, 3., 1.)]))
        .child(content);
    let zones = if window.is_resizable() { resize_zones(window.viewport_size(), insets, tiling) } else { Vec::new() };
    root.flex()
        .flex_col()
        .pt(insets.top)
        .pr(insets.right)
        .pb(insets.bottom)
        .pl(insets.left)
        .child(visible)
        .children(zones)
        .into_any_element()
}

fn resize_zones(window: Size<Pixels>, insets: Edges<Pixels>, tiling: Tiling) -> Vec<AnyElement> {
    let band = px(RESIZE_BAND);
    let (left, top) = (insets.left - band, insets.top - band);
    let (right, bottom) = (window.width - insets.right - band, window.height - insets.bottom - band);
    let (wide, tall) = (right - left + band * 2., bottom - top + band * 2.);
    let mut zones = Vec::new();
    let mut zone = |edge: ResizeEdge, at: Point<Pixels>, extent: Size<Pixels>| {
        zones.push(
            div()
                .absolute()
                .left(at.x)
                .top(at.y)
                .w(extent.width)
                .h(extent.height)
                .cursor(resize_cursor(edge))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    MOVING.set(false);
                    window.start_window_resize(edge);
                })
                .into_any_element(),
        );
    };
    let edge_h = size(wide, band * 2.);
    let edge_v = size(band * 2., tall);
    let corner = size(band * 3., band * 3.);
    if !tiling.top {
        zone(ResizeEdge::Top, point(left, top), edge_h);
    }
    if !tiling.bottom {
        zone(ResizeEdge::Bottom, point(left, bottom), edge_h);
    }
    if !tiling.left {
        zone(ResizeEdge::Left, point(left, top), edge_v);
    }
    if !tiling.right {
        zone(ResizeEdge::Right, point(right, top), edge_v);
    }
    let far_x = right - band;
    let far_y = bottom - band;
    if !tiling.top && !tiling.left {
        zone(ResizeEdge::TopLeft, point(left, top), corner);
    }
    if !tiling.top && !tiling.right {
        zone(ResizeEdge::TopRight, point(far_x, top), corner);
    }
    if !tiling.bottom && !tiling.left {
        zone(ResizeEdge::BottomLeft, point(left, far_y), corner);
    }
    if !tiling.bottom && !tiling.right {
        zone(ResizeEdge::BottomRight, point(far_x, far_y), corner);
    }
    zones
}

fn resize_cursor(edge: ResizeEdge) -> CursorStyle {
    match edge {
        ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
        ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
    }
}

thread_local! {
    static MOVING: Cell<bool> = const { Cell::new(false) };
}

pub fn title_bar_handlers(bar: Stateful<gpui::Div>, window: &Window) -> Stateful<gpui::Div> {
    if client_tiling(window).is_none() {
        return bar;
    }
    bar.on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, _| {
        if ev.click_count == 2 {
            MOVING.set(false);
            window.zoom_window();
        } else {
            MOVING.set(true);
        }
    })
    .on_mouse_up(MouseButton::Left, |_, _, _| MOVING.set(false))
    .on_mouse_move(|ev: &MouseMoveEvent, window, _| {
        if ev.pressed_button != Some(MouseButton::Left) {
            MOVING.set(false);
        } else if MOVING.replace(false) {
            window.start_window_move();
        }
    })
    .on_mouse_down(MouseButton::Right, |ev: &MouseDownEvent, window, cx| {
        cx.stop_propagation();
        window.show_window_menu(ev.position);
    })
}

fn button_layout(window: &Window, cx: &App) -> WindowButtonLayout {
    let supported = window.window_controls();
    let mut layout = cx.button_layout().unwrap_or(WindowButtonLayout {
        left: Default::default(),
        right: [Some(WindowButton::Minimize), Some(WindowButton::Maximize), Some(WindowButton::Close)],
    });
    for slot in layout.left.iter_mut().chain(layout.right.iter_mut()) {
        let keep = match *slot {
            Some(WindowButton::Minimize) => supported.minimize,
            Some(WindowButton::Maximize) => supported.maximize,
            _ => true,
        };
        if !keep {
            *slot = None;
        }
    }
    layout
}

pub fn window_buttons(left: bool, style: WindowFrameStyle, window: &Window, cx: &App) -> Option<AnyElement> {
    client_tiling(window)?;
    let layout = button_layout(window, cx);
    let side = if left { layout.left } else { layout.right };
    let buttons: Vec<AnyElement> = side.into_iter().flatten().map(|b| window_button(b, style.text, style.border, window)).collect();
    if buttons.is_empty() {
        return None;
    }
    Some(div().flex_none().flex().items_center().gap(px(6.)).children(buttons).into_any_element())
}

fn window_button(button: WindowButton, text: Hsla, hover_bg: Hsla, window: &Window) -> AnyElement {
    let (id, icon_name) = match button {
        WindowButton::Minimize => ("window-minimize", "minus"),
        WindowButton::Maximize if window.is_maximized() => ("window-maximize", "copy"),
        WindowButton::Maximize => ("window-maximize", "square"),
        WindowButton::Close => ("window-close", "x"),
    };
    div()
        .id(id)
        .flex_none()
        .size(px(26.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(gpui::svg().path(format!("icons/{icon_name}.svg")).size(px(14.)).text_color(text))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            match button {
                WindowButton::Minimize => window.minimize_window(),
                WindowButton::Maximize => window.zoom_window(),
                WindowButton::Close => window.dispatch_action(Box::new(DispatchTarget::simple("window.close")), cx),
            }
        })
        .into_any_element()
}
