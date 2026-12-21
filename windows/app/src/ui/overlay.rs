//! The recording pill and short notices, in one topmost, click-through,
//! never-activated window at the bottom center of the active monitor.
//!
//! While recording, the 11×5 dot meter reads the newest level from one atomic
//! value each frame (no queued updates), with the Mac app's fast attack and
//! gentler release. Hands-free recording adds a dotted ring around the pill.

use std::f32::consts::PI;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AppContext as _, BorrowAppContext as _, Bounds, Context, Entity, Global, Hsla,
    IntoElement, ParentElement as _, Render, Styled as _, Task, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, div, hsla, px, size,
};
use whisprgo_audio::AudioLevel;

use crate::win;

#[derive(Clone, Debug, PartialEq)]
pub enum OverlayPhase {
    Recording { locked: bool },
    Transcribing,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
enum Content {
    Hidden,
    Pill(OverlayPhase),
    Notice(String),
}

const PILL: (f32, f32) = (104.0, 40.0);
/// Transparent room around the pill for its shadow and the lock ring.
const MARGIN: (f32, f32) = (24.0, 20.0);
const BOTTOM_INSET: f32 = 30.0;
const NOTICE_HEIGHT: f32 = 36.0;
const NOTICE_MAX_WIDTH: f32 = 640.0;
/// The window never changes size (GPUI does not follow outside resizes);
/// it is transparent and click-through, and content is centered in it.
const WINDOW: (f32, f32) = (NOTICE_MAX_WIDTH + MARGIN.0 * 2.0, PILL.1 + MARGIN.1 * 2.0);
const ENVELOPE: [f32; 11] = [
    0.35, 0.50, 0.68, 0.84, 0.96, 1.0, 0.96, 0.84, 0.68, 0.50, 0.35,
];

pub struct OverlayView {
    content: Content,
    level: Arc<AudioLevel>,
    displayed_level: f32,
    last_frame: Option<Instant>,
    shown_at: Instant,
    dark: bool,
}

impl OverlayView {
    fn colors(&self) -> (Hsla, Hsla) {
        if self.dark {
            (hsla(0.0, 0.0, 0.08, 0.96), hsla(0.0, 0.0, 1.0, 0.92))
        } else {
            (hsla(0.0, 0.0, 1.0, 0.97), hsla(0.0, 0.0, 0.0, 0.92))
        }
    }

    fn advance_level(&mut self) -> f32 {
        // The capture thread already maps RMS to the meter curve.
        let target = self.level.get().clamp(0.06, 1.0);
        let now = Instant::now();
        let elapsed = self
            .last_frame
            .map(|last| (now - last).as_secs_f32().clamp(1.0 / 240.0, 1.0 / 15.0))
            .unwrap_or(1.0 / 60.0);
        self.last_frame = Some(now);
        let response = if target > self.displayed_level {
            34.0
        } else {
            17.0
        };
        let blend = 1.0 - (-response * elapsed).exp();
        self.displayed_level += (target - self.displayed_level) * blend;
        self.displayed_level
    }
}

impl Render for OverlayView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let (fill, ink) = self.colors();
        let appear = (self.shown_at.elapsed().as_secs_f32() / 0.14).min(1.0);
        if appear < 1.0 {
            window.request_animation_frame();
        }
        let root = div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .opacity(appear);
        let body: Option<AnyElement> = match self.content.clone() {
            Content::Hidden => None,
            Content::Notice(text) => Some(
                div()
                    .h(px(NOTICE_HEIGHT))
                    .max_w(px(NOTICE_MAX_WIDTH))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .px(px(18.0))
                    .rounded_full()
                    .bg(fill)
                    .border_1()
                    .border_color(ink.opacity(0.08))
                    .shadow_md()
                    .flex()
                    .items_center()
                    .text_size(px(13.0))
                    .text_color(ink)
                    .child(text)
                    .into_any_element(),
            ),
            Content::Pill(phase) => {
                let mut pill = div()
                    .relative()
                    .w(px(PILL.0))
                    .h(px(PILL.1))
                    .rounded_full()
                    .bg(fill)
                    .border_1()
                    .border_color(ink.opacity(0.08))
                    .shadow_md();
                let element = match phase {
                    OverlayPhase::Recording { locked } => {
                        window.request_animation_frame();
                        let amplitude = self.advance_level().clamp(0.06, 1.0);
                        pill = pill.children(meter_dots(amplitude, ink));
                        let ring = locked.then(|| lock_ring(ink));
                        div()
                            .relative()
                            .children(ring.into_iter().flatten())
                            .child(pill)
                    }
                    OverlayPhase::Transcribing => {
                        window.request_animation_frame();
                        let t = self.shown_at.elapsed().as_secs_f32();
                        pill = pill.children(thinking_dots(t, ink));
                        div().child(pill)
                    }
                    OverlayPhase::Error => {
                        let red = hsla(0.0, 0.75, 0.55, 1.0);
                        pill = pill.children(error_dots(red));
                        div().child(pill)
                    }
                };
                Some(element.into_any_element())
            }
        };
        root.children(body)
    }
}

fn dot(x: f32, y: f32, diameter: f32, color: Hsla) -> gpui::Div {
    div()
        .absolute()
        .left(px(x - diameter / 2.0))
        .top(px(y - diameter / 2.0))
        .size(px(diameter))
        .rounded_full()
        .bg(color)
}

fn grid_position(column: usize, row: i32) -> (f32, f32) {
    let column_spacing = 5.8;
    let row_spacing = 4.9;
    let total = (ENVELOPE.len() - 1) as f32 * column_spacing;
    (
        PILL.0 / 2.0 - total / 2.0 + column as f32 * column_spacing,
        PILL.1 / 2.0 + row as f32 * row_spacing,
    )
}

fn base_diameter(envelope: f32, row: i32) -> f32 {
    (2.55 + envelope * 0.65 - row.abs() as f32 * 0.12).max(2.1)
}

fn meter_dots(amplitude: f32, ink: Hsla) -> Vec<gpui::Div> {
    let mut dots = Vec::with_capacity(55);
    for (column, envelope) in ENVELOPE.iter().enumerate() {
        for row in -2i32..=2 {
            let threshold = row.abs() as f32 * 0.36;
            let visibility = ((amplitude * envelope * 3.2 - threshold) * 1.55).clamp(0.1, 1.0);
            let scale = 0.76 + visibility * 0.24;
            let (x, y) = grid_position(column, row);
            dots.push(dot(
                x,
                y,
                base_diameter(*envelope, row) * scale,
                ink.opacity(visibility),
            ));
        }
    }
    dots
}

/// A soft wave travelling across the middle rows while transcribing.
fn thinking_dots(t: f32, ink: Hsla) -> Vec<gpui::Div> {
    let mut dots = Vec::with_capacity(33);
    for (column, envelope) in ENVELOPE.iter().enumerate() {
        let phase = t * 5.5 - column as f32 * 0.55;
        let wave = (phase.sin() * 0.5 + 0.5).powf(2.0);
        for row in -1i32..=1 {
            let visibility = (0.18 + wave * 0.82 - row.abs() as f32 * 0.25).clamp(0.12, 1.0);
            let (x, y) = grid_position(column, row);
            dots.push(dot(
                x,
                y,
                base_diameter(*envelope, row),
                ink.opacity(visibility),
            ));
        }
    }
    dots
}

fn error_dots(color: Hsla) -> Vec<gpui::Div> {
    // An exclamation mark drawn on the dot grid.
    let mut dots = Vec::new();
    for row in -2..=1 {
        let (x, y) = grid_position(5, row);
        dots.push(dot(x, y, 3.0, color));
    }
    let (x, _) = grid_position(5, 2);
    dots.push(dot(x, PILL.1 / 2.0 + 2.0 * 4.9 + 1.5, 3.0, color));
    dots
}

/// Dotted stadium 6 px outside the pill (hands-free recording).
fn lock_ring(ink: Hsla) -> impl Iterator<Item = gpui::Div> {
    let gap = 6.0;
    let w = PILL.0 + gap * 2.0;
    let h = PILL.1 + gap * 2.0;
    let r = h / 2.0;
    let straight = w - h;
    let perimeter = 2.0 * straight + 2.0 * PI * r;
    let count = 60;
    (0..count).map(move |i| {
        let s = perimeter * i as f32 / count as f32;
        let (x, y) = if s < straight {
            (r + s, 0.0)
        } else if s < straight + PI * r {
            let a = (s - straight) / r - PI / 2.0;
            (w - r + r * a.cos(), r + r * a.sin())
        } else if s < 2.0 * straight + PI * r {
            (w - r - (s - straight - PI * r), h)
        } else {
            let a = (s - 2.0 * straight - PI * r) / r + PI / 2.0;
            (r + r * a.cos(), r + r * a.sin())
        };
        dot(x - gap, y - gap, 2.2, ink.opacity(0.55))
    })
}

/// Global handle to the overlay window.
pub struct Overlay {
    view: Entity<OverlayView>,
    hwnd: isize,
    scale: f32,
    pending: Option<Task<()>>,
}

impl Global for Overlay {}

impl Overlay {
    /// Opens the (hidden) overlay window. Calls before it exists are ignored.
    pub fn install(level: Arc<AudioLevel>, cx: &mut App) {
        let (w, h) = WINDOW;
        let options = WindowOptions {
            // On a real display: GPUI ignores bounds that lie on no monitor and
            // would size the window's renderer by its default instead.
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(w), px(h)),
                cx,
            ))),
            titlebar: None,
            focus: false,
            // GPUI sizes its renderer when it shows the window itself, so it is
            // shown once here (empty and transparent) and hidden right away.
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            app_id: Some(whisprgo_core::APP_ID.into()),
            ..Default::default()
        };
        let task = cx.open_window(options, move |window, cx| {
            let view = cx.new(|_| OverlayView {
                content: Content::Hidden,
                level,
                displayed_level: 0.0,
                last_frame: None,
                shown_at: Instant::now(),
                dark: win::system_uses_dark_theme(),
            });
            if let Some(hwnd) = win::hwnd_of(window) {
                win::make_overlay(hwnd);
                win::hide(hwnd);
                let scale = window.scale_factor();
                let view_for_global = view.clone();
                cx.defer(move |cx| {
                    cx.set_global(Overlay {
                        view: view_for_global,
                        hwnd,
                        scale,
                        pending: None,
                    });
                });
            }
            view
        });
        cx.spawn(async move |_| {
            if let Err(error) = task.await {
                log::error!("Overlay window could not be created: {error:#}");
            }
        })
        .detach();
    }

    fn with(cx: &mut App, f: impl FnOnce(&mut Overlay, &mut App)) {
        if cx.has_global::<Overlay>() {
            cx.update_global::<Overlay, _>(|overlay, cx| f(overlay, cx));
        }
    }

    fn present(&mut self, content: Content, cx: &mut App) {
        self.pending = None;
        let was_hidden = self.view.read(cx).content == Content::Hidden;
        if content == Content::Hidden {
            self.view.update(cx, |view, cx| {
                view.content = Content::Hidden;
                cx.notify();
            });
            win::hide(self.hwnd);
            return;
        }
        let (lw, lh) = WINDOW;
        let area = win::active_work_area();
        let scale = self.scale.max(1.0);
        let (pw, ph) = ((lw * scale).round() as i32, (lh * scale).round() as i32);
        let x = area.left + ((area.right - area.left) - pw) / 2;
        let y = area.bottom - ((BOTTOM_INSET - MARGIN.1 + lh) * scale).round() as i32;
        let dark = win::system_uses_dark_theme();
        self.view.update(cx, |view, cx| {
            if was_hidden || matches!(content, Content::Notice(_)) {
                view.shown_at = Instant::now();
            }
            if matches!(content, Content::Pill(OverlayPhase::Recording { .. })) && was_hidden {
                view.displayed_level = 0.0;
                view.last_frame = None;
            }
            if matches!(content, Content::Pill(OverlayPhase::Transcribing)) {
                view.shown_at = Instant::now() - Duration::from_millis(200);
            }
            view.dark = dark;
            view.content = content;
            cx.notify();
        });
        win::show_at(self.hwnd, x, y, pw, ph);
        // GPUI skips frames while the window is hidden; once Windows has
        // shown it, ask for a fresh frame so the new content is drawn.
        let view = self.view.downgrade();
        cx.spawn(async move |cx| {
            for delay in [0u64, 16, 50] {
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
                let _ = view.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    pub fn show(phase: OverlayPhase, cx: &mut App) {
        Self::with(cx, |overlay, cx| overlay.present(Content::Pill(phase), cx));
    }

    pub fn hide_after(delay: Duration, cx: &mut App) {
        Self::with(cx, |overlay, cx| {
            if delay.is_zero() {
                overlay.present(Content::Hidden, cx);
                return;
            }
            let timer = cx.background_executor().timer(delay);
            overlay.pending = Some(cx.spawn(async move |cx| {
                timer.await;
                cx.update(|cx| Self::with(cx, |overlay, cx| overlay.present(Content::Hidden, cx)));
            }));
        });
    }

    /// A short line (mode switch, delivery outcome) for about 1.6 seconds,
    /// unless a recording is on screen.
    pub fn notice(text: String, cx: &mut App) {
        Self::with(cx, |overlay, cx| {
            if matches!(
                overlay.view.read(cx).content,
                Content::Pill(OverlayPhase::Recording { .. })
            ) {
                return;
            }
            overlay.present(Content::Notice(text), cx);
            let timer = cx.background_executor().timer(Duration::from_millis(1_600));
            overlay.pending = Some(cx.spawn(async move |cx| {
                timer.await;
                cx.update(|cx| Self::with(cx, |overlay, cx| overlay.present(Content::Hidden, cx)));
            }));
        });
    }

    /// Shows `text` after the brief error flash.
    pub fn notice_after_error(text: String, cx: &mut App) {
        Self::with(cx, |overlay, cx| {
            let timer = cx.background_executor().timer(Duration::from_millis(900));
            overlay.pending = Some(cx.spawn(async move |cx| {
                timer.await;
                cx.update(|cx| {
                    Self::with(cx, |overlay, cx| {
                        overlay.present(Content::Notice(text), cx);
                        let timer = cx.background_executor().timer(Duration::from_millis(2_400));
                        overlay.pending = Some(cx.spawn(async move |cx| {
                            timer.await;
                            cx.update(|cx| {
                                Self::with(cx, |overlay, cx| overlay.present(Content::Hidden, cx))
                            });
                        }));
                    })
                });
            }));
        });
    }
}
