//! Regression harness: hidden test-owned HWNDs, no taskbar takeover or settings writes.
use super::super::{ASSETS_READY, App, HOVER_OMEGA, LIVE_ICONS_READY, Press};
use crate::{assets::Visuals, gfx::Gfx, live_icons::LiveIconReader, thumbnails::Thumbnails};
use anyhow::Result;
use navalia_config::Config;
use navalia_core::{attention::Attention, frame::DockEdge, roster::Roster, spring::Spring};
use navalia_shell::{power, tracker::WindowTracker};
use std::{collections::HashMap, time::Instant};
use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        System::WinRT::{
            Composition::ICompositorDesktopInterop, CreateDispatcherQueueController, DQTAT_COM_STA,
            DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
            WS_EX_TOOLWINDOW, WS_POPUP,
        },
    },
    core::{Interface, w},
};

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
struct Fixture {
    app: App,
    _windows: [Window; 2],
}
impl Fixture {
    fn new() -> Result<Self> {
        let create = || unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Navalia hiding regression"),
                WS_POPUP,
                -32000,
                -32000,
                1,
                1,
                None,
                None,
                None,
                None,
            )
            .map(Window)
        };
        let windows = [create()?, create()?];
        let visual = windows[0].0;
        let input = windows[1].0;
        let gfx = Gfx::new()?;
        let target = unsafe {
            gfx.compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(visual, true)?
        };
        let config = Config::default();
        let app = App {
            visual,
            input,
            gfx,
            target,
            appbar: None,
            taskbar_worker: None,
            taskbar_retry: false,
            taskbar_deferred: None,
            consent_window: None,
            taskbar_attempts: 0,
            fullscreen: false,
            fullscreen_settle: Default::default(),
            smart_hidden: false,
            taskbar_cleared: false,
            roster: Roster::default(),
            tracker: WindowTracker::default(),
            windows: Vec::new(),
            windowless_apps: Vec::new(),
            process_watch: navalia_shell::tracker::ProcessExitWatch::default(),
            session_locked: false,
            last_foreground_handled: None,
            pending_id_retries: 0,
            last_rects: HashMap::new(),
            entries: Vec::new(),
            icons: Visuals::new(visual, ASSETS_READY)?,
            downloads: None,
            bin_full: false,
            _bin_watch: None,
            _saver_watch: power::SaverWatch::new(visual.0 as isize),
            pin_watch: None,
            badge_watch: None,
            attention: Attention::default(),
            attention_enabled: false,
            assets: HashMap::new(),
            live_icons: HashMap::new(),
            live_icon_checks: HashMap::new(),
            live_reader: LiveIconReader::new(visual, LIVE_ICONS_READY)?,
            assets_for: (0.0, false, 0, DockEdge::Bottom, false),
            placeholder: None,
            remove_label: None,
            config,
            slide: Spring::at(0.0, 24.0),
            press: None,
            last_activated: None,
            drag: None,
            incoming: Vec::new(),
            incoming_pin: None,
            drag_over: false,
            spring: None,
            spring_opened_group: false,
            switching: false,
            switch_started: Instant::now(),
            switch_ended: None,
            launched: Instant::now(),
            update_tried: None,
            follow: None,
            pointed: false,
            pending_drop: None,
            bounces: HashMap::new(),
            minimized: Vec::new(),
            thumbnails: Thumbnails::new(visual),
            flights: Vec::new(),
            snapshots: Vec::new(),
            menubar: None,
            edge_watch: None,
            dock_display: None,
            calmed: Vec::new(),
            started: false,
            stage: None,
            hovering: false,
            hovered: None,
            preview_for: None,
            hover_label_for: None,
            hover_label_ready: false,
            tracking_leave: false,
            defer_render: false,
            render_dirty: false,
            lift_scratch: Vec::new(),
            magnified_scratch: navalia_core::magnify::Magnified::default(),
            group_view: None,
            group_was_open: None,
            ghost: None,
            menu_open: false,
            mascot: None,
            // Initial registration notifications establish the baseline after
            // the queue starts, without playing a startup charging/saver act.
            power_seen: None,
            charging_shown: None,
            moments: crate::moments::Moments::default(),
            welcome_tries: 0,
            cursor: 0.0,
            amount: Spring::at(0.0, HOVER_OMEGA),
            last_frame: Instant::now(),
        };
        Ok(Self {
            app,
            _windows: windows,
        })
    }
}
fn queue() -> windows::core::Result<windows::System::DispatcherQueueController> {
    unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })
    }
}

#[test]
#[ignore = "Uses the native dock fixture on an interactive Windows desktop"]
fn grouped_window_counts_follow_windows_opened_minimized_and_closed() -> Result<()> {
    let _queue = queue()?;
    let mut fixture = Fixture::new()?;
    let app = &mut fixture.app;
    let explorer = super::super::preferences::explorer_id();
    let cmd = r"c:\windows\system32\cmd.exe";
    app.roster.sync([cmd, explorer.as_str()]);
    for (hwnd, id) in [
        (1, cmd),
        (2, cmd),
        (3, cmd),
        (4, cmd),
        (5, explorer.as_str()),
        (6, explorer.as_str()),
    ] {
        app.windows.push(navalia_shell::tracker::TrackedWindow {
            hwnd,
            app_id: id.to_owned(),
            minimized: hwnd == 2,
        });
    }
    let count = |app: &App, id: &str| {
        app.current_entries()
            .into_iter()
            .find(|entry| entry.id.as_deref() == Some(id))
            .map(|entry| entry.window_count)
    };
    assert_eq!(count(app, cmd), Some(4));
    assert_eq!(count(app, &explorer), Some(2));
    app.windows.retain(|window| window.hwnd >= 4);
    assert_eq!(count(app, cmd), Some(1));
    Ok(())
}

#[test]
#[ignore = "Native hiding regression; only hidden test-owned windows, no user settings writes"]
fn native_hiding_reconciles_all_modes_when_the_desktop_returns() -> Result<()> {
    let _queue = queue()?;
    let mut fixture = Fixture::new()?;
    let app = &mut fixture.app;
    for auto in [false, true] {
        for smart in [false, true] {
            for overlap in [false, true] {
                app.config.auto_hide = auto;
                app.config.smart_hide = smart;
                app.smart_hidden = !auto && smart && overlap;
                let hidden = auto || (smart && overlap);
                app.slide = Spring::at(if hidden { 0.0 } else { 1.0 }, 24.0);
                app.hide_if_unused()?;
                assert_eq!(
                    app.slide.target,
                    if hidden { 1.0 } else { 0.0 },
                    "auto={auto}, smart={smart}, overlap={overlap}"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "Native hiding regression; only hidden test-owned windows, no user settings writes"]
fn native_hiding_does_not_interrupt_a_pending_press_or_open_menu() -> Result<()> {
    let _queue = queue()?;
    let mut fixture = Fixture::new()?;
    let app = &mut fixture.app;
    for auto in [false, true] {
        app.config.auto_hide = auto;
        app.config.smart_hide = true;
        app.smart_hidden = !auto;
        app.slide = Spring::at(0.0, 24.0);
        app.press = Some(Press {
            id: "test-app".into(),
            at: POINT::default(),
            draggable: true,
        });
        app.hide_if_unused()?;
        assert_eq!(
            app.slide.target, 0.0,
            "a pending icon press must keep the dock visible"
        );
        app.press = None;
        app.menu_open = true;
        app.hide_if_unused()?;
        assert_eq!(
            app.slide.target, 0.0,
            "an open menu must keep the dock visible"
        );
        app.menu_open = false;
        app.hide_if_unused()?;
        assert_eq!(
            app.slide.target, 1.0,
            "hiding resumes once the interaction ends"
        );
        // A hide timeout can fire during the press. Releasing or cancelling
        // must rearm that same one-shot delay instead of leaving the dock up.
        app.slide = Spring::at(0.0, 24.0);
        app.press = Some(Press {
            id: "test-app".into(),
            at: POINT::default(),
            draggable: false,
        });
        assert!(app.on_release()?.is_none());
        assert!(unsafe {
            windows::Win32::UI::WindowsAndMessaging::KillTimer(
                Some(app.input),
                super::super::HIDE_TIMER,
            )
            .is_ok()
        });
        app.press = Some(Press {
            id: "test-app".into(),
            at: POINT::default(),
            draggable: false,
        });
        app.cancel_drag()?;
        assert!(unsafe {
            windows::Win32::UI::WindowsAndMessaging::KillTimer(
                Some(app.input),
                super::super::HIDE_TIMER,
            )
            .is_ok()
        });
    }
    Ok(())
}

#[test]
#[ignore = "Native hiding regression; only hidden test-owned windows, no user settings writes"]
fn native_hiding_clears_overlap_when_automatic_hiding_takes_precedence() -> Result<()> {
    let _queue = queue()?;
    let mut fixture = Fixture::new()?;
    let app = &mut fixture.app;
    app.config.auto_hide = true;
    app.config.smart_hide = true;
    app.smart_hidden = true; // Previous smart-only mode.
    app.slide = Spring::at(1.0, 24.0);
    app.update_smart_hiding()?;
    assert!(
        !app.smart_hidden,
        "automatic mode must not retain intelligent overlap state"
    );
    assert_eq!(
        app.slide.target, 1.0,
        "the desktop does not override automatic hiding"
    );
    app.config.auto_hide = false;
    app.hide_if_unused()?;
    assert_eq!(
        app.slide.target, 0.0,
        "smart-only mode shows an unobstructed desktop"
    );
    Ok(())
}

#[test]
#[ignore = "Native timer regression; only hidden test-owned windows, no user settings writes"]
fn fullscreen_timer_uses_unified_visual_hwnd_and_clears_when_idle() -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, PM_REMOVE, PeekMessageW, SetTimer, WM_TIMER,
    };

    let _queue = queue()?;
    let mut fixture = Fixture::new()?;
    let app = &mut fixture.app;
    unsafe {
        assert_ne!(
            SetTimer(Some(app.visual), super::super::FULLSCREEN_TIMER, 10, None),
            0
        );
    }
    app.update_fullscreen()?;
    std::thread::sleep(std::time::Duration::from_millis(50));
    let mut msg = MSG::default();
    while unsafe {
        PeekMessageW(&mut msg, Some(app.visual), WM_TIMER, WM_TIMER, PM_REMOVE).as_bool()
    } {
        assert_ne!(msg.wParam.0, super::super::FULLSCREEN_TIMER);
    }
    Ok(())
}

#[test]
fn fullscreen_hides_immediately_when_observed() {
    use super::FullscreenSettle;
    use std::time::Duration;

    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut settle = FullscreenSettle::default();

    // Full screen seen: applies immediately without a visible delay.
    assert_eq!(settle.observe((true, true), at(0)), ((true, true), None));
}

#[test]
fn leaving_fullscreen_applies_after_a_short_settle() {
    use super::{FULLSCREEN_SHOW_SETTLE, FullscreenSettle};
    use std::time::Duration;

    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut settle = FullscreenSettle::default();
    assert_eq!(settle.observe((true, false), at(0)), ((true, false), None));

    assert_eq!(
        settle.observe((false, false), at(1_000)),
        ((true, false), Some(FULLSCREEN_SHOW_SETTLE))
    );
    // A one-off full-screen reading in between does not stay stuck.
    assert_eq!(
        settle.observe((true, false), at(1_030)),
        ((true, false), None)
    );
    assert_eq!(
        settle.observe((false, false), at(1_100)),
        ((true, false), Some(FULLSCREEN_SHOW_SETTLE))
    );
    assert_eq!(
        settle.observe((false, false), at(1_180)),
        ((false, false), None)
    );
}

#[test]
#[ignore = "Measures dock rebuilds on hidden windows; run explicitly with --nocapture"]
fn measure_dock_rebuilds() -> Result<()> {
    let _queue = queue()?;
    let mut fixture = Fixture::new()?;
    let app = &mut fixture.app;
    // Full screen keeps the test's windows hidden.
    app.fullscreen = true;
    let ids: Vec<String> = (0..16)
        .map(|index| format!(r"c:\navalia-test\app{index}.exe"))
        .collect();
    let mut times = Vec::new();
    for round in 0..40 {
        // An app opening or closing changes the scene's inputs each time.
        app.roster
            .sync(ids.iter().skip(round % 2).map(String::as_str));
        let started = Instant::now();
        app.refresh()?;
        times.push(started.elapsed());
    }
    let first = times.remove(0);
    times.sort();
    eprintln!(
        "first {first:?}, median {:?}, slowest {:?}",
        times[times.len() / 2],
        times[times.len() - 1]
    );
    Ok(())
}
