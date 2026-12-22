//! Startup, shutdown, taskbar takeover, updates and the message loop.

use std::{collections::HashMap, env, sync::atomic::Ordering, thread, time::Instant};

use anyhow::Result;
use navalia_core::{attention::Attention, frame::DockEdge, spring::Spring};
use navalia_shell::{
    appbar::AppBar,
    power,
    recycle_bin::BinWatch,
    status,
    system::{downloads_folder, primary_monitor},
    taskbar,
    tracker::{self, WindowTracker},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmFlush, DwmSetWindowAttribute},
        System::{
            Console::{CTRL_C_EVENT, SetConsoleCtrlHandler},
            LibraryLoader::GetModuleHandleW,
            Ole::{IDropTarget, OleInitialize, OleUninitialize, RegisterDragDrop, RevokeDragDrop},
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU, VK_TAB},
            WindowsAndMessaging::{
                CreateWindowExW, DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY,
                EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED,
                EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MOVESIZEEND, FindWindowW, GetMessageW, IDC_ARROW, KillTimer,
                LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW,
                RegisterShellHookWindow, RegisterWindowMessageW, SetTimer, WINDOW_EX_STYLE,
                WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_QUIT, WNDCLASSW,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{BOOL, Interface, w},
};

use crate::{
    assets::Visuals, drop::DropTarget, gfx::Gfx, live_icons::LiveIconReader, strings,
    thumbnails::Thumbnails,
};

use super::{
    APP, APPBAR_CALLBACK, ASSETS_READY, App, BIN_CHANGED, CLOAK_HOOK, CONFIG_CHANGED, DROP_WINDOW,
    FOREGROUND_HOOK, HOVER_OMEGA, LAST_FRONT, LAUNCH_BOUNCE_LIMIT, LIVE_ICONS_READY, LOCATION_HOOK,
    MAIN_WINDOW, MAX_SNAPSHOTS, MINIMIZE_HOOK, MOVESIZE_HOOK, Outside, PINS_CHANGED, SHELL_HOOK,
    SYNC_DELAY_MS, SYNC_TIMER, TASKBAR_CREATED, TASKBAR_DELAY_MS, TASKBAR_MAX_ATTEMPTS,
    TASKBAR_PREFS_CHANGED, TASKBAR_TAKEN, TASKBAR_TIMER, UPDATE_AFTER_START, UPDATE_EVERY,
    UPDATE_RETRY, UPDATE_TIMER, WINDOW_CLASS, WINDOW_LIFECYCLE_HOOK,
    events::{on_win_event, wndproc},
    feedback::query_bin_in_background,
    millis,
    preferences::{load_config, roster_from},
    with_app, with_app_then,
};

pub fn request_quit() {
    // SAFETY: Searches for the window and posts a message with no associated data.
    unsafe {
        if let Ok(hwnd) = FindWindowW(WINDOW_CLASS, None) {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

pub(super) unsafe extern "system" fn on_console_ctrl(event: u32) -> BOOL {
    let hwnd = MAIN_WINDOW.load(Ordering::Relaxed);
    if event == CTRL_C_EVENT && hwnd != 0 {
        // SAFETY: Only a message is sent; if the window no longer exists, the call has no effect.
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return true.into();
    }
    false.into()
}

pub(super) fn main_window() -> HWND {
    HWND(MAIN_WINDOW.load(Ordering::Relaxed) as *mut _)
}

/// `true` if the dock already lists the window `hwnd` and its app is in the roster.
pub(super) fn is_tracked(hwnd: isize) -> bool {
    APP.with(|cell| {
        cell.try_borrow().is_ok_and(|app| {
            app.as_ref().is_some_and(|app| {
                app.windows
                    .iter()
                    .find(|window| window.hwnd == hwnd)
                    .is_some_and(|window| app.roster.is_running(&window.app_id))
            })
        })
    })
}

/// `true` if `hwnd` is currently in the dock's tracked window list.
pub(super) fn is_tracked_window(hwnd: isize) -> bool {
    APP.with(|cell| {
        cell.try_borrow().is_ok_and(|app| {
            app.as_ref()
                .is_some_and(|app| app.windows.iter().any(|window| window.hwnd == hwnd))
        })
    })
}

pub(super) fn is_animating() -> bool {
    APP.with_borrow(|app| app.as_ref().is_some_and(App::is_animating))
}

fn is_active() -> bool {
    APP.with_borrow(|app| {
        app.as_ref()
            .is_some_and(|app| app.is_animating() || app.hovering || app.drag.is_some())
    })
}

fn set_defer_render(defer: bool) {
    APP.with_borrow_mut(|app| {
        if let Some(app) = app.as_mut() {
            app.defer_render = defer;
        }
    });
}

/// Main loop. Sleeps while idle (0% CPU) and advances one frame per display
/// refresh while an animation or hovered magnification frame is pending.
///
/// Outside active interaction/animations, the thread uses EcoQoS because
/// remaining work (window tracking and recomposition) is not time-sensitive.
pub(super) fn message_loop() {
    let mut msg = MSG::default();
    let mut was_active = None;
    unsafe {
        loop {
            let animating = is_animating();
            let active = animating || is_active();
            if was_active != Some(active) {
                power::set_thread_efficiency(!active);
                if was_active == Some(true) {
                    with_app("memory trim", |app| {
                        app.schedule_trim();
                        Ok(())
                    });
                }
                was_active = Some(active);
            }
            if animating {
                if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    set_defer_render(true);
                    loop {
                        if msg.message == WM_QUIT {
                            set_defer_render(false);
                            return;
                        }
                        DispatchMessageW(&msg);
                        if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            break;
                        }
                    }
                    set_defer_render(false);
                }
                with_app_then("animation", App::tick);
                // Wait for the next refresh to pace animation without timers;
                // fall back briefly if DWM composition is unavailable (lock/RDP).
                if DwmFlush().is_err() {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
            } else {
                let status = GetMessageW(&mut msg, None, 0, 0);
                if status.0 <= 0 {
                    if status.0 < 0 {
                        navalia_shell::log::line("error reading Windows message queue");
                    }
                    return;
                }
                DispatchMessageW(&msg);
            }
        }
    }
}

pub fn run() -> Result<()> {
    let startup = Instant::now();
    navalia_shell::log::line(concat!("started, version ", env!("CARGO_PKG_VERSION")));
    let gfx = Gfx::new()?.with_error_handler(crate::recovery::graphics_error);
    // SAFETY: The thread is already a single-threaded COM apartment (see
    // `main`); OLE adds drag and drop on top of it and is released at the end.
    unsafe { OleInitialize(None)? };

    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WINDOW_CLASS;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        });

        let base = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let create = |extra: WINDOW_EX_STYLE| {
            CreateWindowExW(
                base | extra,
                class,
                w!("Navalia"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )
        };
        let visual = create(WS_EX_LAYERED | WS_EX_TRANSPARENT)?;
        let input = create(WINDOW_EX_STYLE::default())?;

        // Without this, the system backdrop brush appears black. Windows 10
        // does not know the attribute; the dock then draws solid glass
        // (`system::transparency_enabled`), so the error is not fatal.
        let enable = BOOL::from(true);
        let _ = DwmSetWindowAttribute(
            visual,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&raw const enable).cast(),
            size_of::<BOOL>() as u32,
        );

        let target = gfx
            .compositor
            .cast::<ICompositorDesktopInterop>()?
            .CreateDesktopWindowTarget(visual, true)?;

        navalia_config::migrate_legacy_folder();
        let config = load_config();
        strings::set_language(config.language);
        crate::appearance::set(config.appearance);
        crate::appearance::set_menu_bar(config.menu_bar_appearance);
        crate::appearance::set_taskbar(&config);
        let roster = roster_from(&config);
        let auto_hide = config.auto_hide;
        let slide_omega = config.dock_auto_hide_speed.omega();
        let mut app = App {
            visual,
            input,
            gfx,
            target,
            appbar: AppBar::register(visual, APPBAR_CALLBACK),
            taskbar_worker: None,
            taskbar_retry: false,
            taskbar_deferred: None,
            consent_window: None,
            taskbar_attempts: 0,
            fullscreen: false,
            fullscreen_settle: Default::default(),
            smart_hidden: false,
            taskbar_cleared: false,
            roster,
            tracker: WindowTracker::default(),
            windows: Vec::new(),
            windowless_apps: Vec::new(),
            process_watch: tracker::ProcessExitWatch::default(),
            session_locked: false,
            last_foreground_handled: None,
            pending_id_retries: 0,
            last_rects: HashMap::new(),
            entries: Vec::new(),
            icons: Visuals::new(visual, ASSETS_READY)?,
            downloads: downloads_folder(),
            bin_full: false,
            _bin_watch: BinWatch::register(input, BIN_CHANGED),
            _saver_watch: power::SaverWatch::new(visual.0 as isize),
            pin_watch: navalia_shell::pins::watch(visual.0 as isize, PINS_CHANGED),
            badge_watch: status::watch_taskbar_settings(visual.0 as isize, TASKBAR_PREFS_CHANGED),
            attention: Attention::default(),
            attention_enabled: status::taskbar_badges_enabled(),
            assets: HashMap::new(),
            live_icons: HashMap::new(),
            live_icon_checks: HashMap::new(),
            live_reader: LiveIconReader::new(visual, LIVE_ICONS_READY)?,
            assets_for: (0.0, false, 0, DockEdge::Bottom, false),
            placeholder: None,
            remove_label: None,
            config,
            slide: Spring::at(if auto_hide { 1.0 } else { 0.0 }, slide_omega),
            press: None,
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
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let _ = CONFIG_CHANGED.set(RegisterWindowMessageW(
            navalia_shell::dock_link::CONFIG_CHANGED,
        ));
        MAIN_WINDOW.store(visual.0 as isize, Ordering::Relaxed);
        // The dock inherits the "ignore Ctrl+C" attribute from its parent
        // (some tools enable it), so clear it to ensure Ctrl+C is handled.
        let _ = SetConsoleCtrlHandler(None, false);
        let _ = SetConsoleCtrlHandler(Some(on_console_ctrl), true);

        // Apps uninstalled while Navalia was closed leave the dock, and pins
        // changed on the Windows taskbar sync once before the first frame.
        if let Err(error) = app.sync_taskbar_pins() {
            navalia_shell::log::line(&format!("Windows taskbar pins: {error:#}"));
        }
        app.sync()?;
        // `sync` recomposes only when the list changes; run it unconditionally at startup.
        if app.stage.is_none() {
            app.refresh()?;
        }
        // After the dock: creating the bar and reserving its strip take
        // 60-130 ms, which the dock no longer waits for.
        app.apply_menu_bar_setting();

        // The shell notifies this window when a window is created, closed,
        // activated, or requests attention.
        let _ = SHELL_HOOK.set(RegisterWindowMessageW(w!("SHELLHOOK")));
        RegisterShellHookWindow(input).ok()?;
        // Delivered through this thread's message loop; no code runs in other processes.
        let minimize_hook = SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        MINIMIZE_HOOK.store(minimize_hook.0 as isize, Ordering::Relaxed);
        // Switching virtual desktops hides (cloaks) the windows of the one
        // left and shows those of the one entered, and no shell hook says so.
        let cloak_hook = SetWinEventHook(
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        CLOAK_HOOK.store(cloak_hook.0 as isize, Ordering::Relaxed);
        // Alt+Tab: the switcher coming to the front. One event per window
        // switch, so it costs nothing while the user works in one app.
        let foreground_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        FOREGROUND_HOOK.store(foreground_hook.0 as isize, Ordering::Relaxed);
        let location_hook = SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        LOCATION_HOOK.store(location_hook.0 as isize, Ordering::Relaxed);
        let movesize_hook = SetWinEventHook(
            EVENT_SYSTEM_MOVESIZEEND,
            EVENT_SYSTEM_MOVESIZEEND,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        MOVESIZE_HOOK.store(movesize_hook.0 as isize, Ordering::Relaxed);
        let lifecycle_hook = SetWinEventHook(
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_HIDE,
            None,
            Some(on_win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        WINDOW_LIFECYCLE_HOOK.store(lifecycle_hook.0 as isize, Ordering::Relaxed);
        LAST_FRONT.store(tracker::foreground_window(), Ordering::Relaxed);
        let target: IDropTarget = DropTarget.into();
        RegisterDragDrop(input, &target)?;
        DROP_WINDOW.store(input.0 as isize, Ordering::Relaxed);

        app.schedule_update();
        app.sync_break_timer();
        app.sync_taskband();
        // The day's greeting, or a new version's celebration; and again
        // after an unlock (see `on_session_change`).
        app.arm_welcome();
        let _ = WTSRegisterSessionNotification(input, NOTIFY_FOR_THIS_SESSION);
        APP.set(Some(app));
    }

    // Hiding the taskbar is a synchronous Explorer call that takes 50–500 ms
    // depending on load. Run it off the UI thread after the dock is visible.
    query_bin_in_background();
    with_app("hide Windows taskbar", |app| app.request_taskbar(false));

    navalia_shell::log::line(&format!(
        "UI ready {} ms after app::run; entering the message loop",
        startup.elapsed().as_millis()
    ));
    // Navalia's own tray icon, removed again when the loop ends.
    let tray_icon = crate::notify_icon::NotifyIcon::create();
    message_loop();
    drop(tray_icon);
    // The taskbar's overlay calls go back to Explorer.
    crate::overlays::stop();
    // SAFETY: The drop target was registered on this window in this thread.
    unsafe {
        let _ = RevokeDragDrop(HWND(DROP_WINDOW.load(Ordering::Relaxed) as *mut _));
        let _ =
            WTSUnRegisterSessionNotification(HWND(DROP_WINDOW.load(Ordering::Relaxed) as *mut _));
        for hook in [
            &MINIMIZE_HOOK,
            &CLOAK_HOOK,
            &FOREGROUND_HOOK,
            &LOCATION_HOOK,
            &MOVESIZE_HOOK,
            &WINDOW_LIFECYCLE_HOOK,
        ] {
            let _ = UnhookWinEvent(HWINEVENTHOOK(hook.load(Ordering::Relaxed) as *mut _));
        }
    }
    let taking_over = APP.with_borrow_mut(|app| {
        app.as_mut().and_then(|app| {
            app.restore_transitions();
            app.taskbar_worker.take()
        })
    });
    APP.set(None);
    // SAFETY: Balances `OleInitialize` above, on the same thread.
    unsafe { OleUninitialize() };
    // Wait briefly for taskbar takeover to finish before restoring it.
    if let Some(worker) = taking_over {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: `worker` owns its thread handle until joined or dropped.
        let signaled =
            unsafe { WaitForSingleObject(HANDLE(worker.as_raw_handle()), 1_500) == WAIT_OBJECT_0 };
        if signaled {
            let _ = worker.join();
        }
    }
    Ok(())
}

impl App {
    /// Aims the update timer at the next look: a day after the last one,
    /// which survives restarts, and never sooner than two minutes after the
    /// dock starts. So the dock wakes for it once a day, not on a schedule.
    pub(super) fn schedule_update(&self) {
        // SAFETY: Timers on our own window; setting one again replaces it.
        unsafe {
            if !self.config.check_updates || !self.config.auto_update {
                let _ = KillTimer(Some(self.input), UPDATE_TIMER);
                return;
            }
            // Also counted from the last try in this session: if the date
            // could not be saved, the registry would call it due again at
            // once, and the dock would start one update after another.
            let since_try = self
                .update_tried
                .map_or(std::time::Duration::ZERO, |tried| {
                    UPDATE_EVERY.saturating_sub(tried.elapsed())
                });
            let wait = navalia_shell::updates::due_in(UPDATE_EVERY)
                .max(UPDATE_AFTER_START.saturating_sub(self.launched.elapsed()))
                .max(since_try);
            SetTimer(Some(self.input), UPDATE_TIMER, millis(wait), None);
        }
    }

    /// Starts the background update: Settings without a window, which handles
    /// update checks and downloads. (The dock's own `--usage-worker` handles
    /// optional AI provider usage queries separately.)
    pub(super) fn update_now(&mut self) {
        // SAFETY: Our own timer.
        unsafe {
            let _ = KillTimer(Some(self.input), UPDATE_TIMER);
        }
        if !self.config.check_updates || !self.config.auto_update {
            return;
        }
        // Installing restarts the dock: not in the middle of a game.
        if self.fullscreen {
            // SAFETY: Our own timer.
            unsafe { SetTimer(Some(self.input), UPDATE_TIMER, millis(UPDATE_RETRY), None) };
            return;
        }
        // Recorded first: whatever happens, the next look is tomorrow.
        navalia_shell::updates::mark_checked();
        self.update_tried = Some(Instant::now());
        self.schedule_update();
        let settings = env::current_exe()
            .ok()
            .map(|exe| exe.with_file_name("navalia-settings.exe"))
            .filter(|path| path.exists());
        if let Some(settings) = settings
            && let Err(error) = std::process::Command::new(settings).arg("--update").spawn()
        {
            navalia_shell::log::line(&format!("update check launch failed: {error}"));
        }
    }

    pub(super) fn tick(&mut self) -> Result<Option<Outside>> {
        let now = Instant::now();
        let flying = self.flights.len();
        let mut restore = None;
        if flying > 0 {
            let gfx = &self.gfx;
            let snapshots = &mut self.snapshots;
            let foreground = tracker::foreground_window();
            // The Alt+Tab switcher can briefly have no foreground HWND. Cancel
            // before a deferred restore gets a chance to fight the keyboard.
            let switching = unsafe {
                GetAsyncKeyState(i32::from(VK_MENU.0)) < 0
                    && GetAsyncKeyState(i32::from(VK_TAB.0)) < 0
            };
            self.flights.retain_mut(|flight| {
                if switching || !flight.is_current(foreground) {
                    return false;
                }
                let going = flight.step(gfx, now);
                if flight.take_restore(!going) {
                    restore = Some(flight.hwnd);
                }
                if !going && let Some(snapshot) = flight.take_snapshot_for_restore() {
                    const MAX_SNAPSHOT_BYTES: usize = 12 * 1024 * 1024;
                    snapshots.push((flight.hwnd, snapshot));
                    let mut total_bytes: usize =
                        snapshots.iter().map(|(_, shot)| shot.byte_len()).sum();
                    while snapshots.len() > MAX_SNAPSHOTS
                        || (snapshots.len() > 1 && total_bytes > MAX_SNAPSHOT_BYTES)
                    {
                        let removed = snapshots.remove(0);
                        total_bytes = total_bytes.saturating_sub(removed.1.byte_len());
                    }
                }
                going
            });
            if self.flights.len() != flying {
                // Confirm the windows really are minimized, or restored.
                // SAFETY: Timer on our own main UI window.
                unsafe { SetTimer(Some(main_window()), SYNC_TIMER, SYNC_DELAY_MS, None) };
            }
        }
        let dock_needs_render = self.render_dirty
            || !self.amount.is_settled()
            || !self.slide.is_settled()
            || self
                .stage
                .as_ref()
                .is_some_and(|stage| stage.reorder.is_some())
            || !self.bounces.is_empty()
            || (flying > 0 && self.config.show_minimized);
        let dt = now.duration_since(self.last_frame).as_secs_f32();
        self.amount.step(dt);
        self.slide.step(dt);
        self.last_frame = now;

        self.bounces.retain(|_, bounce| {
            let elapsed = now.duration_since(bounce.start).as_secs_f32();
            let until = bounce.until.unwrap_or(LAUNCH_BOUNCE_LIMIT);
            elapsed < until
        });
        if dock_needs_render {
            self.render()?;
        }
        Ok(restore.map(|hwnd| Outside::Activate(vec![hwnd])))
    }

    /// Explorer can block on taking over the taskbar, especially after it
    /// restarts. Coalesce notifications while the worker owns that request.
    pub(super) fn request_taskbar(&mut self, rebuild: bool) -> Result<()> {
        if self.consent_window.is_some() || self.taskbar_worker.is_some() {
            self.taskbar_retry |= rebuild;
            return Ok(());
        }
        if self.fullscreen_in_front() {
            // Wait for the game to leave; `update_fullscreen` resumes this.
            *self.taskbar_deferred.get_or_insert(false) |= rebuild;
            return Ok(());
        }
        let window = self.visual.0 as isize;
        self.taskbar_attempts = self.taskbar_attempts.saturating_add(1);
        self.taskbar_worker = Some(
            thread::Builder::new()
                .name("navalia-taskbar".into())
                .spawn(move || {
                    let hidden = taskbar::take_over();
                    // SAFETY: Only a message with scalar data is sent to our UI.
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(window as *mut _)),
                            TASKBAR_TAKEN,
                            WPARAM(usize::from(rebuild)),
                            LPARAM(isize::from(hidden)),
                        );
                    }
                })?,
        );
        Ok(())
    }

    /// Runs with the watchdog's ping every 10 s, so a taskbar that Explorer
    /// showed again, or could not be hidden earlier, never stays for good.
    pub(super) fn check_taskbar(&mut self, given_back: bool) -> Result<()> {
        if given_back {
            self.taskbar_attempts = 0;
            return self.request_taskbar(true);
        }
        if self.consent_window.is_some()
            || self.taskbar_worker.is_some()
            || !taskbar::needs_visibility_repair()
        {
            return Ok(());
        }
        // A takeover that has not succeeded yet still owes the rebuild.
        self.request_taskbar(self.taskbar_attempts > 0)
    }

    pub(super) fn taskbar_taken(&mut self, rebuild: bool, hidden: bool) -> Result<()> {
        // The worker has finished its Explorer call and posted this reply.
        self.taskbar_worker = None;
        if self.consent_window.is_some() {
            self.taskbar_retry |= rebuild;
            return Ok(());
        }
        if std::mem::take(&mut self.taskbar_retry) {
            return self.request_taskbar(true);
        }
        if !hidden {
            // Explorer is still starting or recreated its taskbar during our
            // request. Retry briefly without blocking the UI or polling forever.
            if self.taskbar_attempts < TASKBAR_MAX_ATTEMPTS {
                unsafe {
                    SetTimer(Some(main_window()), TASKBAR_TIMER, TASKBAR_DELAY_MS, None);
                }
            } else if self.taskbar_attempts == TASKBAR_MAX_ATTEMPTS {
                // From here on, only `check_taskbar` retries, quietly.
                navalia_shell::log::line(
                    "Windows taskbar still pending after 50 attempts; retrying every 10 seconds",
                );
            }
            return Ok(());
        }
        self.taskbar_attempts = 0;
        if rebuild && self.fullscreen_in_front() {
            // A game went full screen while Explorer answered. Re-registering
            // the appbar and recreating the topmost menu bar now would knock
            // it out of exclusive full screen, so finish once it has left.
            *self.taskbar_deferred.get_or_insert(false) = true;
            return self.refresh();
        }
        navalia_shell::tray::nudge_in_front();
        if rebuild {
            self.appbar = None;
            self.appbar = AppBar::register(self.visual, APPBAR_CALLBACK);
            self.menubar = None;
            self.apply_menu_bar_setting();
            crate::notify_icon::announce_again();
        }
        self.stage = None;
        self.refresh()
    }

    /// Whether a full-screen app covers the primary display or the dock's,
    /// now or as last settled.
    pub(super) fn fullscreen_in_front(&self) -> bool {
        self.fullscreen
            || primary_monitor()
                .is_some_and(|monitor| tracker::foreground_is_fullscreen(monitor.screen))
    }

    pub(super) fn is_animating(&self) -> bool {
        self.render_dirty
            || !self.amount.is_settled()
            || !self.slide.is_settled()
            || self
                .stage
                .as_ref()
                .is_some_and(|stage| stage.reorder.is_some())
            || !self.bounces.is_empty()
            || !self.flights.is_empty()
    }
}
