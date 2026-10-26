//! Scrolling by dragging the content (touch, or mouse).
//!
//! FLTK sends a drag to the widget that was pressed, never to the scroll
//! area around it, so a finger on a button inside a page couldn't scroll
//! the page. A global `Fl::event_dispatch` hook sees every event first:
//! when a press inside a HeroUI scroll area turns into a mostly vertical
//! drag of more than [`THRESHOLD`] px, the pressed widget is released
//! without a click and the drag scrolls the area. Taps and horizontal
//! drags (sliders) are untouched. Work is only done on press, drag and
//! release.

use std::cell::{Cell, RefCell};
use std::ffi::{c_int, c_void};

use fltk::button::Button;
use fltk::group::Scroll;
use fltk::prelude::*;
use fltk::widget::Widget;

/// Movement before a press becomes a scroll, in pixels.
pub const THRESHOLD: i32 = 10;

const FL_PUSH: c_int = 1;
const FL_RELEASE: c_int = 2;
const FL_DRAG: c_int = 5;
const FL_MOVE: c_int = 11;
const FL_KEYDOWN: c_int = 8;
const FL_FOCUS: c_int = 6;
const FL_MOUSEWHEEL: c_int = 19;

thread_local! {
    static SCROLLS: RefCell<Vec<Scroll>> = const { RefCell::new(Vec::new()) };
    static GESTURE: RefCell<Option<Gesture>> = const { RefCell::new(None) };
    static INSTALLED: Cell<bool> = const { Cell::new(false) };
    static BLOCKED: Cell<bool> = const { Cell::new(false) };
    static KEY_HOOKS: RefCell<Vec<std::rc::Rc<dyn Fn() -> bool>>> = RefCell::new(Vec::new());
}

/// See [`crate::on_key`].
pub(crate) fn add_key_hook(f: impl Fn() -> bool + 'static) {
    KEY_HOOKS.with(|h| h.borrow_mut().push(std::rc::Rc::new(f)));
}

struct Gesture {
    scroll: Scroll,
    start: (i32, i32),
    start_pos: i32,
    scrolling: bool,
    /// Recent finger positions (time, y) for the flick speed.
    trail: Vec<(std::time::Instant, i32)>,
}

thread_local! {
    /// Each scroll area's smooth position while a wheel glide or a flick
    /// runs (FLTK's own position is whole pixels).
    static GLIDES: RefCell<Vec<(Scroll, crate::anim::Tween)>> = const { RefCell::new(Vec::new()) };
    /// Bumped by each press: a running flick stops when the finger lands.
    static FLICK: Cell<u32> = const { Cell::new(0) };
}

/// The glide position of `s` (created at its current position).
fn glide(s: &Scroll) -> crate::anim::Tween {
    GLIDES.with(|g| {
        let mut g = g.borrow_mut();
        g.retain(|(s, _)| !s.was_deleted());
        if let Some((_, t)) = g.iter().find(|(o, _)| o.as_widget_ptr() == s.as_widget_ptr()) {
            return t.clone();
        }
        let t = crate::anim::Tween::new(s.yposition() as f64);
        g.push((s.clone(), t.clone()));
        t
    })
}

/// Scrolls to `y` and repaints everything: FLTK's copy-the-pixels scroll
/// leaves custom-drawn children blank in some windows (the bar's popups).
fn jump(s: &mut Scroll, y: i32) {
    s.scroll_to(s.xposition(), y);
    s.redraw();
}

fn max_pos(s: &Scroll) -> i32 {
    (content_height(s) - s.h()).max(0)
}

/// Wheel: FLTK's scroll jumps a step; this turns the jump into a glide
/// toward the same place (further notches extend the glide, keeping its
/// speed).
fn wheel_glide(s: &mut Scroll, before: i32) {
    let after = s.yposition();
    if after == before {
        return;
    }
    s.redraw();
    if !crate::anim::enabled() {
        return;
    }
    let t = glide(s);
    // From where it's drawn now, to where it was going plus this step.
    let base = if t.target() != t.get() { t.target() } else { before as f64 };
    if t.target() == t.get() {
        t.set(before as f64);
    }
    let target = (base + (after - before) as f64).clamp(0.0, max_pos(s) as f64);
    jump(s, t.get().round() as i32);
    let mut s2 = s.clone();
    t.spring_to(target, crate::anim::Spring { response: 0.22, damping: 1.0 }, move || {
        if let Some((_, t)) = GLIDES.with(|g| g.borrow().iter().find(|(o, _)| o.as_widget_ptr() == s2.as_widget_ptr()).cloned()) {
            let y = t.get().round() as i32;
            if !s2.was_deleted() && y != s2.yposition() {
                jump(&mut s2, y);
            }
        }
    });
}

/// After a drag: keeps scrolling at the finger's speed, slowing down like
/// a sliding sheet, until it stops, hits an end, or a finger lands.
fn flick(s: Scroll, mut speed: f64) {
    if speed.abs() < 120.0 || !crate::anim::enabled() {
        return;
    }
    let generation = FLICK.with(Cell::get);
    let mut pos = s.yposition() as f64;
    let mut s = s;
    crate::anim::each_frame(move |dt| {
        if s.was_deleted() || FLICK.with(Cell::get) != generation {
            return false;
        }
        pos += speed * dt;
        // Friction: loses ~95% of its speed per second.
        speed *= (-3.0 * dt).exp();
        let max = max_pos(&s) as f64;
        let stop = pos <= 0.0 || pos >= max || speed.abs() < 20.0;
        pos = pos.clamp(0.0, max);
        let y = pos.round() as i32;
        if y != s.yposition() {
            jump(&mut s, y);
        }
        !stop
    });
}

/// Called by `scroll` for every scroll area it builds.
pub(crate) fn register(s: &Scroll) {
    SCROLLS.with(|v| {
        let mut v = v.borrow_mut();
        v.retain(|s| !s.was_deleted());
        v.push(s.clone());
    });
}

/// While set, presses never start a scroll (a popover over the page is
/// being dragged in).
pub(crate) fn set_blocked(on: bool) {
    BLOCKED.with(|b| b.set(on));
}

/// Installs the hook (once). Called by `run`.
pub(crate) fn install() {
    if !INSTALLED.with(|i| i.replace(true)) {
        unsafe { fltk_sys::fl::Fl_event_dispatch(Some(dispatch)) }
    }
}

fn pointer() -> (i32, i32) {
    (fltk::app::event_x_root(), fltk::app::event_y_root())
}

/// The innermost visible registered scroll area under the pointer.
fn scroll_under(x: i32, y: i32) -> Option<Scroll> {
    SCROLLS.with(|v| {
        v.borrow()
            .iter()
            .filter(|s| !s.was_deleted() && s.visible_r())
            .filter(|s| {
                let Some(win) = s.window() else { return false };
                let (sx, sy) = (win.x_root() + s.x(), win.y_root() + s.y());
                x >= sx && x < sx + s.w() && y >= sy && y < sy + s.h()
            })
            .min_by_key(|s| s.w() * s.h())
            .cloned()
    })
}

unsafe extern "C" fn dispatch(event: c_int, window: *mut c_void) -> c_int {
    let pass = || unsafe { fltk_sys::fl::Fl_handle_(event, window as *mut _) };
    match event {
        FL_FOCUS => {
            let r = pass();
            crate::widgets::take_autofocus(false);
            fltk::app::add_timeout3(0.0, |_| crate::widgets::take_autofocus(false));
            r
        }
        FL_KEYDOWN => {
            crate::widgets::take_autofocus(true);
            use fltk::enums::Key;
            let key = fltk::app::event_key();
            // Moving focus with the keyboard shows where it is.
            if matches!(key, Key::Tab | Key::Left | Key::Right | Key::Up | Key::Down) {
                crate::widgets::set_keyboard_focus(true);
            }
            // Copied out: a hook may add hooks or run the event loop.
            let hooks = KEY_HOOKS.with(|h| h.borrow().clone());
            if hooks.iter().any(|f| f()) {
                return 1;
            }
            // Enter (or Space) presses the focused button.
            if matches!(key, Key::Enter | Key::KPEnter) || fltk::app::event_text() == " " {
                if let Some(mut b) = fltk::app::focus().and_then(|w| fltk::button::Button::from_dyn_widget(&w)) {
                    if b.has_visible_focus() && b.active_r() {
                        crate::widgets::set_keyboard_focus(true);
                        // Pressed, as a click would (dropdowns open on press).
                        b.set_value(true);
                        b.do_callback();
                        b.set_value(false);
                        return 1;
                    }
                }
            }
            // Focus moved (Tab, arrows): the widget it left drops its ring.
            let before = fltk::app::focus();
            let r = pass();
            let after = fltk::app::focus();
            if let Some(mut w) = before {
                if after.as_ref().map(|a| a.as_widget_ptr()) != Some(w.as_widget_ptr()) {
                    // With what's under it (widgets without a box don't clear).
                    crate::widgets::repaint(&mut w);
                }
            }
            r
        }
        FL_PUSH => {
            crate::widgets::set_keyboard_focus(false);
            crate::widgets::cancel_autofocus();
            if crate::on_wayland() && crate::popover::press_outside(window) {
                return 1;
            }
            let (x, y) = pointer();
            // A landing finger stops a flick or glide.
            FLICK.with(|f| f.set(f.get().wrapping_add(1)));
            GLIDES.with(|g| g.borrow().iter().for_each(|(s, t)| t.set(s.yposition() as f64)));
            let g = if BLOCKED.with(Cell::get) { None } else { scroll_under(x, y) };
            let g = g.map(|s| Gesture { start_pos: s.yposition(), scroll: s, start: (x, y), scrolling: false, trail: Vec::new() });
            GESTURE.with(|gs| *gs.borrow_mut() = g);
            pass()
        }
        // Backends report motion as FL_MOVE; FLTK turns it into FL_DRAG
        // after this hook, so during a press both mean "dragging".
        FL_DRAG | FL_MOVE => {
            let handled = GESTURE.with(|gs| {
                let mut gs = gs.borrow_mut();
                let Some(g) = gs.as_mut() else { return false };
                let (x, y) = pointer();
                let (dx, dy) = (x - g.start.0, y - g.start.1);
                if !g.scrolling {
                    if dy.abs() <= THRESHOLD || dy.abs() <= dx.abs() {
                        return false;
                    }
                    g.scrolling = true;
                    cancel_press();
                }
                g.trail.push((std::time::Instant::now(), y));
                if g.trail.len() > 6 {
                    g.trail.remove(0);
                }
                let max = max_pos(&g.scroll);
                let pos = (g.start_pos - dy).clamp(0, max);
                if pos != g.scroll.yposition() {
                    jump(&mut g.scroll, pos);
                }
                true
            });
            if handled {
                1
            } else {
                pass()
            }
        }
        FL_RELEASE => {
            // If a scroll happened, the pressed widget was un-pressed when it
            // began, so this release doesn't click it; FLTK still gets it to
            // clear its own state.
            if let Some(g) = GESTURE.with(|gs| gs.borrow_mut().take()) {
                // The finger's speed over its last ~100 ms carries on.
                let now = std::time::Instant::now();
                let recent: Vec<_> = g.trail.iter().filter(|(t, _)| now.duration_since(*t).as_secs_f64() < 0.1).collect();
                if let (true, Some(a), Some(b)) = (g.scrolling, recent.first(), recent.last()) {
                    let dt = b.0.duration_since(a.0).as_secs_f64();
                    if dt > 0.01 {
                        flick(g.scroll.clone(), -((b.1 - a.1) as f64) / dt);
                    }
                }
            }
            pass()
        }
        FL_MOUSEWHEEL => {
            let (x, y) = pointer();
            match scroll_under(x, y) {
                Some(mut s) => {
                    let before = s.yposition();
                    let r = pass();
                    wheel_glide(&mut s, before);
                    r
                }
                None => pass(),
            }
        }
        _ => pass(),
    }
}

/// Un-presses the widget under the finger, so the coming release isn't a
/// click (buttons only fire when released while pressed).
fn cancel_press() {
    let ptr = unsafe { fltk_sys::fl::Fl_pushed() };
    if ptr.is_null() {
        return;
    }
    let w = unsafe { Widget::from_widget_ptr(ptr as *mut _) };
    if let Some(mut b) = Button::from_dyn_widget(&w) {
        if b.value() {
            b.set_value(false);
            crate::widgets::repaint(&mut b);
        }
    }
}

/// Height of the scrolled content: the scroll's first child (HeroUI puts
/// one column in it).
fn content_height(s: &Scroll) -> i32 {
    s.child(0).map(|c| c.h()).unwrap_or(0)
}
