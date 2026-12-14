//! Observes screen edges on a dedicated timer thread while auto-hide is active.

use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::Result;
use navalia_core::frame::DockEdge;
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        GetCursorPos, GetMessageW, KillTimer, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
        PostThreadMessageW, SetTimer, WM_APP, WM_QUIT, WM_TIMER,
    },
};

pub const CHANGED: u32 = WM_APP + 26;
const WAKE_THREAD: u32 = WM_APP + 27;
const DWELL: Duration = Duration::from_millis(250);
const MENU_DWELL: Duration = Duration::from_millis(150);
const EDGE_DEPTH: i32 = 2;
const NEAR_EDGE_PX: i32 = 64;
const SAMPLE_ACTIVE_MS: u32 = 80;
const SAMPLE_MOVING_MS: u32 = 160;
const SAMPLE_IDLE_MS: u32 = 400;
const IDLE_BACKOFF_AFTER: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    MenuBar,
    Dock(RECT),
}

impl Target {
    fn delay(self) -> Duration {
        match self {
            Self::MenuBar => MENU_DWELL,
            Self::Dock(_) => DWELL,
        }
    }
}

pub enum Reveal {
    Idle,
    Wait(Duration),
    Ready(Target),
}

#[derive(Default)]
struct Edges {
    window: isize,
    thread: u32,
    paused: bool,
    top: Option<RECT>,
    /// The displays a hidden dock can be revealed on, and the edge it sits on.
    screens: Vec<RECT>,
    dock_edge: DockEdge,
    pointer_screen: Option<RECT>,
    target: Option<Target>,
    entered: Option<Instant>,
}

static EDGES: Mutex<Edges> = Mutex::new(Edges {
    window: 0,
    thread: 0,
    paused: false,
    top: None,
    screens: Vec::new(),
    dock_edge: DockEdge::Bottom,
    pointer_screen: None,
    target: None,
    entered: None,
});

impl Edges {
    fn at(&self, point: POINT, screen: Option<RECT>) -> Option<Target> {
        if self.top.is_some_and(|bar| {
            (bar.left..bar.right).contains(&point.x)
                && (bar.bottom - EDGE_DEPTH..bar.bottom).contains(&point.y)
        }) {
            return Some(Target::MenuBar);
        }
        // The bottom bar, checked first, keeps its edge.
        screen
            .filter(|screen| match self.dock_edge {
                DockEdge::Bottom => point.y >= screen.bottom - EDGE_DEPTH,
                DockEdge::Left => point.x < screen.left + EDGE_DEPTH,
                DockEdge::Right => point.x >= screen.right - EDGE_DEPTH,
            })
            .map(Target::Dock)
    }

    fn near_edge(&self, point: POINT, margin: i32) -> bool {
        if self.top.is_some_and(|bar| {
            (bar.left..bar.right).contains(&point.x)
                && (bar.bottom - margin..bar.bottom + margin).contains(&point.y)
        }) {
            return true;
        }
        self.pointer_screen
            .is_some_and(|screen| match self.dock_edge {
                DockEdge::Bottom => point.y >= screen.bottom - margin,
                DockEdge::Left => point.x < screen.left + margin,
                DockEdge::Right => point.x >= screen.right - margin,
            })
    }

    fn desired_interval_ms(&self, point: POINT, moved: bool, idle_for: Duration) -> u32 {
        if self.paused || (self.top.is_none() && self.screens.is_empty()) {
            return 0;
        }
        if self.target.is_some() {
            return SAMPLE_ACTIVE_MS;
        }
        if moved || idle_for < IDLE_BACKOFF_AFTER {
            return if self.near_edge(point, NEAR_EDGE_PX) {
                SAMPLE_ACTIVE_MS
            } else {
                SAMPLE_MOVING_MS
            };
        }
        SAMPLE_IDLE_MS
    }

    fn observe(&mut self, point: POINT, now: Instant) -> bool {
        let screen = self.screens.iter().copied().find(|screen| {
            (screen.left..screen.right).contains(&point.x)
                && (screen.top..screen.bottom).contains(&point.y)
        });
        let changed_screen = self.pointer_screen != screen;
        self.pointer_screen = screen;
        let target = self.at(point, screen);
        if target == self.target {
            return changed_screen;
        }
        self.target = target;
        self.entered = target.map(|_| now);
        true
    }

    fn set_top(&mut self, top: Option<RECT>) {
        if top != self.top {
            self.top = top;
            if self.target == Some(Target::MenuBar) {
                self.target = None;
                self.entered = None;
            }
        }
    }

    fn set_screens(&mut self, screens: Vec<RECT>, edge: DockEdge) {
        if let Some(Target::Dock(screen)) = self.target
            && (!screens.contains(&screen) || edge != self.dock_edge)
        {
            self.target = None;
            self.entered = None;
        }
        self.screens = screens;
        self.dock_edge = edge;
    }

    fn dwell(&mut self, point: POINT, now: Instant) -> Reveal {
        self.observe(point, now);
        let (Some(entered), Some(target)) = (self.entered, self.target) else {
            return Reveal::Idle;
        };
        let elapsed = now.saturating_duration_since(entered);
        let delay = target.delay();
        if elapsed < delay {
            return Reveal::Wait(delay - elapsed);
        }
        self.entered = None;
        Reveal::Ready(target)
    }
}

fn lock() -> MutexGuard<'static, Edges> {
    EDGES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wake_thread(thread: u32) {
    if thread != 0 {
        // SAFETY: Posting to the queue created before `thread` was stored.
        unsafe {
            let _ = PostThreadMessageW(thread, WAKE_THREAD, WPARAM(0), LPARAM(0));
        }
    }
}

fn active_thread(edges: &Edges) -> u32 {
    if !edges.paused && (edges.top.is_some() || !edges.screens.is_empty()) {
        edges.thread
    } else {
        0
    }
}

pub fn set_menu_bar(top: Option<RECT>) {
    let thread = {
        let mut edges = lock();
        edges.set_top(top);
        active_thread(&edges)
    };
    wake_thread(thread);
}

/// The displays a hidden dock can come out on, from `edge` of each.
pub fn set_dock_monitors(screens: Vec<RECT>, edge: DockEdge) {
    let thread = {
        let mut edges = lock();
        edges.set_screens(screens, edge);
        active_thread(&edges)
    };
    wake_thread(thread);
}

/// Pauses or resumes cursor edge watching (e.g. while session is locked).
pub fn set_paused(paused: bool) {
    let thread = {
        let mut edges = lock();
        if edges.paused == paused {
            return;
        }
        edges.paused = paused;
        if paused {
            edges.target = None;
            edges.entered = None;
            0
        } else if edges.top.is_some() || !edges.screens.is_empty() {
            edges.thread
        } else {
            0
        }
    };
    wake_thread(thread);
}

pub fn poll(point: POINT) -> Reveal {
    lock().dwell(point, Instant::now())
}

/// Dwell is owned by the UI thread while observations arrive from the watcher.
pub fn pending() -> (Option<Target>, Option<Duration>) {
    let edges = lock();
    (
        edges.target,
        edges
            .entered
            .zip(edges.target)
            .map(|(entered, target)| target.delay().saturating_sub(entered.elapsed())),
    )
}

pub fn retry_on_move(target: Target) {
    let mut edges = lock();
    if edges.target == Some(target) {
        edges.target = None;
        edges.entered = None;
    }
}

pub struct EdgeWatch {
    thread: u32,
    join: Option<JoinHandle<()>>,
}

impl EdgeWatch {
    pub fn start(window: HWND) -> Result<Self> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let join = thread::Builder::new()
            .name("navalia-edge".into())
            .spawn(move || {
                navalia_shell::power::set_thread_efficiency(true);
                // SAFETY: This thread owns the message queue and timer.
                unsafe {
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let mut interval_ms = SAMPLE_ACTIVE_MS;
                    let mut timer = match SetTimer(None, 0, interval_ms, None) {
                        0 => {
                            let _ = sender.send(Err(windows::core::Error::from_thread()));
                            return;
                        }
                        id => Some(id),
                    };
                    let _ = sender.send(Ok(GetCurrentThreadId()));
                    let mut last_point = None;
                    let mut last_move = Instant::now();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        if msg.message == WM_TIMER || msg.message == WAKE_THREAD {
                            let next_ms = sample_cursor(&mut last_point, &mut last_move);
                            if next_ms == 0 {
                                if let Some(id) = timer.take() {
                                    let _ = KillTimer(None, id);
                                }
                                interval_ms = 0;
                            } else if next_ms != interval_ms {
                                let id = SetTimer(None, timer.unwrap_or(0), next_ms, None);
                                if id != 0 {
                                    timer = Some(id);
                                    interval_ms = next_ms;
                                }
                            }
                        }
                    }
                    if let Some(id) = timer {
                        let _ = KillTimer(None, id);
                    }
                }
            })?;
        match receiver.recv() {
            Ok(Ok(thread)) => {
                {
                    let mut edges = lock();
                    edges.window = window.0 as isize;
                    edges.thread = thread;
                }
                Ok(Self {
                    thread,
                    join: Some(join),
                })
            }
            result => {
                let _ = join.join();
                Err(anyhow::anyhow!(
                    "could not watch the screen edge: {result:?}"
                ))
            }
        }
    }
}

impl Drop for EdgeWatch {
    fn drop(&mut self) {
        {
            let mut edges = lock();
            edges.window = 0;
            edges.thread = 0;
            edges.pointer_screen = None;
            edges.target = None;
            edges.entered = None;
        }
        // SAFETY: Posting to the queue created before the thread reported ready.
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn sample_cursor(last_point: &mut Option<POINT>, last_move: &mut Instant) -> u32 {
    if let Ok(edges) = EDGES.try_lock()
        && (edges.paused || (edges.top.is_none() && edges.screens.is_empty()))
    {
        return 0;
    }
    let mut point = POINT::default();
    // SAFETY: The output is live and this thread only reads cursor position.
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return SAMPLE_IDLE_MS;
    }
    let now = Instant::now();
    let moved = *last_point != Some(point);
    if moved {
        *last_point = Some(point);
        *last_move = now;
    }
    let idle_for = now.saturating_duration_since(*last_move);
    let mut next_ms = SAMPLE_ACTIVE_MS;
    let window = EDGES.try_lock().ok().and_then(|mut edges| {
        let notify = edges.window != 0 && edges.observe(point, now);
        next_ms = edges.desired_interval_ms(point, moved, idle_for);
        notify.then_some(edges.window)
    });
    if let Some(window) = window {
        // SAFETY: Post a scalar notification without waiting for the UI.
        unsafe {
            let _ = PostMessageW(Some(HWND(window as *mut _)), CHANGED, WPARAM(0), LPARAM(0));
        }
    }
    next_ms
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Requires a Windows desktop and a stationary pointer"]
    fn watcher_detects_a_pointer_already_at_the_edge() -> Result<()> {
        use windows::{
            Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, PM_REMOVE, WS_POPUP},
            core::w,
        };
        // SAFETY: A test-owned hidden receiving window. The test reads the
        // cursor and pumps only its own messages without injecting input.
        unsafe {
            let window = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("Navalia edge test"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )?;
            let result = (|| -> Result<()> {
                set_paused(false);
                let mut point = POINT::default();
                GetCursorPos(&mut point)?;
                set_menu_bar(Some(RECT {
                    left: point.x - 200,
                    right: point.x + 200,
                    top: point.y - 29,
                    bottom: point.y + 1,
                }));
                let watch = EdgeWatch::start(window)?;
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut msg = MSG::default();
                let mut received = false;
                while Instant::now() < deadline {
                    if PeekMessageW(&mut msg, Some(window), CHANGED, CHANGED, PM_REMOVE).as_bool() {
                        received = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    received,
                    "edge notification must arrive without a new mouse event"
                );
                drop(watch);
                set_menu_bar(None);
                Ok(())
            })();
            let _ = DestroyWindow(window);
            result
        }
    }

    #[test]
    fn a_side_dock_comes_out_of_its_side_and_the_menu_bar_keeps_the_corner() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut edges = Edges::default();
        edges.set_top(Some(RECT {
            top: 1045,
            ..screen
        }));
        edges.set_screens(vec![screen], DockEdge::Left);
        assert_eq!(
            edges.at(POINT { x: 0, y: 500 }, Some(screen)),
            Some(Target::Dock(screen))
        );
        assert_eq!(edges.at(POINT { x: 900, y: 0 }, Some(screen)), None);
        assert_eq!(
            edges.at(POINT { x: 0, y: 1079 }, Some(screen)),
            Some(Target::MenuBar)
        );
        edges.set_screens(vec![screen], DockEdge::Right);
        assert_eq!(
            edges.at(POINT { x: 1919, y: 500 }, Some(screen)),
            Some(Target::Dock(screen))
        );
        assert_eq!(edges.at(POINT { x: 0, y: 500 }, Some(screen)), None);
    }

    #[test]
    fn menu_bar_reveals_sooner_without_changing_dock_switching_delay() {
        let start = Instant::now();
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let wing = RECT {
            left: 0,
            top: 1045,
            right: 500,
            bottom: 1080,
        };
        let bar_point = POINT { x: 200, y: 1079 };
        let dock_point = POINT { x: 700, y: 1079 };
        let mut edges = Edges::default();
        edges.set_top(Some(wing));
        edges.set_screens(vec![screen], DockEdge::Bottom);
        edges.observe(bar_point, start);
        assert!(matches!(
            edges.dwell(bar_point, start + MENU_DWELL),
            Reveal::Ready(Target::MenuBar)
        ));
        edges.observe(dock_point, start);
        assert!(matches!(
            edges.dwell(dock_point, start + MENU_DWELL),
            Reveal::Wait(_)
        ));
        assert!(matches!(
            edges.dwell(dock_point, start + DWELL),
            Reveal::Ready(Target::Dock(_))
        ));
    }

    #[test]
    fn an_unchanged_bar_layout_does_not_cancel_hover_dwell() {
        let mut edges = Edges::default();
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let point = POINT { x: 700, y: 1079 };
        let start = Instant::now();
        edges.set_top(Some(screen));
        assert!(edges.observe(point, start));
        edges.set_top(Some(screen));
        assert!(matches!(
            edges.dwell(point, start + DWELL),
            Reveal::Ready(Target::MenuBar)
        ));
        assert!(matches!(edges.dwell(point, start + DWELL), Reveal::Idle));
    }

    #[test]
    fn dwell_follows_the_bottom_of_the_display_with_the_pointer() {
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let secondary = RECT {
            left: -1280,
            top: -200,
            right: 0,
            bottom: 824,
        };
        let mut edges = Edges::default();
        edges.set_screens(vec![primary, secondary], DockEdge::Bottom);
        let start = Instant::now();
        let left = POINT { x: -700, y: 823 };
        let right = POINT { x: 700, y: 1079 };
        assert!(edges.observe(right, start));
        assert!(edges.observe(left, start + Duration::from_millis(100)));
        assert!(matches!(edges.dwell(left, start + DWELL), Reveal::Wait(_)));
        assert!(
            matches!(edges.dwell(left, start + DWELL * 2), Reveal::Ready(Target::Dock(screen)) if screen == secondary)
        );
        edges.set_screens(vec![primary], DockEdge::Bottom);
        assert!(matches!(edges.dwell(left, start + DWELL * 3), Reveal::Idle));
    }

    #[test]
    fn monitor_entry_notifies_before_the_pointer_reaches_the_edge() {
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let secondary = RECT {
            left: 1920,
            right: 3840,
            ..primary
        };
        let mut edges = Edges::default();
        edges.set_screens(vec![primary, secondary], DockEdge::Bottom);
        let now = Instant::now();
        assert!(edges.observe(POINT { x: 700, y: 500 }, now));
        assert!(edges.observe(POINT { x: 2500, y: 500 }, now));
        assert_eq!(edges.target, None);
        assert!(!edges.observe(POINT { x: 2600, y: 500 }, now));
    }

    #[test]
    fn pending_reveal_cancels_when_the_pointer_crosses_the_edge() {
        let mut edges = Edges::default();
        edges.set_screens(
            vec![RECT {
                left: 0,
                top: -900,
                right: 1600,
                bottom: 0,
            }],
            DockEdge::Bottom,
        );
        let start = Instant::now();
        assert!(edges.observe(POINT { x: 800, y: -1 }, start));
        assert!(matches!(
            edges.dwell(POINT { x: 800, y: 0 }, start + DWELL),
            Reveal::Idle
        ));
    }

    #[test]
    fn polling_interval_backs_off_when_idle_or_disabled() {
        let mut edges = Edges::default();
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(
            edges.desired_interval_ms(POINT { x: 500, y: 500 }, false, Duration::from_secs(10)),
            0
        );
        edges.set_screens(vec![screen], DockEdge::Bottom);
        edges.observe(POINT { x: 500, y: 500 }, Instant::now());
        assert_eq!(
            edges.desired_interval_ms(POINT { x: 500, y: 500 }, true, Duration::ZERO),
            SAMPLE_MOVING_MS
        );
        assert_eq!(
            edges.desired_interval_ms(POINT { x: 500, y: 500 }, false, Duration::from_secs(3)),
            SAMPLE_IDLE_MS
        );
        // Idle near the edge without an active edge dwell backs off too instead of spinning at 80 ms forever.
        assert_eq!(
            edges.desired_interval_ms(POINT { x: 500, y: 1050 }, false, Duration::from_secs(3)),
            SAMPLE_IDLE_MS
        );
        assert_eq!(
            edges.desired_interval_ms(POINT { x: 500, y: 1050 }, true, Duration::ZERO),
            SAMPLE_ACTIVE_MS
        );
        edges.paused = true;
        assert_eq!(
            edges.desired_interval_ms(POINT { x: 500, y: 1050 }, true, Duration::ZERO),
            0
        );
    }
}
