//! # HeroUI
//!
//! A lightweight Elm-style layer over [fltk-rs](https://github.com/fltk-rs/fltk-rs)
//! for HeroineOS apps.
//!
//! - **State** lives in your `App` struct.
//! - **Messages** are an enum; widgets send them, [`App::update`] handles them.
//! - **View** is built once. State-dependent parts are bindings that update
//!   only the widgets whose value changed; nothing is rebuilt or diffed.
//! - **Reusable components** are functions returning `Element<TheirState,
//!   TheirMsg>`, plugged into any app with [`embed`].
//! - No async runtime by default: [`Task::perform`] runs blocking work on a
//!   short-lived thread. Optional `tokio` feature for async-heavy apps.
//!
//! ```no_run
//! use heroui::prelude::*;
//!
//! #[derive(Default)]
//! struct Counter { value: i32 }
//!
//! #[derive(Clone)]
//! enum Msg { Inc, Dec }
//!
//! impl App for Counter {
//!     type Message = Msg;
//!     fn update(&mut self, msg: Msg) -> Task<Msg> {
//!         match msg { Msg::Inc => self.value += 1, Msg::Dec => self.value -= 1 }
//!         Task::none()
//!     }
//!     fn view(&self) -> Element<Self, Msg> {
//!         column(vec![
//!             text(|s: &Counter| s.value.to_string()),
//!             row(vec![button("-", Msg::Dec), button("+", Msg::Inc)]).fixed(36),
//!         ])
//!     }
//! }
//!
//! fn main() {
//!     heroui::run(Counter::default(), Settings::new("Counter").size(240, 120)).unwrap();
//! }
//! ```

pub mod anim;
mod color_picker;
mod icon_picker;
pub mod drag_scroll;
pub mod file_dialog;
pub mod fx;
pub mod glide;
mod element;
pub mod hover;
pub mod icons;
mod popover;
pub mod popup;
pub mod process;
mod task;
pub mod theme;
mod watch;
pub mod widgets;
#[cfg(all(unix, not(target_os = "macos")))]
mod x11;
#[cfg(feature = "wayland")]
mod wayland;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc;

use fltk::prelude::*;
use fltk::window::Window;

pub use element::{embed, relayout_parent, Binding, Ctx, Element};
pub use fltk;
pub use task::{Sender, Subscription, Task};
pub use theme::Theme;

pub mod prelude {
    pub use crate::widgets::*;
    pub use crate::{embed, App, Corner, Ctx, Edge, Element, Settings, Subscription, Task, Theme, WindowKind};
}

/// An application: its state is `Self`.
pub trait App: Sized + 'static {
    type Message: Clone + Send + 'static;

    /// Handles one message. Change state here; return a [`Task`] for side
    /// effects (background work, follow-up messages, quitting).
    fn update(&mut self, message: Self::Message) -> Task<Self::Message>;

    /// Describes the UI. Called once at startup.
    fn view(&self) -> Element<Self, Self::Message>;

    /// Runs once after the window is shown, e.g. to start loading data in
    /// the background. Its task is handled like one returned by `update`.
    fn init(&mut self) -> Task<Self::Message> {
        Task::none()
    }

    /// Timers etc. Called once at startup.
    fn subscriptions(&self) -> Vec<Subscription<Self::Message>> {
        Vec::new()
    }

    /// The user asked to close the window (close button, Alt+F4). `None`
    /// (default) closes it. Return a message to handle it in `update`
    /// instead, e.g. to confirm unsaved changes; return `Task::quit()`
    /// from there to really close. Escape never closes a HeroUI window.
    fn close_requested(&self) -> Option<Self::Message> {
        None
    }

    /// Defaults to the user's theme file ([`Theme::load`]).
    fn theme(&self) -> Theme {
        Theme::load()
    }
}

/// Window settings for [`run`].
#[derive(Debug, Clone)]
pub struct Settings {
    pub title: String,
    pub size: (i32, i32),
    pub position: Option<(i32, i32)>,
    pub resizable: bool,
    /// False for borderless windows (panels, docks, popups).
    pub decorated: bool,
    /// Window class, used by compositors/WMs for rules.
    pub class: Option<String>,
    /// What the window is for; tells the window manager how to treat it.
    pub kind: WindowKind,
    /// Keep above normal windows (OSDs, popups).
    pub above: bool,
    /// Keep below normal windows (desktop widgets).
    pub below: bool,
    /// Show on every workspace.
    pub sticky: bool,
    /// Leave out of taskbars and pagers.
    pub skip_taskbar: bool,
    /// Reserve screen space along an edge so maximized windows don't cover
    /// this one (panels, docks).
    pub reserve: Option<(Edge, i32)>,
    /// Make the window span the whole reserved edge, whatever the screen
    /// size (set by [`Settings::panel`]).
    pub span: bool,
    /// See-through where nothing is drawn: the window starts each paint
    /// cleared instead of filled with the theme background, so widgets
    /// that paint their own backgrounds float over the desktop (bar
    /// "islands"). Needs feature `layer-shell` (the fltk-sys fork) and
    /// Wayland; elsewhere the window stays opaque. Check
    /// [`is_transparent`] to know which you got.
    pub transparent: bool,
    /// Another program's window this one belongs to, as desktop portals
    /// name it ("wayland:HANDLE"); see [`Settings::parent_window`].
    pub parent_window: Option<String>,
    /// Kept in a corner (or the middle of an edge) of the screen, this far
    /// from it; see [`Settings::corner`].
    pub corner: Option<(Corner, i32)>,
}

/// Where on the screen a [`WindowKind::Notification`] window stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Corner {
    #[default]
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
    /// The middle of the top edge.
    Top,
    /// The middle of the bottom edge.
    Bottom,
}

thread_local! {
    static CORNER: std::cell::Cell<Option<(Corner, i32)>> = const { std::cell::Cell::new(None) };
}

/// Resizes the app's window. One kept in a corner ([`Settings::corner`])
/// stays in it: on Wayland the compositor keeps it there; on X11 it's
/// moved to.
pub fn resize_window(w: i32, h: i32) {
    use fltk::prelude::*;
    let Some(mut win) = fltk::app::first_window() else { return };
    match CORNER.with(|c| c.get()).filter(|_| !is_layer()) {
        Some((corner, margin)) => {
            let (x, y) = corner_position(corner, margin, (w, h));
            win.resize(x, y, w, h);
        }
        None => win.set_size(w, h),
    }
}

/// Where a `size` window sits in `corner` of the first screen's work area.
fn corner_position(corner: Corner, m: i32, (w, h): (i32, i32)) -> (i32, i32) {
    let (sx, sy, sw, sh) = fltk::app::screen_work_area(0);
    let x = match corner {
        Corner::TopLeft | Corner::BottomLeft => sx + m,
        Corner::TopRight | Corner::BottomRight => sx + sw - w - m,
        Corner::Top | Corner::Bottom => sx + (sw - w) / 2,
    };
    let y = match corner {
        Corner::TopLeft | Corner::TopRight | Corner::Top => sy + m,
        _ => sy + sh - h - m,
    };
    (x, y)
}

/// Window types from the EWMH spec. On X11 (and XWayland compositors that
/// honor it) the window manager places, stacks and decorates by this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowKind {
    #[default]
    Normal,
    /// Panels, docks, taskbars: undecorated, not focused on click, above
    /// normal windows. Combine with [`Settings::reserve`].
    Dock,
    /// Desktop widgets (conky-like): kept below everything, no taskbar entry.
    Desktop,
    Dialog,
    /// Tool palettes and small helper windows.
    Utility,
    /// Notifications and OSDs.
    Notification,
    /// Launchers, menus, lock screens: on Wayland a layer-shell surface over
    /// the whole screen (panels too) that takes the keyboard; see-through
    /// with [`Settings::transparent`], so the app draws its panel where it
    /// wants and a click elsewhere lands on it (to close it). Without
    /// layer-shell (X11): a borderless window at [`Settings::position`]
    /// that grabs the pointer, so clicks elsewhere come to it with
    /// coordinates outside it. [`is_layer`] tells which.
    Overlay,
}

/// A screen edge, for [`Settings::reserve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

impl Settings {
    pub fn new(title: &str) -> Self {
        Self {
            title: title.to_string(),
            size: (480, 320),
            position: None,
            resizable: true,
            decorated: true,
            class: None,
            kind: WindowKind::Normal,
            above: false,
            below: false,
            sticky: false,
            skip_taskbar: false,
            reserve: None,
            span: false,
            transparent: false,
            parent_window: None,
            corner: None,
        }
    }

    /// Keeps the window in `corner` of the screen, `margin` px from its
    /// edges (and from panels): notifications, OSDs. Use [`resize_window`]
    /// to resize it in place.
    pub fn corner(mut self, corner: Corner, margin: i32) -> Self {
        self.corner = Some((corner, margin));
        self
    }

    /// A panel/dock along `edge` of the screen, `thickness` px deep,
    /// spanning the whole edge: borderless, on every workspace, space
    /// reserved. A layer-shell surface on Wayland (feature `layer-shell`).
    pub fn panel(title: &str, edge: Edge, thickness: i32) -> Self {
        let mut s = Self::new(title)
            .size(thickness, thickness)
            .resizable(false)
            .decorated(false)
            .kind(WindowKind::Dock)
            .sticky(true)
            .reserve(edge, thickness);
        s.span = true;
        s
    }

    /// A desktop widget (conky-like) at `x, y`: borderless, below other
    /// windows, on every workspace, not in the taskbar. A layer-shell
    /// surface on Wayland (feature `layer-shell`).
    pub fn desktop_widget(title: &str, x: i32, y: i32, w: i32, h: i32) -> Self {
        Self::new(title)
            .size(w, h)
            .position(x, y)
            .resizable(false)
            .decorated(false)
            .kind(WindowKind::Desktop)
            .below(true)
            .sticky(true)
            .skip_taskbar(true)
    }
    pub fn size(mut self, w: i32, h: i32) -> Self {
        self.size = (w, h);
        self
    }
    pub fn position(mut self, x: i32, y: i32) -> Self {
        self.position = Some((x, y));
        self
    }
    pub fn resizable(mut self, resizable: bool) -> Self {
        self.resizable = resizable;
        self
    }
    pub fn decorated(mut self, decorated: bool) -> Self {
        self.decorated = decorated;
        self
    }
    pub fn class(mut self, class: &str) -> Self {
        self.class = Some(class.to_string());
        self
    }
    pub fn kind(mut self, kind: WindowKind) -> Self {
        self.kind = kind;
        self
    }
    pub fn above(mut self, on: bool) -> Self {
        self.above = on;
        self
    }
    pub fn below(mut self, on: bool) -> Self {
        self.below = on;
        self
    }
    pub fn sticky(mut self, on: bool) -> Self {
        self.sticky = on;
        self
    }
    pub fn skip_taskbar(mut self, on: bool) -> Self {
        self.skip_taskbar = on;
        self
    }
    pub fn transparent(mut self, on: bool) -> Self {
        self.transparent = on;
        self
    }

    /// Shows the window as a dialog of another program's window, named as
    /// desktop portals pass it: "wayland:HANDLE" (exported with
    /// xdg-foreign). Compositors keep it above that window and usually
    /// float and center it over it. Needs feature `layer-shell` (the
    /// fltk-sys fork) and Wayland; otherwise ignored, as are other forms
    /// ("x11:XID", "").
    pub fn parent_window(mut self, handle: &str) -> Self {
        self.parent_window = Some(handle.to_string());
        self
    }

    pub fn reserve(mut self, edge: Edge, px: i32) -> Self {
        self.reserve = Some((edge, px));
        self
    }
}

/// Opens the window and runs the app until it's closed or `Task::quit`.
pub fn run<A: App>(mut app: A, mut settings: Settings) -> Result<(), fltk::prelude::FltkError> {
    // Shell windows: pick the backend before FLTK opens its display.
    #[cfg(feature = "wayland")]
    let layer = wayland::prepare_backend(&settings);
    #[cfg(not(feature = "wayland"))]
    let layer = false;

    let fl = fltk::app::App::default();
    drag_scroll::install();
    theme::set_current(app.theme());
    let theme = theme::current();

    if settings.span && !layer {
        // On Wayland the compositor sizes a spanning panel; elsewhere use
        // the first screen.
        if let Some((edge, _)) = settings.reserve {
            // The panel's depth is its size across the edge (the reserved
            // space may be smaller, even 0).
            let px = match edge {
                Edge::Top | Edge::Bottom => settings.size.1,
                Edge::Left | Edge::Right => settings.size.0,
            };
            let (sx, sy, sw, sh) = fltk::app::screen_xywh(0);
            let (x, y, w, h) = match edge {
                Edge::Top => (sx, sy, sw, px),
                Edge::Bottom => (sx, sy + sh - px, sw, px),
                Edge::Left => (sx, sy, px, sh),
                Edge::Right => (sx + sw - px, sy, px, sh),
            };
            settings.size = (w, h);
            settings.position = Some((x, y));
        }
    }

    if let Some((corner, margin)) = settings.corner {
        CORNER.with(|c| c.set(Some((corner, margin))));
        if !layer {
            settings.position = Some(corner_position(corner, margin, settings.size));
        }
    }
    let (w, h) = settings.size;
    let mut win = Window::default().with_size(w, h).with_label(&settings.title);
    if let Some((x, y)) = settings.position.filter(|_| !layer) {
        win.set_pos(x, y);
    }
    LAYER.with(|l| l.set(layer));
    let overlay_x11 = settings.kind == WindowKind::Overlay && !layer;
    if overlay_x11 && !on_wayland() {
        win.set_override();
    }
    // The X11 class / Wayland app_id compositors match rules on; default
    // to the executable's name rather than FLTK's generic "FLTK".
    let class = settings.class.clone().or_else(|| {
        std::env::current_exe().ok()?.file_stem()?.to_str().map(str::to_owned)
    });
    if let Some(class) = &class {
        win.set_xclass(class);
    }
    win.set_border(settings.decorated);
    win.set_color(theme.background);
    theme::on_change(&win, {
        let mut win = win.clone();
        move |t| win.set_color(t.background)
    });

    // Messages from widget callbacks (UI thread) queue here; results of
    // background work arrive over `rx` and wake the event loop.
    let queue: Rc<RefCell<VecDeque<A::Message>>> = Rc::default();
    let (tx, rx) = mpsc::channel::<A::Message>();
    let emit: Rc<dyn Fn(A::Message)> = {
        let q = queue.clone();
        Rc::new(move |m| {
            let mut q = q.borrow_mut();
            // Wake the loop: a message sent from a timeout (which runs
            // inside FLTK's wait, which doesn't return for it) would
            // otherwise wait for the next event, arriving late and in
            // pairs. Once per batch.
            if q.is_empty() {
                fltk::app::awake();
            }
            q.push_back(m);
        })
    };

    let mut ctx = Ctx::new(emit.clone(), theme.clone());
    let root = app.view().build(&mut ctx);
    let mut bindings = ctx.into_bindings();
    let mut root = root;
    root.resize(0, 0, w, h);
    // The root always follows the window's size (the compositor sizes
    // panels; WMs may resize anything). "Not resizable" means the user
    // can't resize it, which a fixed size range says. A layer-shell
    // window gets its size from the compositor.
    win.resizable(&root);
    if !settings.resizable && !layer {
        win.size_range(w, h, w, h);
    }
    win.end();

    // FLTK's default window callback also closes on Escape; only react to
    // real close requests, and let the app decide.
    let close_requested = Rc::new(Cell::new(false));
    {
        let flag = close_requested.clone();
        win.set_callback(move |_| {
            if fltk::app::event() == fltk::enums::Event::Close {
                flag.set(true);
            }
        });
    }

    for sub in app.subscriptions() {
        match sub {
            Subscription::Every(interval, msg) => {
                let emit = emit.clone();
                fltk::app::add_timeout3(interval.as_secs_f64(), move |handle| {
                    emit(msg.clone());
                    fltk::app::repeat_timeout3(interval.as_secs_f64(), handle);
                });
            }
            Subscription::Worker(work) => {
                let tx = tx.clone();
                let sender = task::Sender::new(move |m| {
                    let ok = tx.send(m).is_ok();
                    fltk::app::awake();
                    ok
                });
                let _ = std::thread::Builder::new()
                    .name("heroui-worker".into())
                    .stack_size(task::WORKER_STACK)
                    .spawn(move || work(sender));
            }
        }
    }

    for b in bindings.iter_mut() {
        b(&app);
    }
    #[cfg(feature = "layer-shell")]
    if layer {
        wayland::apply_layer(&win, &settings);
    }
    #[cfg(feature = "layer-shell")]
    if settings.transparent && on_wayland() {
        wayland::make_transparent(&mut win);
        TRANSPARENT.with(|t| t.set(true));
    }
    #[cfg(feature = "layer-shell")]
    if let Some(handle) = settings.parent_window.as_deref().and_then(|h| h.strip_prefix("wayland:")).filter(|h| !h.is_empty()) {
        if on_wayland() {
            if let Ok(c) = std::ffi::CString::new(handle) {
                unsafe { fltk_sys::window::Fl_Window_wl_parent_exported(win.as_widget_ptr() as *mut fltk_sys::window::Fl_Window, c.as_ptr()) };
            }
        }
    }
    let _ = layer;
    win.show();
    if overlay_x11 && !on_wayland() {
        fltk::app::set_grab(Some(win.clone()));
        // Once it's mapped (focusing an unmapped window is an X error).
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let win = win.clone();
            fltk::app::add_timeout3(0.05, move |_| {
                if win.shown() && win.visible() {
                    x11::focus(&win);
                }
            });
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if !on_wayland() && x11::needed(&settings) {
        x11::apply(&win, &settings);
    }
    let rebuild = Rc::new(Cell::new(false));
    let init = app.init();
    if !run_task(init, &queue, &tx, &rebuild) {
        return Ok(());
    }
    // Messages it queued are handled on the first loop pass.
    fltk::app::awake();

    // Follow theme.conf live (e.g. edits from Appearance).
    let theme_changes = watch::theme_file();

    while fl.wait() {
        let mut changed = false;
        if theme_changes.as_ref().is_some_and(|rx| rx.try_iter().count() > 0) {
            let new = app.theme();
            if new != *theme::current() {
                theme::set_current(new);
            }
        }
        if close_requested.take() {
            match app.close_requested() {
                Some(msg) => queue.borrow_mut().push_back(msg),
                None => {
                    fl.quit();
                    return Ok(());
                }
            }
        }
        loop {
            let next = queue.borrow_mut().pop_front().or_else(|| rx.try_recv().ok());
            let Some(msg) = next else { break };
            changed = true;
            let task = app.update(msg);
            if !run_task(task, &queue, &tx, &rebuild) {
                fl.quit();
                return Ok(());
            }
        }
        if rebuild.take() {
            // A new view in place of the old one, same window.
            popover::forget_deleted();
            win.remove(&root);
            fltk::app::delete_widget(root.clone());
            win.begin();
            let mut ctx = Ctx::new(emit.clone(), theme::current());
            root = app.view().build(&mut ctx);
            win.end();
            bindings = ctx.into_bindings();
            root.resize(0, 0, win.w(), win.h());
            win.resizable(&root);
            changed = true;
            popover::forget_deleted();
            win.redraw();
        }
        if changed {
            for b in bindings.iter_mut() {
                b(&app);
            }
        }
        hover::update();
    }
    Ok(())
}

thread_local! {
    static TRANSPARENT: Cell<bool> = const { Cell::new(false) };
    static LAYER: Cell<bool> = const { Cell::new(false) };
}

/// True if the window asked for [`Settings::transparent`] really is
/// see-through (Wayland with the fltk-sys fork). Otherwise it's filled
/// with the theme background as usual, and an app may want to draw
/// differently (e.g. bar islands in a contrasting color).
/// The slow start-up that doesn't depend on what the window will show:
/// connecting to the display and loading the first font. For a process kept
/// waiting (HeroPortal's spare dialog) so `run` has less to do when the
/// request comes. Safe to call before `run`, which finds it done.
pub fn prewarm() {
    let _ = fltk::app::App::default();
    drag_scroll::install();
    fltk::draw::set_font(fltk::enums::Font::Helvetica, 14);
    let _ = fltk::draw::width("Ag");
}

pub fn is_transparent() -> bool {
    TRANSPARENT.with(Cell::get)
}

/// True if the window is a native layer-shell surface (a panel, desktop
/// widget, notification or overlay on a Wayland compositor that has
/// wlr-layer-shell).
pub fn is_layer() -> bool {
    LAYER.with(Cell::get)
}

/// Command line handling for programs that take no options: answers
/// `--version` / `-V` and `--help` / `-h` and exits, without opening a
/// window (or needing a display); any other argument is an error. Call it
/// first in `main`.
pub fn simple_args(name: &str, version: &str, about: &str) {
    // Every case exits, so only the first argument matters.
    if let Some(a) = std::env::args().nth(1) {
        match a.as_str() {
            "--version" | "-V" => {
                println!("{name} {version}");
                std::process::exit(0)
            }
            "--help" | "-h" => {
                println!("{name} {version}\n{about}\n\nUsage: {name}\n  --version  print the version\n  --help     print this");
                std::process::exit(0)
            }
            other => {
                eprintln!("{name}: unknown argument {other:?} (see --help)");
                std::process::exit(2)
            }
        }
    }
}

/// Runs `f` for every key press before any widget sees it (the focused
/// text field included); returning true consumes the key. For app-wide
/// shortcuts: test `fltk::app::event_key()` / `event_state()` inside.
pub fn on_key(f: impl Fn() -> bool + 'static) {
    drag_scroll::add_key_hook(f);
}

/// True when FLTK is running on its Wayland backend (hybrid builds pick
/// Wayland when available, X11 otherwise).
pub fn on_wayland() -> bool {
    unsafe { fltk_sys::fl::Fl_using_wayland() != 0 }
}

/// Starts a task's actions. Returns false if the app should quit.
fn run_task<M: Send + 'static>(
    task: Task<M>,
    queue: &Rc<RefCell<VecDeque<M>>>,
    tx: &mpsc::Sender<M>,
    rebuild: &Cell<bool>,
) -> bool {
    use task::Action;
    for action in task.0 {
        match action {
            Action::Message(m) => queue.borrow_mut().push_back(m),
            Action::Quit => return false,
            Action::Rebuild => rebuild.set(true),
            Action::Thread(work) => {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(work());
                    fltk::app::awake();
                });
            }
            #[cfg(feature = "tokio")]
            Action::Future(fut) => {
                let tx = tx.clone();
                task::runtime::spawn(Box::pin(async move {
                    let _ = tx.send(fut.await);
                    fltk::app::awake();
                }));
            }
        }
    }
    true
}
